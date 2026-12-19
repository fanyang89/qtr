# qtr Roadmap

This document records the agreed direction, target architecture, module boundaries, phased milestones, and non-goals for `qtr`.

## Direction and Positioning

`qtr` is a single-host Linux KVM/QEMU platform for reproducible, programmable systems programming experiments. Single-host virtualization is the foundation; host-side (out-of-band) fault injection, managed resource lifecycles, and evidence collection are the differentiating core.

One shared core—programmable primitives, declarative manifests, and recoverable managed runs—serves four audiences without splitting into separate products:

- **Personal workstations:** CLI-driven local labs, guest kernel bisection, and SPDK benchmarking.
- **AI coding agents:** REST API and the bundled [`qtr-lab` skill](skills/qtr-lab/SKILL.md) for autonomous provisioning, fault injection, evidence collection, and cleanup.
- **CI and automated regression:** [server-managed runs](docs/managed-runs.md) with persistent ownership, idempotent recovery, and failure cleanup, including [GitHub Actions](docs/github-actions.md).
- **Open-source users:** default file/qcow2/reflink storage with zero external storage dependencies and a lightweight Web UI for observation and console debugging.

## Target Architecture

```text
+-------------------------------------------------------------------------+
| Layer 4: Interfaces                                                     |
| CLI | REST API / OpenAPI | qtr-lab skill | Web UI | Thin adapters       |
|                                            (obs.)   (e.g. Jepsen)       |
+-------------------------------------------------------------------------+
| Layer 3: Declarative Experiment Engine and Evidence Loop                |
| Lab / Run manifests | Managed runs (SQLite + inode pins) | Evidence     |
+-------------------------------------------------------------------------+
| Layer 2: Programmable Primitives and Host-Side Fault Injection          |
| Lifecycle faults | Network partition / tc netem | Block blkdebug / QMP  |
+-------------------------------------------------------------------------+
| Layer 1: Execution and Pluggable Storage Foundation                     |
| Compute: libvirt + QEMU (XML/QMP escape hatches) | virtme-ng fast path  |
| Storage: Tier 0 file/qcow2/reflink | Tier 1 SPDK | Isolated backends    |
|                                                    (bcachefs / iSCSI)   |
+-------------------------------------------------------------------------+
```

Three architectural rules keep existing and future work aligned:

1. **Shared Rust core, declarative manifests, and optional local daemon.** Core orchestration lives in the Rust library so the CLI can run locally without requiring a daemon. `qtr web` acts as an optional local daemon providing operation serialization, HTTP/OpenAPI, Web UI observation, and recoverable managed runs.
2. **Out-of-band host-side faults.** Fault injection and rollback execute on the host side rather than inside guests so control, observation, and recovery remain independent when a guest hangs, panics, or loses its network.
3. **Tiered pluggable storage.** Core VM and run orchestration depends on a clean block-attachment contract rather than coupling to any experimental storage implementation.

## Existing Module Boundaries

| Component | Location | Role and Boundary |
| --- | --- | --- |
| VM manifest and libvirt core | [`src/vm_model.rs`](src/vm_model.rs), [`src/vm.rs`](src/vm.rs), [`src/domain_xml.rs`](src/domain_xml.rs) | Core foundation. Converge CLI manifest and REST API schemas. |
| Server-managed runs | [`src/runs.rs`](src/runs.rs), [`docs/managed-runs.md`](docs/managed-runs.md) | Core pillar. Extend the ownership journal to track active host-side faults and run evidence. |
| Agent skill | [`skills/qtr-lab/SKILL.md`](skills/qtr-lab/SKILL.md) | Primary agent interface and gap-driven feedback loop for missing primitives. |
| Jepsen adapter | [`integrations/jepsen/README.md`](integrations/jepsen/README.md) | Thin consumer of native `qtr` fault APIs; move partition and fault primitives down into `qtr`. |
| Guest kernel test and bisect | [`src/kernel.rs`](src/kernel.rs), [`docs/guest-kernel-bisect.md`](docs/guest-kernel-bisect.md) | P1 convergence. Keep the `virtme-ng` fast path and connect build outputs to full lab VMs. |
| File/qcow2/reflink storage | [`src/disk.rs`](src/disk.rs), [`src/jobs.rs`](src/jobs.rs) | Default Tier 0 backend with zero external storage setup. |
| SPDK `vhost-user-blk` | [`storage/spdk`](storage/spdk), [`docs/local-storage-performance.md`](docs/local-storage-performance.md) | Tier 1 high-performance experimental path; bring under managed lifecycle in P1. |
| Userspace bcachefs NBD | [`storage/`](storage/), [`docs/local-storage-bcachefs.md`](docs/local-storage-bcachefs.md) | Isolated experimental backend; keep decoupled from core run orchestration. |
| External iSCSI / Zettide and OS install | [`src/storage.rs`](src/storage.rs), [`src/installer.rs`](src/installer.rs), [`docs/external-storage.md`](docs/external-storage.md), [`docs/fedora-installation.md`](docs/fedora-installation.md) | Maintain behind existing boundaries without expanding scope ahead of P0. |
| Web UI | [`web/`](web/) | Refocus as a lab observability and lightweight VM/console debugging console. |

## Phased Roadmap

### Phase 1 (P0): Distributed Systems and Host-Side Fault Injection Loop

1. **Control-plane and run convergence.** Align CLI ([`src/vm_model.rs`](src/vm_model.rs)) and REST API VM capabilities (multi-NIC, serial logs, custom kernel arguments). Extend the [`src/runs.rs`](src/runs.rs) journal to record active host-side faults so `cleanup` deterministically undoes every fault and releases resources after crashes or restarts.
2. **Host-side network fault primitives (CLI + REST API).** Support directed and symmetric partitions on VM tap/bridge interfaces, including port/protocol filtering so management/SSH stays intact while peer traffic is isolated. Add `tc netem` latency, jitter, loss, reordering, and rate limiting with observable verification and explicit heal.
3. **Host-side block I/O fault primitives (CLI + REST API).** Provide per-disk `EIO`, read/write latency, `flush` failure/stall, and crash-consistency (dropped unflushed writes) simulation via QEMU `blkdebug` / QMP.
4. **Evidence and observability loop.** Standardize a per-run evidence directory containing guest serial console logs, a timestamped fault timeline, and topology/VM metadata. Update [`skills/qtr-lab/SKILL.md`](skills/qtr-lab/SKILL.md) and slim down [`integrations/jepsen`](integrations/jepsen/README.md) to call native `qtr` fault APIs. Validate with real 3-node Raft and MySQL fault runs.

### Phase 2 (P1): Declarative Lab Manifests, Storage, and Kernel Convergence

1. **Declarative multi-node lab manifests.** Add `qtr lab up / status / fault / collect / down` driven by a single YAML specification covering topology, node templates, networks, block backends, kernels, cloud-init, and optional fault schedules, shared across local CLI, agents, and CI.
2. **Pluggable storage backend contract and storage experiments.** Formalize the block-attachment contract, add managed lifecycle and cleanup for SPDK `vhost-user-blk` (hugepages and controllers), and pair it with Phase 1 block faults for filesystem and storage-engine crash-consistency testing. Keep bcachefs NBD and iSCSI/Zettide cleanly isolated.
3. **Kernel workflow convergence.** Allow `qtr kernel` build outputs (kernel image and module tree) to boot full lab VMs alongside the `virtme-ng` fast path, and add debugging primitives (`gdbstub`, crash/kdump, and `ftrace` capture).

### Phase 3 (P2): Observability Console, VMM Penetration, and Community Templates

1. **Web UI lab observability console.** Add a managed-runs view, fault timeline, streaming serial logs, noVNC console access, and explicit run cleanup.
2. **VMM and hardware experimentation templates.** Package reusable templates for QMP control hooks, custom `virtio`/`vhost-user` devices, VFIO passthrough, and ACPI/hardware emulation building on [`e2e/kernel-acpi-idle`](e2e/kernel-acpi-idle/README.md).
3. **Documentation and reference labs.** Refresh [`README.md`](README.md) around the experiment-platform narrative and ship reproducible reference labs covering Raft partitioning, disk `EIO`/crash consistency, kernel regression bisection, and SPDK `fio` benchmarking.

## Non-Goals

- **No multi-host cluster scheduling, HA, or live migration.** `qtr` remains strictly single-host.
- **No multi-tenant cloud control plane, billing, or general ops dashboard.** The Web UI stays focused on observation and lightweight debugging.
- **No second VMM engine or custom VMM rewrite.** Build on `libvirt` + `QEMU` (with XML/QMP escape hatches) and `virtme-ng`.
- **No hard coupling to a single experimental storage stack.** `bcachefs` NBD, `Zettide`, and `SPDK` remain behind pluggable backend boundaries.
