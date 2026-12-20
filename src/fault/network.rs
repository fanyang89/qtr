//! Host-side network faults: libvirt link toggle, bridge nftables partitions, and tc netem.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    fault::{FaultError, FaultObservation, NetworkProtocol, PartitionDirection},
    libvirt::Connect,
    runs::{self, Run, RunFault, RunStore},
    vm::{self, LiveVmInterface},
};
use virt::network::Network;

const CAP_NET_ADMIN_BIT: u32 = 12;
const MAX_DELAY_MS: u32 = 60_000;
const MAX_RATE_KBIT: u64 = 100_000_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetemSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrupt_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reorder_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_kbit: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct NetworkLinkHandle {
    vm: String,
    uuid: String,
    interface_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct NetworkPartitionHandle {
    table: String,
    bridge: String,
    edges: Vec<(String, String)>,
    #[serde(default)]
    indices: BTreeMap<String, u32>,
}

impl NetworkPartitionHandle {
    fn active(&self, has_ports: bool, rules: usize) -> Result<bool> {
        if self.edges.is_empty() || rules != self.edges.len() * if has_ports { 2 } else { 1 } {
            return Ok(false);
        }
        for (tap, index) in &self.indices {
            if tap_index(tap)? != Some(*index) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct NetworkNetemHandle {
    #[serde(default)]
    previous_noqueue: Option<String>,
    vm: String,
    uuid: String,
    interface_id: String,
    tap: String,
    ifindex: u32,
    qdisc: String,
}

fn tap_index(tap: &str) -> Result<Option<u32>> {
    validate_tap_name(tap)?;
    match fs::read_to_string(format!("/sys/class/net/{tap}/ifindex")) {
        Ok(text) => Ok(Some(text.trim().parse()?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn require_index(tap: &str) -> Result<u32, FaultError> {
    tap_index(tap)?.ok_or_else(|| FaultError::Conflict(format!("TAP {tap} disappeared")))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NetemStats {
    pub sent_packets: u64,
    pub dropped: u64,
    pub overlimits: u64,
    pub requeues: u64,
}

pub(crate) fn has_cap_net_admin_from_status(status_text: &str) -> bool {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:")
            && let Ok(mask) = u64::from_str_radix(rest.trim(), 16)
        {
            return (mask & (1_u64 << CAP_NET_ADMIN_BIT)) != 0;
        }
    }
    false
}

pub(crate) fn process_has_cap_net_admin() -> bool {
    fs::read_to_string("/proc/self/status")
        .map(|text| has_cap_net_admin_from_status(&text))
        .unwrap_or(false)
}

fn require_host_network(uri: &str) -> Result<(), FaultError> {
    if !process_has_cap_net_admin() {
        return Err(FaultError::Forbidden(
            "host-side network faults require CAP_NET_ADMIN; run 'sudo qtr host setup-fault-net' or configure AmbientCapabilities=CAP_NET_ADMIN on qtr.service".to_string(),
        ));
    }
    require_local_qemu(uri)
}

fn require_local_qemu(uri: &str) -> Result<(), FaultError> {
    if matches!(uri, "qemu:///system" | "qemu:///session") {
        return Ok(());
    }
    Err(FaultError::Conflict(
        "host network commands require qemu:///system or qemu:///session".into(),
    ))
}

pub(crate) fn validate_tap_name(dev: &str) -> Result<()> {
    if dev.is_empty() || dev.len() > 15 {
        bail!("invalid host TAP interface name {dev:?}");
    }
    if dev == "lo" {
        bail!("refusing to target loopback interface {dev:?}");
    }
    if !dev
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        bail!("invalid characters in host TAP interface name {dev:?}");
    }
    Ok(())
}

fn validate_optional_fault_id(id: Option<&str>) -> Result<(), FaultError> {
    if let Some(id) = id {
        runs::validate_run_id(id).map_err(FaultError::BadRequest)?;
    }
    Ok(())
}

fn resolve_vm_interface(
    connect_uri: &str,
    run: &Run,
    vm_name: &str,
    interface_id: Option<&str>,
) -> Result<(String, LiveVmInterface), FaultError> {
    let resource = run
        .resources
        .iter()
        .find(|r| r.kind == "vm" && r.id == vm_name && r.state == "ready")
        .ok_or_else(|| {
            FaultError::BadRequest(anyhow::anyhow!(
                "VM {vm_name} is not an active resource owned by run {}",
                run.id
            ))
        })?;
    let interfaces = vm::inspect_live_interfaces(connect_uri, vm_name, &resource.token)
        .map_err(|error| FaultError::Conflict(error.to_string()))?;
    let chosen = match interface_id {
        Some(requested) => interfaces
            .into_iter()
            .find(|iface| {
                iface.id == requested
                    || iface.mac.as_deref() == Some(requested)
                    || iface.target_dev.as_deref() == Some(requested)
            })
            .ok_or_else(|| {
                FaultError::BadRequest(anyhow::anyhow!(
                    "interface {requested:?} not found on VM {vm_name}"
                ))
            })?,
        None => match interfaces.len() {
            0 => {
                return Err(FaultError::Conflict(format!(
                    "VM {vm_name} has no supported network interfaces"
                )));
            }
            1 => interfaces.into_iter().next().unwrap(),
            _ => {
                let ids = interfaces
                    .iter()
                    .map(|iface| iface.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(FaultError::BadRequest(anyhow::anyhow!(
                    "VM {vm_name} has multiple interfaces ({ids}); specify interface"
                )));
            }
        },
    };
    Ok((resource.token.clone(), chosen))
}

fn resolve_bridge_name(connect_uri: &str, iface: &LiveVmInterface) -> Result<String, FaultError> {
    if let Some(bridge) = iface.bridge.as_deref().filter(|b| !b.is_empty()) {
        return Ok(bridge.to_string());
    }
    if let Some(network_name) = iface.network.as_deref().filter(|n| !n.is_empty()) {
        let conn = Connect::open_read_only(Some(connect_uri))
            .map_err(|error| FaultError::Internal(error.into()))?;
        let net = Network::lookup_by_name(&conn, network_name)
            .map_err(|error| FaultError::Conflict(format!("network {network_name:?}: {error}")))?;
        if let Ok(bridge) = net.get_bridge_name()
            && !bridge.is_empty()
        {
            return Ok(bridge);
        }
    }
    Err(FaultError::Conflict(format!(
        "interface {:?} is not attached to a host bridge",
        iface.id
    )))
}

fn check_link_available(run: &Run, vm: &str, iface: &LiveVmInterface) -> Result<(), FaultError> {
    if !iface.link_up
        || run.faults.iter().any(|f| {
            f.kind == "network_link"
                && f.state != "healed"
                && f.target == vm
                && f.spec["interface"] == iface.id
        })
    {
        return Err(FaultError::Conflict(format!(
            "interface {vm}/{} is already down or has an unhealed link fault",
            iface.id
        )));
    }
    Ok(())
}

pub(crate) fn apply_link_down(
    connect_uri: &str,
    runs: &RunStore,
    run: &Run,
    fault_id: Option<&str>,
    vm_name: &str,
    interface_id: Option<&str>,
) -> Result<RunFault, FaultError> {
    validate_optional_fault_id(fault_id)?;
    let (uuid, iface) = resolve_vm_interface(connect_uri, run, vm_name, interface_id)?;
    check_link_available(run, vm_name, &iface)?;
    let handle = NetworkLinkHandle {
        vm: vm_name.to_string(),
        uuid: uuid.clone(),
        interface_id: iface.id.clone(),
    };
    let handle_json = serde_json::to_string(&handle).map_err(|e| FaultError::Internal(e.into()))?;
    let spec = json!({
        "vm": vm_name,
        "interface": iface.id,
        "link": "down",
    });
    let fault = runs
        .reserve_fault(
            &run.id,
            fault_id,
            "network_link",
            vm_name,
            &spec,
            &handle_json,
        )
        .map_err(|error| FaultError::Conflict(error.to_string()))?;
    match vm::set_live_interface_link(connect_uri, vm_name, &uuid, &iface.id, false) {
        Ok(_) => Ok(runs.set_fault_state(&fault.id, "active", None)?),
        Err(error) => {
            let message = error.to_string();
            let _ = runs.set_fault_state(&fault.id, "failed", Some(&message));
            Err(FaultError::Conflict(message))
        }
    }
}

pub(crate) fn heal_link_down(connect_uri: &str, fault: &RunFault) -> Result<()> {
    let handle: NetworkLinkHandle =
        serde_json::from_str(&fault.handle).context("corrupt network_link fault handle")?;
    vm::set_live_interface_link(
        connect_uri,
        &handle.vm,
        &handle.uuid,
        &handle.interface_id,
        true,
    )?;
    Ok(())
}

pub(crate) fn observe_link_down(
    connect_uri: &str,
    fault: &RunFault,
) -> Result<FaultObservation, FaultError> {
    let handle: NetworkLinkHandle = serde_json::from_str(&fault.handle)
        .map_err(|e| FaultError::Internal(anyhow::anyhow!("corrupt network_link handle: {e}")))?;
    let link_up = vm::get_live_interface_link_state(
        connect_uri,
        &handle.vm,
        &handle.uuid,
        &handle.interface_id,
    )
    .map_err(|e| FaultError::Conflict(e.to_string()))?;
    Ok(FaultObservation {
        fault_id: fault.id.clone(),
        kind: fault.kind.clone(),
        state: fault.state.clone(),
        active_on_host: link_up == Some(false),
        counters: json!({ "linkUp": link_up }),
    })
}

fn build_partition_nft_script(
    handle: &NetworkPartitionHandle,
    protocol: Option<NetworkProtocol>,
    ports: &[u16],
) -> String {
    let table = &handle.table;
    let mut script = format!(
        "create table bridge {table}\nadd chain bridge {table} forward {{ type filter hook forward priority 0; policy accept; }}\n"
    );
    let port_list = ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    for (src_tap, dst_tap) in &handle.edges {
        let pair = format!(
            "meta iif {} meta oif {}",
            handle.indices[src_tap], handle.indices[dst_tap]
        );
        if ports.is_empty() {
            match protocol {
                None => {
                    script.push_str(&format!(
                        "add rule bridge {table} forward {pair} counter drop\n"
                    ));
                }
                Some(proto) => {
                    script.push_str(&format!(
                        "add rule bridge {table} forward {pair} meta l4proto {} counter drop\n",
                        proto.as_nft()
                    ));
                }
            }
        } else {
            let proto = protocol.unwrap_or(NetworkProtocol::Tcp).as_nft();
            script.push_str(&format!(
                "add rule bridge {table} forward {pair} {proto} dport {{ {port_list} }} counter drop\n"
            ));
            script.push_str(&format!(
                "add rule bridge {table} forward {pair} {proto} sport {{ {port_list} }} counter drop\n"
            ));
        }
    }
    script
}

pub(crate) fn parse_nft_table_counters(json_text: &str) -> Result<(usize, u64, u64)> {
    let doc: Value = serde_json::from_str(json_text).context("failed to parse nft JSON output")?;
    let items = doc
        .get("nftables")
        .and_then(Value::as_array)
        .context("nft JSON output missing nftables array")?;
    let mut rules = 0_usize;
    let mut packets = 0_u64;
    let mut bytes = 0_u64;
    for item in items {
        if let Some(rule) = item.get("rule")
            && rule["chain"] == "forward"
            && rule["expr"]
                .as_array()
                .is_some_and(|exprs| exprs.iter().any(|e| e.get("drop").is_some()))
        {
            rules += 1;
            if let Some(exprs) = rule.get("expr").and_then(Value::as_array) {
                for expr in exprs {
                    if let Some(counter) = expr.get("counter") {
                        packets += counter.get("packets").and_then(Value::as_u64).unwrap_or(0);
                        bytes += counter.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                    }
                }
            }
        }
    }
    Ok((rules, packets, bytes))
}

struct PartitionTargets {
    from: Vec<String>,
    to: Vec<String>,
    ports: Vec<u16>,
}

fn validate_partition_args(
    from: &[String],
    to: &[String],
    protocol: Option<NetworkProtocol>,
    ports: &[u16],
) -> Result<PartitionTargets, FaultError> {
    if from.is_empty() || to.is_empty() {
        return Err(FaultError::BadRequest(anyhow::anyhow!(
            "partition requires non-empty from and to VM lists"
        )));
    }
    let mut from_set = BTreeSet::new();
    let mut from_dedup = Vec::new();
    for vm in from {
        if from_set.insert(vm.as_str()) {
            from_dedup.push(vm.clone());
        }
    }
    let mut to_set = BTreeSet::new();
    let mut to_dedup = Vec::new();
    for vm in to {
        if from_set.contains(vm.as_str()) {
            return Err(FaultError::BadRequest(anyhow::anyhow!(
                "partition from and to groups must be disjoint (VM {vm:?} appears in both)"
            )));
        }
        if to_set.insert(vm.as_str()) {
            to_dedup.push(vm.clone());
        }
    }
    if ports.contains(&0) {
        return Err(FaultError::BadRequest(anyhow::anyhow!(
            "partition ports must be in 1..=65535"
        )));
    }
    if protocol == Some(NetworkProtocol::Icmp) && !ports.is_empty() {
        return Err(FaultError::BadRequest(anyhow::anyhow!(
            "ports cannot be specified with protocol icmp"
        )));
    }
    let mut port_set = BTreeSet::new();
    let mut port_dedup = Vec::new();
    for &port in ports {
        if port_set.insert(port) {
            port_dedup.push(port);
        }
    }
    Ok(PartitionTargets {
        from: from_dedup,
        to: to_dedup,
        ports: port_dedup,
    })
}

fn run_nft_script(script: &str) -> Result<()> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to execute nft (is nftables installed?)")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .context("failed to write script to nft stdin")?;
    }
    let output = child.wait_with_output().context("failed to wait for nft")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("nft failed ({}): {}", output.status, stderr.trim());
    }
    Ok(())
}

fn nft_delete_table_idempotent(table: &str) -> Result<()> {
    let script = format!("add table bridge {table}\ndelete table bridge {table}\n");
    run_nft_script(&script)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_partition(
    connect_uri: &str,
    runs: &RunStore,
    run: &Run,
    fault_id: Option<&str>,
    from: &[String],
    to: &[String],
    direction: PartitionDirection,
    interface_id: Option<&str>,
    protocol: Option<NetworkProtocol>,
    ports: &[u16],
) -> Result<RunFault, FaultError> {
    validate_optional_fault_id(fault_id)?;
    let PartitionTargets {
        from: from_vms,
        to: to_vms,
        ports: port_list,
    } = validate_partition_args(from, to, protocol, ports)?;
    require_host_network(connect_uri)?;

    let mut indices = BTreeMap::new();
    let mut bridge: Option<String> = None;
    let mut from_taps = Vec::with_capacity(from_vms.len());
    let mut to_taps = Vec::with_capacity(to_vms.len());

    for vm_name in from_vms.iter().chain(to_vms.iter()) {
        let (_, iface) = resolve_vm_interface(connect_uri, run, vm_name, interface_id)?;
        let tap = iface.target_dev.clone().ok_or_else(|| {
            FaultError::Conflict(format!(
                "VM {vm_name} interface {:?} has no TAP device",
                iface.id
            ))
        })?;
        indices.insert(tap.clone(), require_index(&tap)?);
        let iface_bridge = resolve_bridge_name(connect_uri, &iface)?;
        if let Some(existing) = &bridge {
            if existing != &iface_bridge {
                return Err(FaultError::BadRequest(anyhow::anyhow!(
                    "partition VMs must share the same bridge (found {existing} and {iface_bridge})"
                )));
            }
        } else {
            bridge = Some(iface_bridge);
        }
        if from_taps.len() < from_vms.len() {
            from_taps.push(tap);
        } else {
            to_taps.push(tap);
        }
    }

    let bridge = bridge.unwrap();
    let mut edges = Vec::new();
    for src in &from_taps {
        for dst in &to_taps {
            edges.push((src.clone(), dst.clone()));
        }
    }
    if direction == PartitionDirection::Both {
        for src in &to_taps {
            for dst in &from_taps {
                edges.push((src.clone(), dst.clone()));
            }
        }
    }

    let table = format!("qtr_flt_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let handle = NetworkPartitionHandle {
        table: table.clone(),
        bridge: bridge.clone(),
        edges,
        indices,
    };
    let handle_json = serde_json::to_string(&handle).map_err(|e| FaultError::Internal(e.into()))?;
    let target = format!("{}->{}", from_vms.join(","), to_vms.join(","));
    let spec = json!({
        "from": from_vms,
        "to": to_vms,
        "direction": direction,
        "interface": interface_id,
        "protocol": protocol,
        "ports": port_list,
        "bridge": bridge,
    });
    let fault = runs
        .reserve_fault(
            &run.id,
            fault_id,
            "network_partition",
            &target,
            &spec,
            &handle_json,
        )
        .map_err(|error| FaultError::Conflict(error.to_string()))?;

    let script = build_partition_nft_script(&handle, protocol, &port_list);
    let applied = run_nft_script(&script).and_then(|()| {
        let output = Command::new("nft")
            .args(["-j", "list", "table", "bridge", &table])
            .output()
            .context("failed to verify nftables partition table")?;
        if !output.status.success() {
            bail!(
                "failed to verify nftables table {table}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let (rules, _, _) = parse_nft_table_counters(&String::from_utf8_lossy(&output.stdout))?;
        if !handle.active(!port_list.is_empty(), rules)? {
            bail!("incomplete partition rules in {table}");
        }
        Ok(())
    });
    match applied {
        Ok(()) => Ok(runs.set_fault_state(&fault.id, "active", None)?),
        Err(error) => {
            let _ = nft_delete_table_idempotent(&table);
            let message = error.to_string();
            let _ = runs.set_fault_state(&fault.id, "failed", Some(&message));
            Err(FaultError::Internal(error))
        }
    }
}

pub(crate) fn heal_partition(uri: &str, fault: &RunFault) -> Result<()> {
    require_host_network(uri)?;
    let handle: NetworkPartitionHandle =
        serde_json::from_str(&fault.handle).context("corrupt network_partition fault handle")?;
    nft_delete_table_idempotent(&handle.table)
}

pub(crate) fn observe_partition(
    uri: &str,
    fault: &RunFault,
) -> Result<FaultObservation, FaultError> {
    require_host_network(uri)?;
    let handle: NetworkPartitionHandle = serde_json::from_str(&fault.handle)
        .map_err(|e| FaultError::Internal(anyhow::anyhow!("corrupt partition handle: {e}")))?;
    let output = Command::new("nft")
        .args(["-j", "list", "table", "bridge", &handle.table])
        .output()
        .context("failed to execute nft to observe partition")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("No such file or directory") || stderr.contains("does not exist") {
            return Ok(FaultObservation {
                fault_id: fault.id.clone(),
                kind: fault.kind.clone(),
                state: fault.state.clone(),
                active_on_host: false,
                counters: json!({ "rules": 0, "droppedPackets": 0, "droppedBytes": 0 }),
            });
        }
        return Err(FaultError::Internal(anyhow::anyhow!(
            "nft list table failed: {}",
            stderr.trim()
        )));
    }
    let (rules, dropped_packets, dropped_bytes) =
        parse_nft_table_counters(&String::from_utf8_lossy(&output.stdout))?;
    let has_ports = fault.spec["ports"]
        .as_array()
        .is_some_and(|ports| !ports.is_empty());
    let active = handle.active(has_ports, rules)?;
    Ok(FaultObservation {
        fault_id: fault.id.clone(),
        kind: fault.kind.clone(),
        state: fault.state.clone(),
        active_on_host: active,
        counters: json!({
            "rules": rules,
            "droppedPackets": dropped_packets,
            "droppedBytes": dropped_bytes,
        }),
    })
}

fn validate_percent(name: &str, value: f64) -> Result<()> {
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        bail!("{name} must be between 0 and 100");
    }
    Ok(())
}

fn build_netem_tc_args(tap: &str, qdisc: &str, spec: &NetemSpec) -> Result<Vec<String>> {
    validate_tap_name(tap)?;
    let has_any = spec.delay_ms.is_some()
        || spec.jitter_ms.is_some()
        || spec.loss_percent.is_some()
        || spec.corrupt_percent.is_some()
        || spec.duplicate_percent.is_some()
        || spec.reorder_percent.is_some()
        || spec.rate_kbit.is_some();
    if !has_any {
        bail!("netem requires at least one shaping parameter");
    }
    if let Some(delay) = spec.delay_ms
        && delay > MAX_DELAY_MS
    {
        bail!("delayMs must be <= {MAX_DELAY_MS}");
    }
    if let Some(jitter) = spec.jitter_ms {
        if jitter > MAX_DELAY_MS {
            bail!("jitterMs must be <= {MAX_DELAY_MS}");
        }
        if spec.delay_ms.unwrap_or(0) == 0 {
            bail!("jitterMs requires delayMs > 0");
        }
    }
    if let Some(loss) = spec.loss_percent {
        validate_percent("lossPercent", loss)?;
    }
    if let Some(corrupt) = spec.corrupt_percent {
        validate_percent("corruptPercent", corrupt)?;
    }
    if let Some(duplicate) = spec.duplicate_percent {
        validate_percent("duplicatePercent", duplicate)?;
    }
    if let Some(reorder) = spec.reorder_percent {
        validate_percent("reorderPercent", reorder)?;
        if spec.delay_ms.unwrap_or(0) == 0 {
            bail!("reorderPercent requires delayMs > 0");
        }
    }
    if let Some(rate) = spec.rate_kbit
        && !(1..=MAX_RATE_KBIT).contains(&rate)
    {
        bail!("rateKbit must be between 1 and {MAX_RATE_KBIT}");
    }

    let mut args = vec![
        "qdisc".to_string(),
        "add".to_string(),
        "dev".to_string(),
        tap.to_string(),
        "root".to_string(),
        "handle".to_string(),
        qdisc.to_string(),
        "netem".to_string(),
    ];
    if let Some(delay) = spec.delay_ms {
        args.push("delay".to_string());
        args.push(format!("{delay}ms"));
        if let Some(jitter) = spec.jitter_ms {
            args.push(format!("{jitter}ms"));
        }
    }
    if let Some(loss) = spec.loss_percent {
        args.push("loss".to_string());
        args.push(format!("{loss}%"));
    }
    if let Some(corrupt) = spec.corrupt_percent {
        args.push("corrupt".to_string());
        args.push(format!("{corrupt}%"));
    }
    if let Some(duplicate) = spec.duplicate_percent {
        args.push("duplicate".to_string());
        args.push(format!("{duplicate}%"));
    }
    if let Some(reorder) = spec.reorder_percent {
        args.push("reorder".to_string());
        args.push(format!("{reorder}%"));
    }
    if let Some(rate) = spec.rate_kbit {
        args.push("rate".to_string());
        args.push(format!("{rate}kbit"));
    }
    Ok(args)
}

fn netem_stats(entries: &[Value], qdisc: &str) -> Option<NetemStats> {
    for entry in entries {
        if entry["kind"] == "netem" && entry["root"] == true && entry["handle"] == qdisc {
            return Some(NetemStats {
                sent_packets: entry.get("packets").and_then(Value::as_u64).unwrap_or(0),
                dropped: entry.get("drops").and_then(Value::as_u64).unwrap_or(0),
                overlimits: entry.get("overlimits").and_then(Value::as_u64).unwrap_or(0),
                requeues: entry.get("requeues").and_then(Value::as_u64).unwrap_or(0),
            });
        }
    }
    None
}

fn read_qdiscs(tap: &str) -> Result<Vec<Value>> {
    let output = Command::new("tc")
        .args(["-s", "-j", "qdisc", "show", "dev", tap])
        .output()
        .context("failed to execute tc to inspect qdiscs")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_idempotent_tc_del_error(&stderr) {
            return Ok(Vec::new());
        }
        bail!("tc qdisc show failed: {}", stderr.trim());
    }
    serde_json::from_slice(&output.stdout).context("failed to parse tc JSON output")
}

fn check_root_available(entries: &[Value]) -> Result<Option<String>, FaultError> {
    let mut previous = None;
    for entry in entries
        .iter()
        .filter(|e| e["root"] == true && e["handle"] != "0:")
    {
        // Recent libvirt creates an explicit noqueue even on a fresh TAP.
        if previous.is_none()
            && entry["kind"] == "noqueue"
            && entry["options"].as_object().is_some_and(|o| o.is_empty())
            && let Some(handle) = entry["handle"].as_str()
            && handle
                .strip_suffix(':')
                .and_then(|s| u16::from_str_radix(s, 16).ok())
                .is_some_and(|n| n != 0)
        {
            previous = Some(handle.to_owned());
            continue;
        }
        return Err(FaultError::Conflict(
            "TAP already has a configured root qdisc".into(),
        ));
    }
    Ok(previous)
}

fn verify_tap(uri: &str, handle: &NetworkNetemHandle) -> Result<()> {
    let iface = vm::current_live_interface(uri, &handle.vm, &handle.uuid, &handle.interface_id)?;
    if iface.and_then(|iface| iface.target_dev).as_ref() != Some(&handle.tap)
        || tap_index(&handle.tap)? != Some(handle.ifindex)
    {
        bail!("cannot verify ownership of netem on {}", handle.tap);
    }
    Ok(())
}

fn owned_netem(uri: &str, handle: &NetworkNetemHandle) -> Result<Option<NetemStats>> {
    if tap_index(&handle.tap)? != Some(handle.ifindex) {
        return Ok(None);
    }
    let stats = netem_stats(&read_qdiscs(&handle.tap)?, &handle.qdisc);
    if stats.is_some() {
        verify_tap(uri, handle)?;
    }
    Ok(stats)
}

fn restore_noqueue(uri: &str, handle: &NetworkNetemHandle) -> Result<()> {
    let Some(previous) = &handle.previous_noqueue else {
        return Ok(());
    };
    if tap_index(&handle.tap)? != Some(handle.ifindex) {
        return Ok(());
    }
    match check_root_available(&read_qdiscs(&handle.tap)?)? {
        Some(current) if &current == previous => return Ok(()),
        Some(_) => bail!("root qdisc changed on {}", handle.tap),
        None => {}
    }
    verify_tap(uri, handle)?;
    let output = Command::new("tc")
        .args([
            "qdisc",
            "add",
            "dev",
            &handle.tap,
            "root",
            "handle",
            previous,
            "noqueue",
        ])
        .output()?;
    if !output.status.success() {
        bail!(
            "cannot restore noqueue: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub(crate) fn is_idempotent_tc_del_error(stderr: &str) -> bool {
    [
        "Cannot find device",
        "No such file or directory",
        "Cannot delete qdisc with handle of zero",
        "No such file",
        "RTNETLINK answers: No such file or directory",
    ]
    .iter()
    .any(|marker| stderr.contains(marker))
}

fn delete_owned_netem(uri: &str, handle: &NetworkNetemHandle) -> Result<()> {
    if owned_netem(uri, handle)?.is_none() {
        return Ok(());
    }
    let output = Command::new("tc")
        .args([
            "qdisc",
            "del",
            "dev",
            &handle.tap,
            "root",
            "handle",
            &handle.qdisc,
        ])
        .output()
        .context("failed to execute tc (is iproute installed?)")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_idempotent_tc_del_error(&stderr) {
            return Ok(());
        }
        bail!("tc qdisc del failed ({}): {}", output.status, stderr.trim());
    }
    Ok(())
}

pub(crate) fn apply_netem(
    connect_uri: &str,
    runs: &RunStore,
    run: &Run,
    fault_id: Option<&str>,
    vm_name: &str,
    interface_id: Option<&str>,
    spec: NetemSpec,
) -> Result<RunFault, FaultError> {
    validate_optional_fault_id(fault_id)?;
    // Validate shaping parameters before checking host capabilities so callers see 400 on bad specs.
    let qdisc = format!("{:x}:", Uuid::new_v4().as_u128() % 0xfffe + 1);
    let _ = build_netem_tc_args("vnet-check", &qdisc, &spec).map_err(FaultError::BadRequest)?;
    require_host_network(connect_uri)?;

    let (uuid, iface) = resolve_vm_interface(connect_uri, run, vm_name, interface_id)?;
    let tap = iface.target_dev.clone().ok_or_else(|| {
        FaultError::Conflict(format!(
            "VM {vm_name} interface {:?} has no TAP device",
            iface.id
        ))
    })?;
    let args = build_netem_tc_args(&tap, &qdisc, &spec).map_err(FaultError::BadRequest)?;
    let ifindex = require_index(&tap)?;

    for existing in &run.faults {
        if existing.kind == "network_netem"
            && existing.state != "healed"
            && let Ok(existing_handle) =
                serde_json::from_str::<NetworkNetemHandle>(&existing.handle)
            && existing_handle.tap == tap
            && existing_handle.ifindex == ifindex
        {
            return Err(FaultError::Conflict(format!(
                "another unhealed network_netem fault ({}) already targets {tap}",
                existing.id
            )));
        }
    }

    let previous_noqueue = check_root_available(&read_qdiscs(&tap)?)?;
    let handle = NetworkNetemHandle {
        previous_noqueue,
        uuid,
        ifindex,
        qdisc,
        vm: vm_name.to_string(),
        interface_id: iface.id.clone(),
        tap: tap.clone(),
    };
    let handle_json = serde_json::to_string(&handle).map_err(|e| FaultError::Internal(e.into()))?;
    let spec_json = json!({
        "vm": vm_name,
        "interface": iface.id,
        "tap": tap,
        "direction": "guest_inbound",
        "delayMs": spec.delay_ms,
        "jitterMs": spec.jitter_ms,
        "lossPercent": spec.loss_percent,
        "corruptPercent": spec.corrupt_percent,
        "duplicatePercent": spec.duplicate_percent,
        "reorderPercent": spec.reorder_percent,
        "rateKbit": spec.rate_kbit,
    });
    let fault = runs
        .reserve_fault(
            &run.id,
            fault_id,
            "network_netem",
            vm_name,
            &spec_json,
            &handle_json,
        )
        .map_err(|error| FaultError::Conflict(error.to_string()))?;

    let mut added = false;
    let mut removed = false;
    let applied = (|| -> Result<()> {
        if let Some(previous) = &handle.previous_noqueue {
            if check_root_available(&read_qdiscs(&tap)?)?.as_ref() != Some(previous) {
                bail!("root qdisc changed on {tap}");
            }
            verify_tap(connect_uri, &handle)?;
            let output = Command::new("tc")
                .args(["qdisc", "del", "dev", &tap, "root", "handle", previous])
                .output()?;
            if !output.status.success() {
                bail!(
                    "cannot detach noqueue: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            removed = true;
        }
        verify_tap(connect_uri, &handle)?;
        let output = Command::new("tc")
            .args(&args)
            .output()
            .context("failed to execute tc (is iproute installed?)")?;
        if !output.status.success() {
            bail!(
                "tc qdisc add failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        added = true;
        if owned_netem(connect_uri, &handle)?.is_none() {
            bail!("netem qdisc did not appear on {tap}");
        }
        Ok(())
    })();

    match applied {
        Ok(()) => Ok(runs.set_fault_state(&fault.id, "active", None)?),
        Err(error) => {
            if added {
                let _ = delete_owned_netem(connect_uri, &handle);
            }
            if removed {
                let _ = restore_noqueue(connect_uri, &handle);
            }
            let message = error.to_string();
            let _ = runs.set_fault_state(&fault.id, "failed", Some(&message));
            Err(FaultError::Internal(error))
        }
    }
}

pub(crate) fn heal_netem(uri: &str, fault: &RunFault) -> Result<()> {
    require_host_network(uri)?;
    let handle: NetworkNetemHandle =
        serde_json::from_str(&fault.handle).context("corrupt network_netem fault handle")?;
    delete_owned_netem(uri, &handle)?;
    restore_noqueue(uri, &handle)
}

pub(crate) fn observe_netem(uri: &str, fault: &RunFault) -> Result<FaultObservation, FaultError> {
    require_host_network(uri)?;
    let handle: NetworkNetemHandle = serde_json::from_str(&fault.handle)
        .map_err(|e| FaultError::Internal(anyhow::anyhow!("corrupt netem handle: {e}")))?;
    let stats = owned_netem(uri, &handle)?;
    Ok(FaultObservation {
        fault_id: fault.id.clone(),
        kind: fault.kind.clone(),
        state: fault.state.clone(),
        active_on_host: stats.is_some(),
        counters: match stats {
            Some(s) => json!({
                "sentPackets": s.sent_packets,
                "dropped": s.dropped,
                "overlimits": s.overlimits,
                "requeues": s.requeues,
            }),
            None => json!({
                "sentPackets": 0,
                "dropped": 0,
                "overlimits": 0,
                "requeues": 0,
            }),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_netem_tc_args(tap: &str, spec: &NetemSpec) -> Result<Vec<String>> {
        super::build_netem_tc_args(tap, "1234:", spec)
    }

    #[test]
    fn host_commands_require_local_qemu() {
        for uri in ["qemu:///system", "qemu:///session"] {
            assert!(require_local_qemu(uri).is_ok());
        }
        for uri in [
            "qemu+ssh://host/system",
            "qemu://host/system",
            "test:///default",
        ] {
            assert!(require_local_qemu(uri).is_err());
        }
    }

    #[test]
    fn link_requires_up_interface_without_pending_fault() {
        let mut iface = vm::parse_live_interfaces_from_xml(
            "<domain><devices><interface type='network'/></devices></domain>",
        )
        .unwrap()
        .remove(0);
        let mut run = Run {
            id: "run".into(),
            state: "active".into(),
            resources: vec![],
            faults: vec![],
        };
        assert!(check_link_available(&run, "n1", &iface).is_ok());
        iface.link_up = false;
        assert!(check_link_available(&run, "n1", &iface).is_err());
        iface.link_up = true;
        run.faults.push(
            serde_json::from_value(json!({
                "id":"f", "kind":"network_link", "state":"active", "target":"n1",
                "spec":{"interface":iface.id}, "createdAtMs":1
            }))
            .unwrap(),
        );
        assert!(check_link_available(&run, "n1", &iface).is_err());
        assert!(check_link_available(&run, "n2", &iface).is_ok());
        run.faults[0].state = "healed".into();
        assert!(check_link_available(&run, "n1", &iface).is_ok());
    }

    #[test]
    fn parses_cap_net_admin_from_proc_status() {
        assert!(!has_cap_net_admin_from_status(
            "CapEff:\t0000000000000000\n"
        ));
        assert!(has_cap_net_admin_from_status("CapEff:\t0000000000001000\n"));
        assert!(has_cap_net_admin_from_status("CapEff:\t000001ffffffffff\n"));
        assert!(!has_cap_net_admin_from_status(
            "CapEff:\t0000000000000fff\n"
        ));
    }

    #[test]
    fn validates_tap_names() {
        assert!(validate_tap_name("vnet0").is_ok());
        assert!(validate_tap_name("qtr-tap_1.0").is_ok());
        assert!(validate_tap_name("").is_err());
        assert!(validate_tap_name("lo").is_err());
        assert!(validate_tap_name("a".repeat(16).as_str()).is_err());
        assert!(validate_tap_name("vnet0;rm").is_err());
    }

    #[test]
    fn builds_bridge_forward_nft_partition_scripts() {
        let handle = NetworkPartitionHandle {
            table: "qtr_flt_abc".into(),
            bridge: "br0".into(),
            edges: vec![("vnet1".into(), "vnet2".into())],
            indices: BTreeMap::from([("vnet1".into(), 2), ("vnet2".into(), 3)]),
        };
        let all = build_partition_nft_script(&handle, None, &[]);
        assert!(all.contains("create table bridge qtr_flt_abc"));
        assert!(all.contains("hook forward"));
        assert!(!all.contains("hook input"));
        assert!(!all.contains("hook output"));
        assert!(all.contains("meta iif 2 meta oif 3 counter drop"));

        let proto_only = build_partition_nft_script(&handle, Some(NetworkProtocol::Udp), &[]);
        assert!(proto_only.contains("meta l4proto udp counter drop"));

        let ports = build_partition_nft_script(&handle, Some(NetworkProtocol::Tcp), &[2379, 2380]);
        assert!(ports.contains("tcp dport { 2379, 2380 } counter drop"));
        assert!(ports.contains("tcp sport { 2379, 2380 } counter drop"));
    }

    #[test]
    fn parses_nft_table_counters() {
        let sample = r#"{
            "nftables": [
                {"metainfo": {"version": "1.1.6"}},
                {"rule": {"chain":"forward","expr": [{"match": {}}, {"counter": {"packets": 12, "bytes": 1024}}, {"drop": null}]}},
                {"rule": {"chain":"forward","expr": [{"counter": {"packets": 3, "bytes": 256}}, {"drop": null}]}},
                {"rule": {"chain":"forward","expr": [{"accept": null}]}}
            ]
        }"#;
        assert_eq!(parse_nft_table_counters(sample).unwrap(), (2, 15, 1280));
        let handle = NetworkPartitionHandle {
            table: "qtr_flt_abc".into(),
            bridge: "br0".into(),
            edges: vec![("a".into(), "b".into()), ("b".into(), "a".into())],
            indices: BTreeMap::new(),
        };
        assert!(!handle.active(false, 0).unwrap());
        assert!(!handle.active(false, 1).unwrap());
        assert!(handle.active(false, 2).unwrap());
        assert!(!handle.active(true, 2).unwrap());
        assert!(handle.active(true, 4).unwrap());
    }

    #[test]
    fn vanished_tap_is_inactive_and_needs_no_tc_or_libvirt_cleanup() {
        let tap = format!("qtr{}", &Uuid::new_v4().simple().to_string()[..12]);
        let handle = NetworkNetemHandle {
            previous_noqueue: Some("800d:".into()),
            vm: "n1".into(),
            uuid: "missing".into(),
            interface_id: "peer".into(),
            tap: tap.clone(),
            ifindex: 2,
            qdisc: "abcd:".into(),
        };
        assert!(owned_netem("invalid", &handle).unwrap().is_none());
        delete_owned_netem("invalid", &handle).unwrap();
        restore_noqueue("invalid", &handle).unwrap();
        let partition = NetworkPartitionHandle {
            table: "qtr_flt_abc".into(),
            bridge: "br0".into(),
            edges: vec![(tap.clone(), "vnet1".into())],
            indices: BTreeMap::from([(tap, 2)]),
        };
        assert!(!partition.active(false, 1).unwrap());
    }

    #[test]
    fn builds_and_validates_netem_args() {
        assert!(build_netem_tc_args("vnet1", &NetemSpec::default()).is_err());
        assert!(
            build_netem_tc_args(
                "vnet1",
                &NetemSpec {
                    jitter_ms: Some(10),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            build_netem_tc_args(
                "vnet1",
                &NetemSpec {
                    reorder_percent: Some(5.0),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            build_netem_tc_args(
                "vnet1",
                &NetemSpec {
                    loss_percent: Some(101.0),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            build_netem_tc_args(
                "vnet1",
                &NetemSpec {
                    rate_kbit: Some(0),
                    ..Default::default()
                }
            )
            .is_err()
        );

        let args = build_netem_tc_args(
            "vnet1",
            &NetemSpec {
                delay_ms: Some(50),
                jitter_ms: Some(10),
                loss_percent: Some(2.5),
                corrupt_percent: Some(1.0),
                duplicate_percent: Some(0.5),
                reorder_percent: Some(3.0),
                rate_kbit: Some(10_000),
            },
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "qdisc",
                "add",
                "dev",
                "vnet1",
                "root",
                "handle",
                "1234:",
                "netem",
                "delay",
                "50ms",
                "10ms",
                "loss",
                "2.5%",
                "corrupt",
                "1%",
                "duplicate",
                "0.5%",
                "reorder",
                "3%",
                "rate",
                "10000kbit"
            ]
        );
    }

    #[test]
    fn legacy_netem_handle_has_no_root_to_restore() {
        let handle: NetworkNetemHandle = serde_json::from_value(json!({
            "vm":"n1", "uuid":"old", "interface_id":"peer",
            "tap":"vnet0", "ifindex":42, "qdisc":"abc:"
        }))
        .unwrap();
        assert!(handle.previous_noqueue.is_none());
        restore_noqueue("invalid", &handle).unwrap();
    }

    #[test]
    fn libvirt_noqueue_can_be_restored_but_shaping_is_protected() {
        let root = json!({"kind":"noqueue","handle":"800d:","root":true,"options":{}});
        assert_eq!(
            check_root_available(&[root]).unwrap().as_deref(),
            Some("800d:")
        );
        for kind in ["htb", "fq_codel", "netem"] {
            let root = json!({"kind":kind,"handle":"800d:","root":true,"options":{}});
            assert!(check_root_available(&[root]).is_err());
        }
        for handle in ["", "1:2", "10000:"] {
            let root = json!({"kind":"noqueue","handle":handle,"root":true,"options":{}});
            assert!(check_root_available(&[root]).is_err());
        }
        let configured =
            json!({"kind":"noqueue","handle":"1:","root":true,"options":{"unknown":1}});
        assert!(check_root_available(&[configured]).is_err());
    }

    #[test]
    fn parses_tc_netem_stats_and_idempotent_errors() {
        let sample = r#"[
            {"kind": "noqueue", "handle": "0:", "packets": 0, "drops": 0, "overlimits": 0, "requeues": 0},
            {"kind": "netem", "root":true, "handle": "8001:", "packets": 42, "drops": 7, "overlimits": 1, "requeues": 2}
        ]"#;
        let entries: Vec<Value> = serde_json::from_str(sample).unwrap();
        assert!(check_root_available(&entries).is_err());
        assert!(
            check_root_available(&[json!({"root":true,"kind":"noqueue","handle":"0:"})]).is_ok()
        );
        assert!(check_root_available(&[json!({"root":true,"kind":"htb","handle":"1:"})]).is_err());
        assert_eq!(netem_stats(&entries, "8002:"), None);
        assert_eq!(
            netem_stats(&entries, "8001:"),
            Some(NetemStats {
                sent_packets: 42,
                dropped: 7,
                overlimits: 1,
                requeues: 2,
            })
        );
        assert_eq!(netem_stats(&[], "8001:"), None);
        assert!(is_idempotent_tc_del_error(
            "Error: Cannot find device \"vnet9\""
        ));
        assert!(is_idempotent_tc_del_error(
            "Error: Cannot delete qdisc with handle of zero."
        ));
        assert!(!is_idempotent_tc_del_error(
            "RTNETLINK answers: Operation not permitted"
        ));
    }
}
