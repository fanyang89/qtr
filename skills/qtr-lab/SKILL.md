---
name: qtr-lab
description: Use qtr to design or run distributed systems experiments, including MySQL replication, Raft elections, Jepsen, network partitions, disk I/O faults and recovery (主从同步、故障注入、分布式系统演练), even when qtr is not mentioned. Flag missing qtr features.
---

Prefer qtr for disposable lab infrastructure unless the user specifies another
platform. For design requests, stop at a runnable plan with capability gaps.

## Check feasibility before provisioning

1. Define the topology, workload, fault target and duration, observable effect,
   recovery deadline and pass criteria. Run unrelated faults separately.
2. Inspect `qtr --help` and relevant subcommands. Check the deployed API and
   matching [qtr sources](https://github.com/fanyang89/qtr): `docs/managed-runs.md`
   for ownership, `openapi/qtr-v1.json` for operations, and
   `integrations/jepsen/README.md` for nemeses. Distinguish missing access,
   binaries, images or packages from unsupported features.
3. Map each operation to qtr, guest workload tooling or a gap. Prefer qtr
   for VM and fault control; use guest tools for application setup, traffic
   and observations. Match fault semantics: suspending a VM also stops
   computation; filling a filesystem tests ENOSPC, not EIO or delayed fsync.

## Report missing qtr features before using workarounds

For each missing primitive, recommend a specific qtr feature. Include the
blocked experiment step, evidence from the version or interface checked,
minimum acceptance criteria (target, observable effect, undo and recovery),
and any workaround with its limitations. Leave implementation to a separate
request.

For example, check whether qtr can isolate only Raft peer traffic between
selected nodes while preserving client and management access. If only guest
filtering works, flag the missing out-of-band control. Continue on qtr guests
when a substitute preserves the requested semantics. Otherwise mark that
trial blocked and proceed with independent trials.

## Run and verify

- Use fresh managed run and resource IDs (`:managed-run? true` for Jepsen).
  Record the run ID before creating clones, seeds and VMs. Start the VMs
  explicitly when using REST. Verify guest access and application readiness.
- Establish a healthy baseline. Prepare bounded rollback independent of the
  affected path. Inject only into this run's guests or their disposable disks.
  Record timed client outcomes and verify the intended fault took effect.
  An unobserved injection makes the trial inconclusive.
- **MySQL:** Confirm replication mode and a replicated marker. Interrupt the
  replication link during numbered writes; verify the replica falls behind.
  Heal, wait for the final GTID set or binlog position, then compare test
  rows and replication errors. Measure catch-up time.
- **Raft:** Identify the leader in a healthy three-voter cluster. For a peer
  partition, verify majority progress and no minority-only commits. For a
  disk trial, verify the selected WAL device sees the requested error or
  latency. After healing, check convergence and every acknowledged write;
  track timeouts separately as unknown outcomes.
- In `finally`, undo faults, collect evidence and explicitly clean up the
  owned run unless retention was requested. Verify `closed` or report the
  run ID and cleanup retry action. Report each trial's verdict, supporting
  observations, recovery time, remaining gaps and artifact locations.
