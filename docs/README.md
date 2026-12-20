# qtr Documentation

## Start Here

- [Roadmap](../ROADMAP.md): project direction, architecture boundaries, and phased milestones.
- [Getting started](getting-started.md): prepare a Fedora host and run qtr locally.
- [Web UI and API](web-api.md): operate the authenticated server and managed resources.
- [VM configuration](vm-configuration.md): define and manage virtual machines with YAML and the CLI.

## Operations

- [Guest kernel bisection](guest-kernel-bisect.md): run a shell reproducer against Linux revisions with virtme-ng.
- [Automated Fedora installation](fedora-installation.md): install Fedora Server from a local DVD ISO.
- [External storage](external-storage.md): discover and connect iSCSI-backed volumes.
- [Local storage](local-storage-bcachefs.md): manage experimental userspace bcachefs volumes and attach them over NBD.
- [SPDK vhost-user-blk](vm-configuration.md#spdk-vhost-user-blk): attach an SPDK controller to a VM and review the [fio comparison](local-storage-performance.md).
- [Deployment](deployment.md): package qtr as an RPM and deploy it with systemd or Ansible.
- [GitHub Actions](github-actions.md): start an ephemeral qtr service on an Ubuntu CI runner.
- [Server-managed runs](managed-runs.md): recover ephemeral resources by persistent run identity.
- [Evidence and real database experiments](evidence.md): export a run and verify etcd or MySQL recovery.
- [Host-side fault injection](fault-injection.md): inject, observe, and heal network link, partition, and `tc netem` faults.
- [Jepsen smoke test](jepsen-smoke.md): validate three real nodes, lifecycle faults, and rollback.
- [Cloud guest E2E](cloud-vm-e2e.md): validate real guest readiness, reboot, and cleanup.
- [Network fault E2E](../e2e/network-faults/README.md): test host-side faults, service recovery, TAP reuse, and cleanup on three KVM guests.
- [Jepsen adapter](../integrations/jepsen/README.md): provision ephemeral nodes and inject hypervisor lifecycle faults.

## Reference

- [OpenAPI 3.1 document](../openapi/qtr-v1.json)
- [Web UI development](../web/README.md)
- [CLI help](getting-started.md#cli-help)
