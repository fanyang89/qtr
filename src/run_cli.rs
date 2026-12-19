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
