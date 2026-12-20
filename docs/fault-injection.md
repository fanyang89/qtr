# Host-Side Fault Injection

`qtr` injects, observes, and heals network and block faults on the host side of a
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

## Block I/O faults

Use an **expendable data disk**. A guest can lose data or remount a filesystem
read-only after an error. Healing restores the host I/O path; it cannot undo
guest-side damage. Keep the OS and control channel on separate devices.

### Prerequisites

Use local Linux `qemu:///session` for the whole suite. The server needs
libvirt QEMU monitor access and permission to inspect the QEMU process's
`/proc/<tid>/fd`. The native modes also accept `qemu:///system` when both
permissions are available. The worker modes (`flushError`, `volatileCache`,
`powerLoss`) require session QEMU under the server UID in the same network
namespace. Only the session configuration has been tested, with QEMU 11.1.3
and libvirt 12.6.0. The server checks the live graph, including `query-block`
children and the virtio PCI alias. Older versions may lack those fields,
`delay-ns`, or support for switching a raw child. Worker modes require
blkdebug child permissions and a multi-node `blockdev-reopen`. QEMU holds
the original file's write lock through a guard node while the guest uses
the worker. This excludes other writers that honor QEMU image locking.

Create a raw clone through `POST /api/v1/runs/{id}/resources` using a raw
base and a filesystem supporting reflinks:

```json
{"kind":"imageClone","sourceImageId":"blank.raw","request":{"id":"n1-wal.raw"}}
```

Include this entry in the managed VM request's `disks`, then start the VM:

```json
{"imageId":"n1-wal.raw","format":"raw","bus":"virtio-blk","blockFaults":true}
```

The opt-in sets error reporting and a full-size storage slice, retaining a
raw parent in QEMU. Other disks keep their usual XML and I/O path. The VM and
clone must belong to this run. Shared, read-only, replaced and ambiguous
targets are rejected. Avoid external VM changes during an experiment.
Choose capacity before defining the VM. qtr rejects resizing disks with
fixed storage slices, including offline expansion. External image resizing
leaves the slice at its original size and prevents injection.

### Injection and observation

Use `POST /api/v1/runs/{id}/faults`, for example:

```json
{"kind":"block","vm":"n1","imageId":"n1-wal.raw","mode":"writeLatency","delayMs":200}
```

| CLI mode | REST `mode` | Behavior until heal |
| --- | --- | --- |
| `read-eio`, `write-eio` | `readEio`, `writeEio` | Fail matching requests with EIO |
| `read-latency`, `write-latency` | `readLatency`, `writeLatency` | Delay matching I/O by `delayMs` |
| `flush-error` | `flushError` | Fail flush requests with EIO |
| `flush-stall` | `flushStall` | Delay each flush by `delayMs` |
| `volatile-cache` | `volatileCache` | Buffer writes until flush, heal or simulated loss |
| `power-loss` | `powerLoss` | Cut power to an active cache by ID; subsequent I/O fails |

Only latency and stall accept `delayMs` (required, 1–5000). Values apply per
block request. Guest caching, merging and splitting can change application
latency. To test flush, write first, then call `fsync` on the same device.

```bash
target=(--run demo --vm n1 --image n1-wal.raw)
qtr fault block write-latency "${target[@]}" --delay-ms 200 --id slow
qtr fault observe --run demo slow
qtr fault heal --run demo slow
qtr fault block flush-error "${target[@]}" --id flush
qtr fault heal --run demo flush
```

One unhealed fault per disk. `activeOnHost` checks the actual attachment.
Native blkdebug has no per-rule hit count here; verify effects with the
workload. On apply errors inspect `qtr fault list --run demo` and heal any
failed records before retrying. Cleanup heals in reverse order. If a worker
dies, live recovery may fail with 409. Stop the disposable VM and retry
cleanup. A VM stop removes runtime filters; they are not reapplied on boot.

### Disk power loss

```bash
qtr fault block volatile-cache "${target[@]}" --id cache1
# Write A, flush, then overwrite A without flushing. Check dirtySectors.
qtr fault observe --run demo cache1
qtr fault block power-loss "${target[@]}" --id cache1
qtr fault observe --run demo cache1
qtr fault heal --run demo cache1
# Read A with direct I/O. Finish by explicitly releasing the run.
qtr run cleanup demo
```

`powerLoss` requires `id` of the active cache with the same VM and image.
It records intent and outcome in run events and returns the existing fault.
Repeating it preserves the original `lostSectors` and records at most one
request and one completion per cache ID. If recording the outcome fails,
retry with the same ID before healing. The VM keeps running.
Use direct I/O to avoid guest page-cache hits and quiesce the workload at
the desired boundary. This models **disk** power loss at the worker's
serialized request boundary. It does not simulate CPU reset, torn sectors
or an interrupted physical flush.

The local worker overlays up to 64 MiB of dirty 512-byte sectors in memory
(overflow returns EIO). It commits dirty sectors and calls `sync_data` on
flush. If a write or sync fails during commit, `persistenceUncertain` is
true: the clone may already contain some new data. The worker retains all
pending sectors and rejects `powerLoss` until a complete flush succeeds.
Discard that trial. Normal heal retries the commit. Power loss discards pending writes before
heal; previously successful flushes survive. The boundary includes all
flushes reaching the worker, including QEMU-generated ones. No FUA, discard
or write-zeroes extensions are advertised by the single-connection NBD
worker. Observe `dirtySectors`, `flushRequests` and `lostSectors`. The worker
can survive a qtr server process restart. Killing the entire service cgroup
can also kill the worker and lose pending writes.

### Why two paths?

`python3 e2e/block-fault/qmp_probe.py` exercises a disposable QEMU graph.
QEMU rejected in-place `inject-error` edits. Switching the raw `file`
child to a new blkdebug node and back worked for reads, writes and bounded
flush stalls. With a real dirty guest disk, persistent flush errors blocked
the switch back (`Error flushing drive: Input/output error`). The local
worker can clear that error over an independent control socket before QMP
reopens the disk. It also implements the volatile write boundary missing
from blkdebug.

Run `task e2e:block-fault` on x86-64 Linux with KVM, session libvirt, `qemu-io`,
reflink-capable checkout, GCC, glibc, cpio and a readable running kernel
under `/boot` with built-in virtio PCI/block, serial and devtmpfs support.
The harness creates a temporary session network for provisioning, removes
the NIC and boots a serial probe from an initramfs. It checks two disks,
server restart, repeated heal, 50 loss cycles, replacement conflicts and
cleanup retry. Expected negative tests log HTTP 409.
