# Run evidence and database acceptance

Use a fresh ID for each trial. Check a healthy baseline and record timed
client outcomes. During the fault, issue `qtr fault observe --run RUN ID`
while traffic is flowing. Confirm the expected effect in the guest or in
packet counters. Heal by ID and observe again. After recovery:

```sh
qtr run collect RUN --output evidence
qtr run cleanup RUN
qtr run collect RUN --output evidence
```

Always attempt cleanup, including after failed collection. If the server
restarts, use the same [state and resource roots](managed-runs.md), inspect
`qtr run show RUN` and retry cleanup. Collect again for the final timeline.
Closed runs retain their journal and saved serial tails without expiry.

`GET /api/v1/runs/{id}/evidence` returns the version 1 JSON snapshot.
The CLI refreshes infrastructure files in the private `evidence/RUN/`
directory, leaving workload files intact:

* `manifest.json`: run ID, version, collection time, partial flag, issues
  and serial capture metadata. Check this before using files from an older
  collection. Each file is replaced separately. Retry interrupted exports.
* `run.json`, `faults.json`, `topology.json`: resource states, fault specs
  and requested VM CPU, memory, disk and NIC configuration. The topology
  describes provisioning; record assigned addresses in the workload history.
* `events.jsonl`: journal order by `seq` with epoch `timestampMs`.
  `observations.jsonl` selects successful `fault_observed` events. The
  observe endpoint appends a sample per call. There is no periodic sampling.
* `serial/VM.log`: up to 4 MiB of trailing console output per enabled VM,
  decoded with UTF-8 replacement. Configure `console.serialLog` and ensure
  qtr can read the files. Cleanup attempts a final snapshot after stopping
  the owned VM and before undefining it. Missing logs are reported as partial.
  New managed VMs write `VM.UUID.serial.log` on the host. Runs defined
  before this change may only have a name-based log. Read that log through
  the VM serial endpoint before cleanup if needed; the evidence collector
  skips it because its ownership cannot be established.

Treat the directory and state backups as sensitive. Creation payloads,
ownership tokens, fault handles and raw error strings are excluded from
the export. Guest console output can contain secrets. Review before sharing.

## Real KVM validation

Use a dedicated, trusted Linux test host with the [network test
prerequisites](../e2e/network-faults/README.md), 6 GiB free guest RAM,
curl, tar and a local reflink-capable `QTR_NET_TMP` traversable by QEMU.
The harness runs its own loopback qtr server with `sudo -n setpriv`.
The dedicated test process uses `CAP_DAC_READ_SEARCH` to read root-only
virtlogd output, plus `CAP_NET_ADMIN` for network trials or `CAP_SYS_PTRACE`
for block trials to verify the owned system QEMU disk descriptors.
Only run reviewed code. See [QEMU requirements](fault-injection.md).
The host caches Ubuntu Noble release packages under `.tmp/noble/` from
`QTR_UBUNTU_MIRROR` (default `https://mirrors.aliyun.com/ubuntu`). Guests
verify the signed repository via APT. MySQL 8.0 uses Noble's matching
libevent packages, including a guest-only downgrade of libevent-core on
newer cloud images. DHCPv4 is for management. Guest peer traffic uses a
per-run IPv6 ULA prefix. Use an isolated test bridge; these
disposable guest services are for lab use only.

```sh
task e2e:raft-network
task e2e:mysql-replication
task e2e:raft-block
task e2e:p0  # two complete passes
```

Each case creates its own run. For etcd, isolate the elected leader on
TCP/2380 for 15 seconds, check an unknown minority write and majority
progress, then compare every member's local reads within 60 seconds.
For MySQL, interrupt TCP/3306 for 30 seconds during numbered commits.
Verify GTID lag, wait for the final set, check both replication threads
and errors, and compare all rows within 120 seconds. Network trials
restart qtr during injection. All trials restart qtr again after cleanup
and export from the reopened journal. WAL trials use a follower's dedicated
512 MiB raw clone, measure write plus fsync on its filesystem, and
verify majority writes and convergence within 120 seconds of healing.
Run 200 ms write latency, write EIO and 500 ms flush stall separately.
The 15-second WAL workload starts after the device probe. At least one
write must be acknowledged during the fault. Collection errors fail the
trial after cleanup of the run and its separate base images.
On EIO the harness stops the affected follower after healing, unmounts
its WAL, runs `e2fsck -p -f`, remounts and starts the follower again.

See `.tmp/distributed/<attempt>/<run>/workload/history.jsonl` for timed
outcomes and `verdict.json` for the result and cleanup flag. `BLOCKED`
indicates unavailable prerequisites; `INCONCLUSIVE` indicates insufficient
evidence or baseline; `FAIL` indicates a verified fault followed by a
failed check. Require `PASS` and `clean: true`. If cleanup fails, use
the `setup` record and [recovery instructions](../e2e/network-faults/README.md).
The manual Distributed KVM acceptance workflow targets a trusted
`qtr-lab` runner on main and uploads only verdicts.
