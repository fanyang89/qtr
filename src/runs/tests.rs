use super::*;

fn directory() -> PathBuf {
    let directory = std::env::temp_dir().join(format!("qtr-runs-test-{}", Uuid::new_v4()));
    fs::create_dir(&directory).unwrap();
    directory
}

#[test]
fn intents_survive_restart_and_do_not_leak_requests() {
    let directory = directory();
    let store = RunStore::open(&directory).unwrap();
    assert!(RunStore::open(&directory).is_err());
    store.create("run-a").unwrap();
    let resource = store
        .reserve("run-a", "image", "node.qcow2", "secret-data")
        .unwrap();
    assert_eq!(
        resource.token,
        store
            .reserve("run-a", "image", "node.qcow2", "secret-data")
            .unwrap()
            .token
    );
    assert!(
        store
            .reserve("run-a", "image", "node.qcow2", "changed")
            .is_err()
    );
    store.create("run-b").unwrap();
    assert!(
        store
            .reserve("run-b", "image", "node.qcow2", "secret-data")
            .is_err()
    );
    drop(store);
    let reopened = RunStore::open(&directory).unwrap();
    let run = reopened.get("run-a").unwrap().unwrap();
    assert_eq!(run.resources[0].token, resource.token);
    assert_eq!(run.resources[0].state, "creating");
    let json = serde_json::to_string(&run).unwrap();
    assert!(!json.contains("secret-data"));
    assert!(!json.contains(&resource.token));
    reopened.run_state("run-a", "cleaning").unwrap();
    assert!(
        reopened
            .reserve("run-a", "media", "seed.iso", "{}")
            .is_err()
    );
    reopened.run_state("run-a", "closed").unwrap();
    assert_eq!(reopened.create("run-a").unwrap().state, "closed");
    assert_eq!(reopened.list().unwrap().len(), 2);
    drop(reopened);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn pins_survive_publication_and_reject_same_name_replacement() {
    let directory = directory();
    let store = RunStore::open(&directory).unwrap();
    store.create("run-a").unwrap();
    let resource = store.reserve("run-a", "image", "node.qcow2", "{}").unwrap();
    let staging = directory.join("staging");
    let destination = directory.join(&resource.id);
    fs::write(&staging, "owned").unwrap();
    pin_file(&directory, &resource, &staging).unwrap();
    assert!(!check_file(&directory, &resource).unwrap());
    fs::hard_link(&staging, &destination).unwrap();
    fs::remove_file(&staging).unwrap();
    drop(store);
    let store = RunStore::open(&directory).unwrap();
    let recovered = store.get("run-a").unwrap().unwrap().resources.remove(0);
    assert!(check_file(&directory, &recovered).unwrap());
    fs::remove_file(&destination).unwrap();
    fs::write(&destination, "foreign").unwrap();
    assert!(check_file(&directory, &recovered).is_err());
    assert_eq!(fs::read_to_string(&destination).unwrap(), "foreign");
    fs::remove_file(&destination).unwrap();
    unpin_file(&directory, &recovered).unwrap();
    unpin_file(&directory, &recovered).unwrap();
    fs::write(&destination, "foreign").unwrap();
    assert!(check_file(&directory, &recovered).is_err());
    fs::remove_file(&destination).unwrap();
    std::os::unix::fs::symlink("missing-target", &destination).unwrap();
    assert!(check_file(&directory, &recovered).is_err());
    drop(store);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn rejects_unsafe_ids_and_public_state_directories() {
    for id in ["", "../escape", "/absolute", "a/b", "a b", "a\n", ".hidden"] {
        assert!(validate_run_id(id).is_err());
    }
    assert!(validate_run_id(&"a".repeat(64)).is_err());
    let directory = directory();
    fs::create_dir(directory.join("runs")).unwrap();
    fs::set_permissions(directory.join("runs"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(RunStore::open(&directory).is_err());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn failed_event_rolls_back_state() {
    let directory = directory();
    let store = RunStore::open(&directory).unwrap();
    store.create("existing").unwrap();
    let resource = store.reserve("existing", "vm", "node", "{}").unwrap();
    let fault = store
        .reserve_fault("existing", None, "noop", "node", &json!({}), "ok")
        .unwrap();
    store.set_fault_state(&fault.id, "healing", None).unwrap();
    store
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_event BEFORE INSERT ON run_events
         BEGIN SELECT RAISE(ABORT, 'event write failed'); END;",
        )
        .unwrap();
    assert!(store.create("new").is_err());
    assert!(store.get("new").unwrap().is_none());
    assert!(store.run_state("existing", "closed").is_err());
    assert_eq!(store.get("existing").unwrap().unwrap().state, "active");
    assert!(store.resource_state(&resource, "ready").is_err());
    assert!(store.set_fault_state(&fault.id, "healed", None).is_err());
    assert!(
        store
            .reserve_fault("existing", None, "noop", "node", &json!({}), "ok")
            .is_err()
    );
    let run = store.get("existing").unwrap().unwrap();
    assert_eq!(run.resources[0].state, "creating");
    assert_eq!(run.faults.len(), 1);
    assert_eq!(run.faults[0].state, "healing");
    assert!(run.faults[0].healed_at_ms.is_none());
    drop(store);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn evidence_survives_closure_and_restart() {
    let root = directory();
    let store = RunStore::open(&root).unwrap();
    store.create("lab").unwrap();
    let sample = crate::fault::FaultObservation {
        fault_id: "f".into(),
        kind: "networkPartition".into(),
        state: "active".into(),
        active_on_host: true,
        counters: json!({"droppedPackets":5}),
    };
    store.observe("lab", &sample).unwrap();
    let log = json!({"content":"last boot"});
    store.save_serial("lab", "node", &log).unwrap();
    store.run_state("lab", "cleaning").unwrap();
    store.run_state("lab", "closed").unwrap();
    drop(store);
    let store = RunStore::open(&root).unwrap();
    assert_eq!(store.serial("lab", "node").unwrap(), Some(log));
    assert_eq!(store.serial("other", "node").unwrap(), None);
    let events = store.list_events("lab").unwrap().unwrap();
    assert_eq!(events[1].kind, "fault_observed");
    assert_eq!(events[1].detail, json!(sample));
    assert_eq!(store.get("lab").unwrap().unwrap().state, "closed");
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn faults_and_events_persist_in_order_and_hide_handles() {
    let directory = directory();
    let store = RunStore::open(&directory).unwrap();
    assert!(store.list_events("missing").unwrap().is_none());
    store.create("fault-run").unwrap();
    let first = store
        .reserve_fault(
            "fault-run",
            Some("flt-1"),
            "noop",
            "vm-a",
            &serde_json::json!({ "mode": "test" }),
            "secret-handle-1",
        )
        .unwrap();
    let second = store
        .reserve_fault(
            "fault-run",
            None,
            "noop",
            "vm-b",
            &serde_json::json!({ "mode": "test2" }),
            "secret-handle-2",
        )
        .unwrap();
    assert_eq!(first.id, "flt-1");
    assert_eq!(first.state, "applying");
    assert!(second.id.starts_with("flt-"));
    store.update_fault_handle(&first.id, "ok").unwrap();
    let active = store.set_fault_state(&first.id, "active", None).unwrap();
    assert_eq!(active.state, "active");
    assert_eq!(active.handle, "ok");

    let unhealed = store.list_unhealed_faults("fault-run").unwrap();
    assert_eq!(unhealed.len(), 2);
    assert_eq!(unhealed[0].id, second.id);
    assert_eq!(unhealed[1].id, first.id);

    let failed = store
        .set_fault_state(&second.id, "failed", Some("boom"))
        .unwrap();
    assert_eq!(failed.state, "failed");
    assert_eq!(failed.error.as_deref(), Some("boom"));
    let healed = store.set_fault_state(&first.id, "healed", None).unwrap();
    assert_eq!(healed.state, "healed");
    assert!(healed.healed_at_ms.is_some());

    drop(store);
    let reopened = RunStore::open(&directory).unwrap();
    let run = reopened.get("fault-run").unwrap().unwrap();
    assert_eq!(run.faults.len(), 2);
    assert_eq!(run.faults[0].id, first.id);
    assert_eq!(run.faults[0].state, "healed");
    assert_eq!(run.faults[1].state, "failed");
    let json = serde_json::to_string(&run).unwrap();
    assert!(!json.contains("secret-handle-2"));
    assert!(!json.contains("handle"));

    let unhealed = reopened.list_unhealed_faults("fault-run").unwrap();
    assert_eq!(unhealed.len(), 1);
    assert_eq!(unhealed[0].id, second.id);

    assert!(
        reopened
            .get_fault("fault-run", &first.id)
            .unwrap()
            .is_some()
    );
    assert!(
        reopened
            .get_fault("other-run", &first.id)
            .unwrap()
            .is_none()
    );

    let events = reopened.list_events("fault-run").unwrap().unwrap();
    assert_eq!(events.len(), 5);
    assert_eq!(events[0].kind, "run_created");
    assert_eq!(events[1].kind, "fault_applying");
    assert_eq!(events[1].subject, first.id);
    assert_eq!(events[2].kind, "fault_applying");
    assert_eq!(events[2].subject, second.id);
    assert_eq!(events[3].kind, "fault_active");
    assert_eq!(events[3].subject, first.id);
    assert_eq!(events[4].kind, "fault_apply_failed");
    assert_eq!(events[4].subject, second.id);
    assert!(events[0].seq < events[1].seq && events[1].seq < events[2].seq);
    assert!(events[2].seq < events[3].seq && events[3].seq < events[4].seq);

    drop(reopened);
    fs::remove_dir_all(directory).unwrap();
}
