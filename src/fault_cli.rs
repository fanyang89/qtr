//! CLI client for host-side fault injection, observation, and healing.
use anyhow::Result;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    api_client::{ApiClient, resolve_api_token},
    cli_table::print_table,
    config::{
        FaultArgs, FaultCommand, FaultNetCommand, FaultNetworkProtocolArg,
        FaultPartitionDirectionArg,
    },
    fault::{InjectFaultRequest, NetworkProtocol, PartitionDirection},
    runs,
};

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct FaultView {
    id: String,
    kind: String,
    target: String,
    state: String,
    spec: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    healed_at_ms: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct FaultObservationView {
    fault_id: String,
    kind: String,
    state: String,
    active_on_host: bool,
    counters: Value,
}

pub fn run(args: FaultArgs) -> Result<()> {
    let token = resolve_api_token(args.token.as_deref(), args.token_file.as_deref())?;
    let client = ApiClient::new(&args.api_url, token)?;

    match args.command {
        FaultCommand::List { run } => {
            runs::validate_run_id(&run)?;
            let raw = client.request_json(Method::GET, &format!("/api/v1/runs/{run}/faults"))?;
            let faults: Vec<FaultView> = serde_json::from_value(raw)?;
            if args.json {
                print_json(&faults)?;
            } else if faults.is_empty() {
                println!("No faults found.");
            } else {
                print_faults(&faults);
            }
        }
        FaultCommand::Observe { run, fault_id } => {
            runs::validate_run_id(&run)?;
            runs::validate_run_id(&fault_id)?;
            let raw = client.request_json(
                Method::GET,
                &format!("/api/v1/runs/{run}/faults/{fault_id}/observe"),
            )?;
            let obs: FaultObservationView = serde_json::from_value(raw)?;
            if args.json {
                print_json(&obs)?;
            } else {
                println!(
                    "Fault: {} ({}) state={} activeOnHost={}",
                    obs.fault_id, obs.kind, obs.state, obs.active_on_host
                );
                println!("Counters: {}", obs.counters);
            }
        }
        FaultCommand::Heal { run, fault_id } => {
            runs::validate_run_id(&run)?;
            runs::validate_run_id(&fault_id)?;
            let raw = client.request_json(
                Method::POST,
                &format!("/api/v1/runs/{run}/faults/{fault_id}/heal"),
            )?;
            let fault: FaultView = serde_json::from_value(raw)?;
            if args.json {
                print_json(&fault)?;
            } else {
                print_fault(&fault);
            }
        }
        FaultCommand::HealAll { run } => {
            runs::validate_run_id(&run)?;
            let raw = client
                .request_json(Method::POST, &format!("/api/v1/runs/{run}/faults/heal-all"))?;
            let faults: Vec<FaultView> = serde_json::from_value(raw)?;
            if args.json {
                print_json(&faults)?;
            } else if faults.is_empty() {
                println!("No faults found.");
            } else {
                print_faults(&faults);
            }
        }
        cmd @ (FaultCommand::Net { .. } | FaultCommand::Block { .. }) => {
            let (run, request) = match cmd {
                FaultCommand::Block {
                    run,
                    vm,
                    image,
                    id,
                    mode,
                    delay_ms,
                } => {
                    runs::validate_run_id(&run)?;
                    (
                        run,
                        InjectFaultRequest::Block {
                            vm,
                            image_id: image,
                            id,
                            mode,
                            delay_ms,
                        },
                    )
                }
                FaultCommand::Net { command } => match command {
                    FaultNetCommand::LinkDown {
                        run,
                        vm,
                        interface,
                        id,
                    } => {
                        runs::validate_run_id(&run)?;
                        if let Some(id) = id.as_deref() {
                            runs::validate_run_id(id)?;
                        }
                        (run, InjectFaultRequest::NetworkLink { id, vm, interface })
                    }
                    FaultNetCommand::Partition {
                        run,
                        from,
                        to,
                        direction,
                        interface,
                        protocol,
                        ports,
                        id,
                    } => {
                        runs::validate_run_id(&run)?;
                        if let Some(id) = id.as_deref() {
                            runs::validate_run_id(id)?;
                        }
                        let direction = match direction {
                            FaultPartitionDirectionArg::OneWay => PartitionDirection::OneWay,
                            FaultPartitionDirectionArg::Both => PartitionDirection::Both,
                        };
                        let protocol = protocol.map(|p| match p {
                            FaultNetworkProtocolArg::Tcp => NetworkProtocol::Tcp,
                            FaultNetworkProtocolArg::Udp => NetworkProtocol::Udp,
                            FaultNetworkProtocolArg::Icmp => NetworkProtocol::Icmp,
                        });
                        (
                            run,
                            InjectFaultRequest::NetworkPartition {
                                id,
                                from,
                                to,
                                direction,
                                interface,
                                protocol,
                                ports,
                            },
                        )
                    }
                    FaultNetCommand::Netem {
                        run,
                        vm,
                        interface,
                        delay_ms,
                        jitter_ms,
                        loss_percent,
                        corrupt_percent,
                        duplicate_percent,
                        reorder_percent,
                        rate_kbit,
                        id,
                    } => {
                        runs::validate_run_id(&run)?;
                        if let Some(id) = id.as_deref() {
                            runs::validate_run_id(id)?;
                        }
                        (
                            run,
                            InjectFaultRequest::NetworkNetem {
                                id,
                                vm,
                                interface,
                                delay_ms,
                                jitter_ms,
                                loss_percent,
                                corrupt_percent,
                                duplicate_percent,
                                reorder_percent,
                                rate_kbit,
                            },
                        )
                    }
                },
                _ => unreachable!(),
            };
            let body = serde_json::to_value(request)?;
            let raw = client.request_json_with_body(
                Method::POST,
                &format!("/api/v1/runs/{run}/faults"),
                &body,
            )?;
            let fault: FaultView = serde_json::from_value(raw)?;
            if args.json {
                print_json(&fault)?;
            } else {
                print_fault(&fault);
            }
        }
    }
    Ok(())
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_fault(fault: &FaultView) {
    println!(
        "Fault: {} kind={} target={} state={}",
        fault.id, fault.kind, fault.target, fault.state
    );
    if let Some(error) = &fault.error {
        println!("Error: {error}");
    }
}

fn print_faults(faults: &[FaultView]) {
    print_table(
        &["ID", "KIND", "TARGET", "STATE", "ERROR"],
        faults.iter().map(|f| {
            vec![
                f.id.clone(),
                f.kind.clone(),
                f.target.clone(),
                f.state.clone(),
                f.error.clone().unwrap_or_default(),
            ]
        }),
    );
}
