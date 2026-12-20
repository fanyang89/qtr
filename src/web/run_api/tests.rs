use super::*;
use axum::{body::Body, http::Request};
use serde_json::{Value, json};
use tower::ServiceExt;

fn roots(directory: &FsPath) -> JobRoots {
    JobRoots {
        state: directory.join("state"),
        images: directory.join("images"),
        media: directory.join("media"),
        logs: directory.join("logs"),
        connect_uri: "test:///default".to_string(),
    }
}

fn router(jobs: JobService) -> Router {
    app(
        "test:///default".to_string(),
        PathBuf::from("web/dist"),
        "test-token".to_string(),
        Some(jobs),
    )
}

async fn call(
    router: &Router,
    method: &str,
    path: &str,
    data: Value,
    expected: StatusCode,
) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(format!("/api/v1{path}"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(if data.is_null() {
                    Body::empty()
                } else {
                    Body::from(data.to_string())
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, expected, "{method} {path}: {body}");
    body
}

fn setup() -> (PathBuf, JobService, Router) {
    let directory = std::env::temp_dir().join(format!("qtr-run-api-test-{}", Uuid::new_v4()));
    let jobs = JobService::start(roots(&directory)).unwrap();
    jobs.create_image("base.raw", crate::config::DiskFormat::Raw, 1024 * 1024)
        .unwrap();
    let router = router(jobs.clone());
    (directory, jobs, router)
}

fn clone_request(id: &str) -> Value {
    json!({"kind":"imageClone", "sourceImageId":"base.raw", "request":{"id":id}})
}

#[tokio::test]
async fn raw_clones_are_independent_or_report_unsupported_reflinks() {
    let (directory, jobs, app) = setup();
    let root = jobs.image_root();
    let base = root.join("base.raw");
    std::fs::write(&base, vec![42; 4096]).unwrap();
    jobs.create_image("other.qcow2", crate::config::DiskFormat::Qcow2, 1048576)
        .unwrap();
    call(
        &app,
        "POST",
        "/images/other.qcow2/clone",
        json!({"id":"bad.raw"}),
        StatusCode::CONFLICT,
    )
    .await;
    assert!(!root.join("bad.raw").exists());

    // CI temporary filesystems may not implement FICLONE.
    let probe = root.join(".probe");
    let supported = match rustix::fs::ioctl_ficlone(
        std::fs::File::create_new(&probe).unwrap(),
        std::fs::File::open(&base).unwrap(),
    ) {
        Ok(()) => true,
        Err(rustix::io::Errno::OPNOTSUPP) => false,
        Err(error) => panic!("unexpected reflink probe failure: {error}"),
    };
    std::fs::remove_file(probe).unwrap();
    let clone = call(
        &app,
        "POST",
        "/images/base.raw/clone",
        json!({"id":"copy.raw"}),
        if supported {
            StatusCode::CREATED
        } else {
            StatusCode::CONFLICT
        },
    )
    .await;
    assert_eq!(root.join(".uploads").read_dir().unwrap().count(), 0);
    if supported {
        assert_eq!(clone["format"], "raw");
        assert!(clone["backingImageId"].is_null());
        let copy = root.join("copy.raw");
        std::fs::write(&copy, vec![99; 4096]).unwrap();
        assert_eq!(std::fs::read(&base).unwrap(), vec![42; 4096]);
        call(&app, "PUT", "/runs/raw-run", Value::Null, StatusCode::OK).await;
        call(
            &app,
            "POST",
            "/runs/raw-run/resources",
            clone_request("node.raw"),
            StatusCode::OK,
        )
        .await;
        std::fs::remove_file(base).unwrap();
        assert_eq!(
            std::fs::read(root.join("node.raw")).unwrap(),
            vec![42; 4096]
        );
        call(
            &app,
            "POST",
            "/runs/raw-run/cleanup",
            Value::Null,
            StatusCode::OK,
        )
        .await;
        assert!(!root.join("node.raw").exists());
        assert!(copy.exists());
    } else {
        assert!(!root.join("copy.raw").exists());
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn restart_recovers_published_intent_and_cleanup_is_idempotent() {
    let (directory, jobs, app) = setup();
    let staged = jobs.image_root().join(".uploads/live.partial");
    std::fs::write(&staged, b"in-flight upload").unwrap();
    assert!(JobService::start(roots(&directory)).is_err());
    assert!(
        staged.exists(),
        "a second server must not clean active staging files"
    );
    let response = app
        .clone()
        .oneshot(
            Request::put("/api/v1/runs/test-run")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    call(&app, "PUT", "/runs/test-run", Value::Null, StatusCode::OK).await;
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        clone_request("node.qcow2"),
        StatusCode::OK,
    )
    .await;
    let resource = jobs
        .runs
        .get("test-run")
        .unwrap()
        .unwrap()
        .resources
        .remove(0);
    jobs.runs.resource_state(&resource, "creating").unwrap();
    drop(app);
    drop(jobs);
    let jobs = JobService::start(roots(&directory)).unwrap();
    let app = router(jobs.clone());
    let replay = call(
        &app,
        "POST",
        "/runs/test-run/resources",
        clone_request("node.qcow2"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay["state"], "ready");
    let mut different = clone_request("node.qcow2");
    different["sourceImageId"] = json!("other.raw");
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        different,
        StatusCode::CONFLICT,
    )
    .await;
    call(&app, "PUT", "/runs/other-run", Value::Null, StatusCode::OK).await;
    call(
        &app,
        "POST",
        "/runs/other-run/resources",
        clone_request("node.qcow2"),
        StatusCode::CONFLICT,
    )
    .await;
    jobs.create_image("unrelated.raw", crate::config::DiskFormat::Raw, 1024)
        .unwrap();
    for _ in 0..2 {
        let run = call(
            &app,
            "POST",
            "/runs/test-run/cleanup",
            Value::Null,
            StatusCode::OK,
        )
        .await;
        assert_eq!(run["state"], "closed");
        assert_eq!(run["resources"][0]["state"], "deleted");
    }
    assert!(!jobs.image_root().join("node.qcow2").exists());
    assert!(!runs::pin_path(jobs.image_root(), &resource).exists());
    assert!(jobs.image_root().join("base.raw").exists());
    assert!(jobs.image_root().join("unrelated.raw").exists());
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        clone_request("new.qcow2"),
        StatusCode::CONFLICT,
    )
    .await;
    let response = call(&app, "GET", "/runs", Value::Null, StatusCode::OK).await;
    assert_eq!(response.as_array().unwrap().len(), 2);
    assert!(!response.to_string().contains("sourceImageId"));
    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn replacement_and_unowned_files_are_never_deleted() {
    let (directory, jobs, app) = setup();
    call(&app, "PUT", "/runs/test-run", Value::Null, StatusCode::OK).await;
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        clone_request("node.qcow2"),
        StatusCode::OK,
    )
    .await;
    let path = jobs.image_root().join("node.qcow2");
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"foreign replacement").unwrap();
    call(
        &app,
        "POST",
        "/runs/test-run/cleanup",
        Value::Null,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(std::fs::read(&path).unwrap(), b"foreign replacement");
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        clone_request("new.qcow2"),
        StatusCode::CONFLICT,
    )
    .await;
    // A different run cannot adopt an already-existing base image as its clone.
    call(
        &app,
        "PUT",
        "/runs/collision-run",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    let request =
        json!({"kind":"imageClone", "sourceImageId":"base.raw", "request":{"id":"existing.qcow2"}});
    jobs.create_image("existing.qcow2", crate::config::DiskFormat::Qcow2, 1024)
        .unwrap();
    call(
        &app,
        "POST",
        "/runs/collision-run/resources",
        request,
        StatusCode::CONFLICT,
    )
    .await;
    call(
        &app,
        "POST",
        "/runs/collision-run/cleanup",
        Value::Null,
        StatusCode::CONFLICT,
    )
    .await;
    assert!(jobs.image_root().join("existing.qcow2").exists());
    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn vm_cleanup_uses_uuid_and_stops_before_deleting_mismatched_resources() {
    // Domain replacement must not race other tests' inventory scans.
    if crate::test_support::in_subprocess() {
        return;
    }
    let (directory, jobs, app) = setup();
    let connection = Connect::open(Some("test:///default")).unwrap();
    let name = format!("qtr-run-{}", Uuid::new_v4());
    call(&app, "PUT", "/runs/test-run", Value::Null, StatusCode::OK).await;
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        clone_request("node.qcow2"),
        StatusCode::OK,
    )
    .await;
    let request = json!({"kind":"vm", "request": {
        "name":name, "resources":{"vcpus":1,"memoryMib":128},
        "disks":[{"imageId":"node.qcow2","format":"qcow2","bus":"virtio-blk"}],
        "networkId":"default", "console":{"graphics":"none","serialLog":true}
    }});
    let legacy = jobs.serial_log_path(&name).unwrap();
    std::fs::write(&legacy, "previous guest").unwrap();
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        request.clone(),
        StatusCode::OK,
    )
    .await;
    call(
        &app,
        "POST",
        "/runs/test-run/resources",
        request,
        StatusCode::OK,
    )
    .await;
    let domain = Domain::lookup_by_name(&connection, &name).unwrap();
    let uuid = domain.get_uuid_string().unwrap();
    let xml = domain
        .get_xml_desc(virt::sys::VIR_DOMAIN_XML_INACTIVE)
        .unwrap();
    let path = jobs.log_root().join(format!("{name}.{uuid}.serial.log"));
    assert!(xml.contains(path.to_str().unwrap()));
    let before = call(
        &app,
        "GET",
        "/runs/test-run/evidence",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(before["manifest"]["partial"], true);
    assert_eq!(before["serial"], json!({}));
    std::fs::write(path, "current guest").unwrap();
    domain.undefine().unwrap();
    let replacement_uuid = Uuid::new_v4().to_string();
    let replacement =
        Domain::define_xml(&connection, &xml.replace(&uuid, &replacement_uuid)).unwrap();
    replacement.create().unwrap();
    call(
        &app,
        "POST",
        "/runs/test-run/cleanup",
        Value::Null,
        StatusCode::CONFLICT,
    )
    .await;
    assert!(replacement.is_active().unwrap());
    assert!(jobs.image_root().join("node.qcow2").exists());
    replacement.destroy().unwrap();
    replacement.undefine().unwrap();
    let original = Domain::define_xml(&connection, &xml).unwrap();
    original.create().unwrap();
    call(
        &app,
        "POST",
        "/runs/test-run/cleanup",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(Domain::lookup_by_name(&connection, &name).is_err());
    let after = call(
        &app,
        "GET",
        "/runs/test-run/evidence",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(after["serial"][&name]["content"], "current guest");
    assert_eq!(std::fs::read_to_string(legacy).unwrap(), "previous guest");
    assert!(!jobs.image_root().join("node.qcow2").exists());
    assert!(jobs.image_root().join("base.raw").exists());
    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn cleanup_recovers_a_crash_between_pinning_and_publication() {
    let (directory, jobs, app) = setup();
    jobs.runs.create("interrupted").unwrap();
    let resource = jobs
        .runs
        .reserve("interrupted", "image", "unpublished.qcow2", "{}")
        .unwrap();
    let staging = jobs.image_root().join(".uploads/interrupted.partial");
    std::fs::write(&staging, b"unpublished data").unwrap();
    runs::pin_file(jobs.image_root(), &resource, &staging).unwrap();
    drop(app);
    drop(jobs);
    let jobs = JobService::start(roots(&directory)).unwrap();
    assert!(!staging.exists());
    assert!(runs::pin_path(jobs.image_root(), &resource).exists());
    let app = router(jobs.clone());
    call(
        &app,
        "POST",
        "/runs/interrupted/cleanup",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(!runs::pin_path(jobs.image_root(), &resource).exists());
    assert!(jobs.image_root().join("base.raw").exists());
    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn cancelled_request_keeps_run_gate_until_worker_finishes() {
    let (directory, jobs, app) = setup();
    let worker_jobs = jobs.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        locked(worker_jobs, move |_| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    tokio::task::yield_now().await;
    assert!(jobs.runs.gate.try_acquire().is_err());
    release_tx.send(()).unwrap();
    let permit = tokio::time::timeout(Duration::from_secs(2), jobs.runs.gate.acquire())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn cleanup_heals_faults_first_and_records_events() {
    let (directory, jobs, app) = setup();
    call(&app, "PUT", "/runs/fault-run", Value::Null, StatusCode::OK).await;
    call(
        &app,
        "POST",
        "/runs/fault-run/resources",
        clone_request("node.qcow2"),
        StatusCode::OK,
    )
    .await;
    let ok_fault = jobs
        .runs
        .reserve_fault(
            "fault-run",
            Some("flt-ok"),
            "noop",
            "node",
            &json!({}),
            "ok",
        )
        .unwrap();
    let fail_fault = jobs
        .runs
        .reserve_fault(
            "fault-run",
            Some("flt-fail"),
            "noop",
            "node",
            &json!({}),
            "fail",
        )
        .unwrap();
    jobs.runs
        .set_fault_state(&ok_fault.id, "active", None)
        .unwrap();
    jobs.runs
        .set_fault_state(&fail_fault.id, "active", None)
        .unwrap();

    // Reverse order hits flt-fail first, stops cleanup before deleting node.qcow2.
    call(
        &app,
        "POST",
        "/runs/fault-run/cleanup",
        Value::Null,
        StatusCode::CONFLICT,
    )
    .await;
    assert!(jobs.image_root().join("node.qcow2").exists());
    let run = call(&app, "GET", "/runs/fault-run", Value::Null, StatusCode::OK).await;
    assert_eq!(run["state"], "cleaning");
    assert_eq!(run["faults"][0]["id"], "flt-ok");
    assert_eq!(run["faults"][0]["state"], "active");
    assert_eq!(run["faults"][1]["id"], "flt-fail");
    assert_eq!(run["faults"][1]["state"], "failed");

    // Once the underlying fault can heal, retrying cleanup succeeds and closes the run.
    jobs.runs.update_fault_handle(&fail_fault.id, "ok").unwrap();
    let closed = call(
        &app,
        "POST",
        "/runs/fault-run/cleanup",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(closed["state"], "closed");
    assert_eq!(closed["faults"][0]["state"], "healed");
    assert_eq!(closed["faults"][1]["state"], "healed");
    assert!(!jobs.image_root().join("node.qcow2").exists());

    let events = call(
        &app,
        "GET",
        "/runs/fault-run/events",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    let kinds = events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![
            "run_created",
            "resource_ready",
            "fault_applying",
            "fault_applying",
            "fault_active",
            "fault_active",
            "cleanup_started",
            "fault_heal_failed",
            "cleanup_started",
            "fault_healed",
            "fault_healed",
            "resource_deleted",
            "run_closed",
        ]
    );
    call(
        &app,
        "GET",
        "/runs/missing-run/events",
        Value::Null,
        StatusCode::NOT_FOUND,
    )
    .await;

    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn run_vm_supports_multi_nic_interfaces_and_rejects_conflict() {
    if crate::test_support::in_subprocess() {
        return;
    }
    let (directory, jobs, app) = setup();
    let connection = Connect::open(Some("test:///default")).unwrap();
    let name = format!("qtr-multinic-{}", Uuid::new_v4());
    call(&app, "PUT", "/runs/nic-run", Value::Null, StatusCode::OK).await;
    call(
        &app,
        "POST",
        "/runs/nic-run/resources",
        clone_request("node.qcow2"),
        StatusCode::OK,
    )
    .await;
    call(
        &app,
        "POST",
        "/runs/nic-run/resources",
        json!({
            "kind": "vm",
            "request": {
                "name": name,
                "resources": {"vcpus": 1, "memoryMib": 128},
                "disks": [{"imageId": "node.qcow2", "format": "qcow2", "bus": "virtio-blk"}],
                "networkId": "default",
                "interfaces": [{"id": "mgmt", "networkId": "default"}],
                "console": {"graphics": "none", "serialLog": false}
            }
        }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    call(
        &app,
        "POST",
        "/runs/nic-run/resources",
        json!({
            "kind": "vm",
            "request": {
                "name": name,
                "resources": {"vcpus": 1, "memoryMib": 128},
                "disks": [{"imageId": "node.qcow2", "format": "qcow2", "bus": "virtio-blk"}],
                "interfaces": [
                    {"id": "mgmt", "networkId": "default", "mac": "52:54:00:12:34:56"},
                    {"id": "peer", "networkId": "default", "mtu": 1450}
                ],
                "console": {"graphics": "none", "serialLog": false}
            }
        }),
        StatusCode::OK,
    )
    .await;
    let domain = Domain::lookup_by_name(&connection, &name).unwrap();
    let xml = domain
        .get_xml_desc(virt::sys::VIR_DOMAIN_XML_INACTIVE)
        .unwrap();
    assert!(
        xml.contains("52:54:00:12:34:56"),
        "missing mac in XML: {xml}"
    );
    assert!(xml.contains("size='1450'"), "missing mtu in XML: {xml}");
    call(
        &app,
        "POST",
        "/runs/nic-run/cleanup",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(Domain::lookup_by_name(&connection, &name).is_err());
    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn fault_endpoints_validate_inputs_check_capabilities_and_heal() {
    let (directory, jobs, app) = setup();
    call(
        &app,
        "GET",
        "/runs/missing/faults",
        Value::Null,
        StatusCode::NOT_FOUND,
    )
    .await;
    call(&app, "PUT", "/runs/flt-run", Value::Null, StatusCode::OK).await;
    let empty = call(
        &app,
        "GET",
        "/runs/flt-run/faults",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(empty.as_array().unwrap().len(), 0);

    // Validation rejects overlapping partition groups and empty netem specs.
    call(
        &app,
        "POST",
        "/runs/flt-run/faults",
        json!({
            "kind": "networkPartition",
            "from": ["n1"],
            "to": ["n1"],
            "direction": "both"
        }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    call(
        &app,
        "POST",
        "/runs/flt-run/faults",
        json!({
            "kind": "networkNetem",
            "vm": "n1"
        }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    // Unowned VM returns 400.
    call(
        &app,
        "POST",
        "/runs/flt-run/faults",
        json!({
            "kind": "networkLink",
            "vm": "foreign-vm"
        }),
        StatusCode::BAD_REQUEST,
    )
    .await;

    // Missing CAP_NET_ADMIN returns 403 and leaves no orphan fault rows.
    if !crate::fault::network::process_has_cap_net_admin() {
        call(
            &app,
            "POST",
            "/runs/flt-run/faults",
            json!({
                "kind": "networkPartition",
                "from": ["n1"],
                "to": ["n2"],
                "direction": "oneWay",
                "protocol": "tcp",
                "ports": [2380]
            }),
            StatusCode::FORBIDDEN,
        )
        .await;
        call(
            &app,
            "POST",
            "/runs/flt-run/faults",
            json!({
                "kind": "networkNetem",
                "vm": "n1",
                "delayMs": 25
            }),
            StatusCode::FORBIDDEN,
        )
        .await;
        let faults = call(
            &app,
            "GET",
            "/runs/flt-run/faults",
            Value::Null,
            StatusCode::OK,
        )
        .await;
        assert_eq!(faults.as_array().unwrap().len(), 0);
    }

    // Individual heal, idempotent repeat heal, observe, and heal-all.
    let f1 = jobs
        .runs
        .reserve_fault("flt-run", Some("flt-1"), "noop", "n1", &json!({}), "ok")
        .unwrap();
    let f2 = jobs
        .runs
        .reserve_fault("flt-run", Some("flt-2"), "noop", "n2", &json!({}), "fail")
        .unwrap();
    jobs.runs.set_fault_state(&f1.id, "active", None).unwrap();
    jobs.runs.set_fault_state(&f2.id, "active", None).unwrap();

    let obs = call(
        &app,
        "GET",
        "/runs/flt-run/faults/flt-1/observe",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(obs["activeOnHost"], true);

    let healed = call(
        &app,
        "POST",
        "/runs/flt-run/faults/flt-1/heal",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(healed["state"], "healed");
    // Repeat heal is a no-op returning 200.
    let healed_again = call(
        &app,
        "POST",
        "/runs/flt-run/faults/flt-1/heal",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(healed_again["state"], "healed");

    // heal-all returns 409 when flt-2 fails to heal, then succeeds once unblocked.
    call(
        &app,
        "POST",
        "/runs/flt-run/faults/heal-all",
        Value::Null,
        StatusCode::CONFLICT,
    )
    .await;
    jobs.runs.update_fault_handle(&f2.id, "ok").unwrap();
    let all = call(
        &app,
        "POST",
        "/runs/flt-run/faults/heal-all",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(all[0]["state"], "healed");
    assert_eq!(all[1]["state"], "healed");

    // Closed runs reject new fault injection with 409.
    call(
        &app,
        "POST",
        "/runs/flt-run/cleanup",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    call(
        &app,
        "POST",
        "/runs/flt-run/faults",
        json!({ "kind": "networkLink", "vm": "n1" }),
        StatusCode::CONFLICT,
    )
    .await;

    drop(app);
    drop(jobs);
    std::fs::remove_dir_all(directory).unwrap();
}
