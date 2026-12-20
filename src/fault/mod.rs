//! Host-side fault injection, observation, and healing dispatch.
pub mod block;
pub mod network;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runs::{RunFault, RunStore};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum PartitionDirection {
    OneWay,
    #[default]
    Both,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NetworkProtocol {
    Tcp,
    Udp,
    Icmp,
}

impl NetworkProtocol {
    pub fn as_nft(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Icmp => "icmp",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum InjectFaultRequest {
    /// Target a managed raw virtio-blk clone prepared with blockFaults.
    #[serde(rename_all = "camelCase")]
    Block {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        vm: String,
        image_id: String,
        mode: block::Mode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(minimum = 1, maximum = 5000)]
        delay_ms: Option<u32>,
    },
    /// Disconnect the virtual NIC link via libvirt (zero extra privileges).
    NetworkLink {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        vm: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interface: Option<String>,
    },
    /// Isolate traffic between disjoint VM groups on the same host bridge using nftables.
    NetworkPartition {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        from: Vec<String>,
        to: Vec<String>,
        #[serde(default)]
        direction: PartitionDirection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interface: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<NetworkProtocol>,
        #[serde(default)]
        ports: Vec<u16>,
    },
    /// Apply tc netem shaping to a VM's host TAP device (host egress = guest inbound).
    #[serde(rename_all = "camelCase")]
    NetworkNetem {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        vm: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interface: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delay_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        jitter_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loss_percent: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        corrupt_percent: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duplicate_percent: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reorder_percent: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate_kbit: Option<u64>,
    },
}

#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FaultObservation {
    pub fault_id: String,
    pub kind: String,
    pub state: String,
    pub active_on_host: bool,
    pub counters: Value,
}

#[derive(Debug)]
pub enum FaultError {
    BadRequest(anyhow::Error),
    NotFound(String),
    Forbidden(String),
    Conflict(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for FaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(err) | Self::Internal(err) => err.fmt(f),
            Self::NotFound(msg) | Self::Forbidden(msg) | Self::Conflict(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for FaultError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::BadRequest(err) | Self::Internal(err) => Some(err.as_ref()),
            Self::NotFound(_) | Self::Forbidden(_) | Self::Conflict(_) => None,
        }
    }
}

impl From<anyhow::Error> for FaultError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

pub fn apply_fault(
    connect_uri: &str,
    runs: &RunStore,
    root: &std::path::Path,
    run_id: &str,
    request: InjectFaultRequest,
) -> Result<RunFault, FaultError> {
    let run = runs
        .get(run_id)?
        .ok_or_else(|| FaultError::NotFound(format!("run {run_id} not found")))?;
    if run.state != "active" {
        return Err(FaultError::Conflict(format!("run {run_id} is not active")));
    }
    match request {
        InjectFaultRequest::Block { .. } => block::apply(connect_uri, runs, root, &run, &request),
        InjectFaultRequest::NetworkLink { id, vm, interface } => network::apply_link_down(
            connect_uri,
            runs,
            &run,
            id.as_deref(),
            &vm,
            interface.as_deref(),
        ),
        InjectFaultRequest::NetworkPartition {
            id,
            from,
            to,
            direction,
            interface,
            protocol,
            ports,
        } => network::apply_partition(
            connect_uri,
            runs,
            &run,
            id.as_deref(),
            &from,
            &to,
            direction,
            interface.as_deref(),
            protocol,
            &ports,
        ),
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
        } => network::apply_netem(
            connect_uri,
            runs,
            &run,
            id.as_deref(),
            &vm,
            interface.as_deref(),
            network::NetemSpec {
                delay_ms,
                jitter_ms,
                loss_percent,
                corrupt_percent,
                duplicate_percent,
                reorder_percent,
                rate_kbit,
            },
        ),
    }
}

/// Undo a recorded fault using its persisted host-side handle.
pub fn heal_fault(connect_uri: &str, fault: &RunFault) -> Result<()> {
    match fault.kind.as_str() {
        "block" => block::heal(connect_uri, fault),
        "noop" => {
            if fault.handle == "fail" {
                bail!("simulated noop fault heal failure");
            }
            Ok(())
        }
        "network_link" => network::heal_link_down(connect_uri, fault),
        "network_partition" => network::heal_partition(connect_uri, fault),
        "network_netem" => network::heal_netem(connect_uri, fault),
        other => bail!("unsupported fault kind for heal: {other}"),
    }
}

pub fn observe_fault(connect_uri: &str, fault: &RunFault) -> Result<FaultObservation, FaultError> {
    match fault.kind.as_str() {
        "block" => {
            block::observe(connect_uri, fault).map_err(|e| FaultError::Conflict(format!("{e:#}")))
        }
        "noop" => Ok(FaultObservation {
            fault_id: fault.id.clone(),
            kind: fault.kind.clone(),
            state: fault.state.clone(),
            active_on_host: fault.state == "active",
            counters: serde_json::json!({}),
        }),
        "network_link" => network::observe_link_down(connect_uri, fault),
        "network_partition" => network::observe_partition(connect_uri, fault),
        "network_netem" => network::observe_netem(connect_uri, fault),
        other => Err(FaultError::Internal(anyhow::anyhow!(
            "unsupported fault kind for observe: {other}"
        ))),
    }
}
