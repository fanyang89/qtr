//! CLI client for server-managed experiment runs.
use anyhow::Result;
use reqwest::Method;

use crate::{
    api_client::{ApiClient, resolve_api_token},
    cli_table::print_table,
    config::{RunArgs, RunCommand},
    runs::{Run, RunEvent, validate_run_id},
};

pub fn run(args: RunArgs) -> Result<()> {
    let token = resolve_api_token(args.token.as_deref(), args.token_file.as_deref())?;
    let client = ApiClient::new(&args.api_url, token)?;
    let endpoint = |id: &str, suffix: &str| -> Result<String> {
        validate_run_id(id)?;
        Ok(format!("/api/v1/runs/{id}{suffix}"))
    };
    let (method, path) = match &args.command {
        RunCommand::Create { id } => (Method::PUT, endpoint(id, "")?),
        RunCommand::List => (Method::GET, "/api/v1/runs".to_owned()),
        RunCommand::Show { id } => (Method::GET, endpoint(id, "")?),
        RunCommand::Events { id } => (Method::GET, endpoint(id, "/events")?),
        RunCommand::Collect { id, output } => {
            let bundle = client.request_json(Method::GET, &endpoint(id, "/evidence")?)?;
            export(output, id, &bundle)?;
            if args.json {
                println!("{}", bundle["manifest"]);
            } else {
                println!("{}: {}", output.join(id).display(), bundle["manifest"]);
            }
            return Ok(());
        }
        RunCommand::Cleanup { id } => (Method::POST, endpoint(id, "/cleanup")?),
    };
    let response = client.request_json(method, &path)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    match args.command {
        RunCommand::List => {
            let runs: Vec<Run> = serde_json::from_value(response)?;
            if runs.is_empty() {
                println!("No runs found.");
            } else {
                print_table(
                    &["ID", "STATE", "RESOURCES", "FAULTS"],
                    runs.into_iter().map(|run| {
                        vec![
                            run.id,
                            run.state,
                            run.resources.len().to_string(),
                            run.faults.len().to_string(),
                        ]
                    }),
                );
            }
        }
        RunCommand::Events { .. } => {
            let events: Vec<RunEvent> = serde_json::from_value(response)?;
            if events.is_empty() {
                println!("No events found.");
            } else {
                print_table(
                    &["SEQ", "TIMESTAMP_MS", "KIND", "SUBJECT", "DETAIL"],
                    events.into_iter().map(|event| {
                        vec![
                            event.seq.to_string(),
                            event.timestamp_ms.to_string(),
                            event.kind,
                            event.subject,
                            event.detail.to_string(),
                        ]
                    }),
                );
            }
        }
        _ => print_run(serde_json::from_value(response)?),
    }
    Ok(())
}

fn export(root: &std::path::Path, id: &str, bundle: &serde_json::Value) -> Result<()> {
    use anyhow::{Context, ensure};
    use std::{
        fs,
        io::Write,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    };
    ensure!(
        bundle["manifest"]["runId"] == id && bundle["run"]["id"] == id,
        "unexpected run ID"
    );
    let path = root.join(id);
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700).recursive(true);
    for dir in [path.clone(), path.join("serial")] {
        builder.create(&dir)?;
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
            "expected private evidence directory"
        );
    }
    let write = |name: &str, data: &str| -> Result<()> {
        let tmp = path.join(uuid::Uuid::new_v4().to_string());
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        if let Err(e) = file
            .write_all(data.as_bytes())
            .and_then(|()| fs::rename(&tmp, path.join(name)))
        {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    };
    let events = bundle["events"].as_array().context("missing events")?;
    for (name, only_samples) in [("events", false), ("observations", true)] {
        let mut lines = String::new();
        for event in events
            .iter()
            .filter(|e| !only_samples || e["kind"] == "fault_observed")
        {
            lines.push_str(&event.to_string());
            lines.push('\n');
        }
        write(&format!("{name}.jsonl"), &lines)?;
    }
    let mut manifest = bundle["manifest"].clone();
    manifest["serial"] = bundle["serial"].clone();
    for (vm, log) in manifest["serial"]
        .as_object_mut()
        .context("missing serial")?
    {
        validate_run_id(vm)?;
        write(
            &format!("serial/{vm}.log"),
            log["content"].as_str().context("missing content")?,
        )?;
        log.as_object_mut().unwrap().remove("content");
    }
    for (name, data) in [
        ("run", &bundle["run"]),
        ("topology", &bundle["topology"]),
        ("faults", &bundle["run"]["faults"]),
        ("manifest", &manifest),
    ] {
        write(
            &format!("{name}.json"),
            &serde_json::to_string_pretty(data)?,
        )?;
    }
    Ok(())
}

#[test]
fn export_rejects_unsafe_serial_names_and_preserves_workload() {
    use std::fs;
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let mut bundle = serde_json::json!({"manifest":{"runId":"example"},"run":{"id":"example","faults":[]},
        "topology":[],"events":[],"serial":{"vm":{"content":"boot"}}});
    export(&root, "example", &bundle).unwrap();
    let dir = root.join("example");
    assert_eq!(
        fs::read_to_string(dir.join("serial/vm.log")).unwrap(),
        "boot"
    );
    assert!(
        !fs::read_to_string(dir.join("manifest.json"))
            .unwrap()
            .contains("boot")
    );
    fs::write(dir.join("verdict.json"), "{}").unwrap();
    export(&root, "example", &bundle).unwrap();
    assert!(dir.join("verdict.json").exists());
    bundle["serial"] = serde_json::json!({"../../outside":{"content":"x"}});
    assert!(export(&root, "example", &bundle).is_err());
    assert!(!root.join("outside.log").exists());
    fs::remove_dir_all(root).unwrap();
}

fn print_run(run: Run) {
    println!("Run: {} ({})", run.id, run.state);
    if !run.resources.is_empty() {
        println!("\nResources:");
        print_table(
            &["KIND", "ID", "STATE"],
            run.resources
                .into_iter()
                .map(|r| vec![r.kind, r.id, r.state]),
        );
    }
    if !run.faults.is_empty() {
        println!("\nFaults:");
        print_table(
            &["ID", "KIND", "TARGET", "STATE", "ERROR"],
            run.faults
                .into_iter()
                .map(|f| vec![f.id, f.kind, f.target, f.state, f.error.unwrap_or_default()]),
        );
    }
}
