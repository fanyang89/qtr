# Host-Side Fault Injection

`qtr` injects, observes, and heals network faults on the host side of a
[server-managed run](managed-runs.md) so control and recovery remain independent
when a guest hangs, panics, or loses connectivity.

Every fault is recorded in the run journal before touching the host. Run cleanup
heals all unhealed faults in reverse creation order before tearing down VMs,
media, or disks. If healing fails, cleanup returns `409 Conflict` and leaves
resources intact so it can be retried.

## Privilege Tiers

| Fault kind | Mechanism | Extra privilege |
| --- | --- | --- |
| `networkLink` | libvirt live `<link state='down'/'up'/>` update | None |
| `networkPartition` | Isolated `nftables` `table bridge qtr_flt_*` forward hook | `CAP_NET_ADMIN` |
| `networkNetem` | `tc qdisc add dev <tap> root handle <id>: netem` | `CAP_NET_ADMIN` |

Partition and netem commands run on the qtr server and require the local libvirt
URI `qemu:///system` or `qemu:///session`.

When `qtr` lacks `CAP_NET_ADMIN`, `networkPartition` and `networkNetem` return
`403 Forbidden` before mutating the journal or host. To grant `CAP_NET_ADMIN`
to the systemd service without running `qtr` as root:

```sh
sudo qtr host setup-fault-net
sudo systemctl daemon-reload
sudo systemctl restart qtr.service
```

Use `--dry-run` to inspect the generated drop-in
(`/etc/systemd/system/qtr.service.d/fault-net.conf`), which adds
`AmbientCapabilities=CAP_NET_ADMIN`, `CapabilityBoundingSet=CAP_NET_ADMIN`, and
`AF_NETLINK` to `RestrictAddressFamilies`. Both `nft` (`nftables`) and `tc`
(`iproute`) must be installed.

## Network Fault Semantics

- **`networkLink`**: disconnects a single guest virtual NIC by updating live
  libvirt device XML. Healing restores `<link state='up'/>` and is a no-op if
  the VM is already stopped or undefined. An already disconnected NIC or a
  pending link fault on the same NIC returns `409 Conflict`.
- **`networkPartition`**: drops traffic between disjoint groups of VMs owned by
  the same run and attached to the same host bridge. Rules live in a dedicated
  `table bridge qtr_flt_*` on `hook forward` matching TAP interface indices
  (`iif` and `oif`). Observation reports an inactive partition if a TAP disappears,
  its index changes, or the forward drop rule count differs from the expected count.
  Because it never touches `input` or `output` hooks, host-to-guest
  SSH and management traffic remain reachable. When `--port` is specified, both
  `dport` and `sport` are filtered for the selected protocol (default `tcp`).
- **`networkNetem`**: applies latency, jitter, packet loss, corruption,
  duplication, reordering, and/or rate limiting on the root qdisc of a VM's host
  TAP device. **Direction:** egress from the host TAP device is **guest inbound**
  traffic. Only one unhealed `networkNetem` fault may target a given TAP device
  at a time. Injection rejects configured root shaping (for example HTB).
  Some libvirt versions install an empty `noqueue` root with a nonzero handle
  on each new TAP. qtr journals this handle before detaching `noqueue` and
  restores it on heal, including after a server restart. Recovery checks the
  interface index, VM identity, and netem handle before deleting a qdisc.
  qtr uses `tc qdisc add` for both installation and restoration. If a different
  configured root blocks restoration, inspect `tc -s qdisc show dev <tap>`
  and resolve the conflict before retrying cleanup. Heal before downgrading
  to a server that does not restore `noqueue`.

See the [real KVM test](../e2e/network-faults/README.md) for host prerequisites,
traffic measurements and recovery checks.

## REST API

All endpoints are authenticated and relative to `/api/v1`:

| Method | Path | Behavior |
| --- | --- | --- |
| `GET` | `/runs/{id}/faults` | List recorded faults for a run |
| `POST` | `/runs/{id}/faults` | Inject a fault (`201 Created`) |
| `GET` | `/runs/{id}/faults/{faultId}/observe` | Check live host state and read counters |
| `POST` | `/runs/{id}/faults/{faultId}/heal` | Heal one fault (idempotent) |
| `POST` | `/runs/{id}/faults/heal-all` | Heal all unhealed faults in reverse order |

## CLI Examples

```sh
# Disconnect a VM's NIC link (zero extra privileges)
qtr fault net link-down --run my-run --vm n1 --interface peer

# Isolate Raft peer traffic between n1 and (n2, n3) while keeping SSH open
qtr fault net partition --run my-run --from n1 --to n2 --to n3 \
  --direction both --protocol tcp --port 2380

# Add 40 ms ± 10 ms delay and 2% loss to guest inbound traffic on n1
qtr fault net netem --run my-run --vm n1 --delay-ms 40 --jitter-ms 10 --loss-percent 2

# Verify live rules and drop/packet counters
qtr fault observe --run my-run <fault-id>

# Heal one fault or all active faults
qtr fault heal --run my-run <fault-id>
qtr fault heal-all --run my-run
```

Pass `--json` for machine-readable output. Connection settings match `qtr run`
(`--api-url` / `QTR_API_URL`, `--token` / `QTR_API_TOKEN`, `--token-file` /
`QTR_API_TOKEN_FILE`).
