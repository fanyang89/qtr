<div align="center">

# qtr

**A self-hosted QEMU/libvirt virtual machine manager.**

[![CI](https://github.com/fanyang89/qtr/actions/workflows/ci.yml/badge.svg)](https://github.com/fanyang89/qtr/actions/workflows/ci.yml)
![Rust 2024](https://img.shields.io/badge/Rust-2024-000000?logo=rust)
![Platform](https://img.shields.io/badge/platform-Linux-blue)

</div>

qtr combines a command-line interface, authenticated Web UI, and REST API for managing Linux virtual machines on `qemu:///system`.

## Features

- Declarative YAML definitions for VM, disk, network, CPU, and memory configuration
- VM lifecycle operations, managed save state, disk resize, and QEMU Guest Agent commands
- Browser dashboard with authenticated management APIs and ticketed noVNC consoles
- Managed disk creation, streaming image import, linked clones, NoCloud seed media, and live CD-ROM tray operations
- Automated, unattended Fedora Server installation
- External iSCSI storage discovery and host connections
- RPM, systemd, and Ansible deployment support for Fedora hosts

## Quick Start

qtr requires a Linux host with QEMU/KVM and libvirt. Complete the [Fedora host setup](docs/getting-started.md), then install the Web UI dependencies and start both development servers:

```bash
pnpm -C web install --frozen-lockfile
task dev
```

Open <http://127.0.0.1:5173>. The development environment uses a loopback-only token and initializes the browser session automatically.

To explore the CLI:

```bash
cargo run -- --help
cargo run -- vm --help
```

## Agent skill

Install the bundled `qtr-lab` skill to guide distributed systems experiments
and flag missing qtr fault controls. Installation is offline and per user.

```bash
qtr skill install opencode
qtr skill install claude codex
qtr skill install all
```

Specify at least one target. `all` writes to all three locations, even if
the agents are not installed. Each directory below receives `qtr-lab/SKILL.md`:

| Target | Skills directory |
| --- | --- |
| `opencode` | `$XDG_CONFIG_HOME/opencode/skills` (default `~/.config/opencode/skills`) |
| `claude` | `$CLAUDE_CONFIG_DIR/skills` (default `~/.claude/skills`) |
| `codex` | `~/.agents/skills` (shared with other compatible agents) |

Reinstalling identical content succeeds. Move a differing copy aside before
installing a new version.

## Documentation

| Guide | Description |
| --- | --- |
| [Documentation index](docs/README.md) | All user and operator guides |
| [Roadmap](ROADMAP.md) | Direction, layered architecture, module boundaries, and phased milestones |
| [Getting started](docs/getting-started.md) | Fedora dependencies, libvirt access, and local development |
| [Web UI and API](docs/web-api.md) | Authentication, managed resources, server state, and OpenAPI |
| [VM configuration](docs/vm-configuration.md) | Declarative schema, lifecycle, disks, networking, and guest operations |
| [Guest kernel tests](docs/guest-kernel-bisect.md) | Test a Linux revision or bisect a guest regression under KVM |
| [Automated Fedora installation](docs/fedora-installation.md) | Build a Fedora VM from a local DVD ISO |
| [External storage](docs/external-storage.md) | Register, scan, and connect iSCSI-backed volumes |
| [Local storage](docs/local-storage-bcachefs.md) | Manage bcachefs pools, VM disks and snapshots with `qtr storage` |
| [Deployment](docs/deployment.md) | Build and deploy the RPM with systemd and Ansible |
| [GitHub Actions](docs/github-actions.md) | Start an ephemeral qtr service for VM-backed CI workloads |
| [Jepsen smoke test](docs/jepsen-smoke.md) | Validate three real guests, hypervisor faults, and failure cleanup |
| [Server-managed runs](docs/managed-runs.md) | Persist ephemeral resource ownership and recover cleanup after restart |
| [Jepsen adapter](integrations/jepsen/README.md) | Provision ephemeral test nodes and inject hypervisor lifecycle faults |

The frontend-specific development notes are in [`web/README.md`](web/README.md). The committed OpenAPI 3.1 document is [`openapi/qtr-v1.json`](openapi/qtr-v1.json).

## Zettide Storage Direction

The external storage commands discover iSCSI targets, log the host in or out,
and report the resulting Linux block devices. VM definitions still refer to a
local file or block-device path, so this is a manual external-storage workflow,
not a managed attachment lifecycle.

The target Zettide integration adds a managed backend keyed by stable Zettide
Volume IDs. qtr will publish a Volume for the selected host, establish and
persist the iSCSI session, validate its expected SCSI serial or WWID, resolve
the current device path, attach it to libvirt, and reconcile those steps after
restart. Detach will remove the VM attachment before releasing the session and
publication. This backend and its VM schema do not exist yet.

The first integration targets a single Zettide storage node. A later
distributed tier keeps the same qtr identity and attachment contract while
Zettide handles storage failover and allows the Volume to be republished to a
specified qtr host. VM scheduling and automatic VM restart remain separate
compute-layer concerns.

## Development

Run the complete local verification suite:

```bash
task check
```

Rust tests run in parallel with `cargo test`. Tests that mutate libvirt's
process-global `test:///default` driver, or depend on exact socket FD lifetimes,
use `crate::test_support::in_subprocess()` at test entry and return when it returns
`true`. Each child runs only that exact test; the parent verifies it actually ran
and propagates failures. This prevents unrelated domain mutations and forked FD
copies from interfering without serializing the full suite or adding sleeps.

Run the real libvirt lifecycle test in a Fedora 44 container:

```bash
task e2e:libvirt
```

The lifecycle test requires Docker and a readable, writable `/dev/kvm`. It starts
libvirt, QEMU, and the authenticated API inside a privileged container. It exercises
VM lifecycle operations, managed save, disk resize, managed image import and linked
cloning, backing-image protection, and real NoCloud seed generation, then writes
diagnostics to `.tmp/e2e/libvirt/`. It uses an empty test disk and does not download
a guest image.

For an opt-in real cloud guest test (cloud-init, SSH, and reboot), see the
[cloud guest E2E guide](docs/cloud-vm-e2e.md). Run `task e2e:cloud-vm:test` to
check its harness without KVM or image downloads.

After changing API handlers, regenerate the OpenAPI document:

```bash
task openapi:generate
```

## Security

qtr serves plain HTTP and binds to loopback by default. Keep it loopback-only or place a TLS reverse proxy with WebSocket support in front of it on a trusted network. Do not expose the qtr service port directly to an untrusted network.
