# qtr Jepsen Adapter

This library provisions ephemeral Jepsen database nodes through one qtr REST
endpoint and provides a nemesis for VM lifecycle, network and block faults. It does not
replace Jepsen's database, client, workload, checker, operating-system, or
network nemesis implementations.

Jepsen opens control sessions before it runs OS and database setup. Call
`provision!` before `jepsen.core/run!`; do not provision qtr VMs from a Jepsen
`OS/setup!` implementation.

## Prerequisites

- A qtr server reachable from the Jepsen control node over a trusted connection.
  qtr serves plain HTTP by default, so use loopback or a TLS reverse proxy.
- A managed, unattached qcow2 cloud image with cloud-init support.
- A libvirt network reachable from the control node and between all database
  nodes.
- An SSH key pair for the non-root Jepsen user.

Import a Debian cloud image once. qtr validates the uploaded format and never
modifies this base image when the adapter creates linked clones:

```bash
curl --fail-with-body \
  -X PUT \
  -H "Authorization: Bearer $QTR_TOKEN" \
  -H 'Content-Type: application/octet-stream' \
  --data-binary @debian-13-genericcloud-amd64.qcow2 \
  http://127.0.0.1:8080/api/v1/images/debian-base.qcow2
```

## Use from a Jepsen test

Add this project as a checkout dependency or publish it to the repository used
by your Jepsen test. The example below assumes the qtr repository is available
as `checkouts/qtr-jepsen` in the test project's Leiningen checkout path.

```clojure
(ns my-test.core
  (:require [jepsen.core :as jepsen]
            [jepsen.generator :as gen]
            [jepsen.tests :as tests]
            [qtr.jepsen :as qtr]))

(def public-key
  (clojure.string/trim (slurp "/home/jepsen/.ssh/id_ed25519.pub")))

(def api
  (qtr/client {:endpoint "http://127.0.0.1:8080"
               :token (System/getenv "QTR_TOKEN")
               :connect-timeout-ms 5000
               :request-timeout-ms 30000}))

(def cluster-config
  {:run-id "etcd-20260603-01"
   :managed-run? true
   :nodes ["n1" "n2" "n3" "n4" "n5"]
   :base-image-id "debian-base.qcow2"
   :network-id "default"
   :vcpus 2
   :memory-mib 2048
   :user-data (qtr/debian-cloud-config
               {:username "jepsen"
                :ssh-authorized-key public-key})
   :ssh {:username "jepsen"
         :private-key-path "/home/jepsen/.ssh/id_ed25519"
         :strict-host-key-checking false}
   :readiness-timeout-ms 300000
   :require-ssh? true})

(qtr/with-cluster [cluster (qtr/provision! api cluster-config)]
  (let [hypervisor (qtr/qtr-nemesis cluster)
        client-workload (gen/repeat {:type :invoke :f :read})
        fault-schedule (cycle [(gen/sleep 10)
                               {:type :info :f :suspend :value "n1"}
                               (gen/sleep 5)
                               {:type :info :f :resume :value "n1"}
                               (gen/sleep 10)
                               {:type :info :f :reset
                                :value ["n2" "n3"]}])
        test (merge tests/noop-test
                    (qtr/test-options cluster)
                    {:name "my-qtr-test"
                     :nemesis hypervisor
                     :generator (gen/nemesis client-workload fault-schedule)})]
    (jepsen/run! test)))
```

Replace `tests/noop-test`, `client-workload`, and the remaining test-map fields
with the database-specific Jepsen test. `qtr/test-options` uses the discovered
IPv4 addresses as `:nodes` and supplies the configured SSH options. Use
`qtr/node-map` when database setup needs the logical name, IP address, or exact
qtr VM ID:

```clojure
(qtr/node-map cluster)
;; => {"n1" {:logical-node "n1", :address "192.168.122.101",
;;            :vm-id "etcd-20260603-01-n1", ...}}
```

`:user-data`, `:network-config`, and `:vendor-data` may each be a string.
Alternatively, provide `:user-data-fn`, `:network-config`, or `:vendor-data` as
a function from logical node name to a string (or `nil` for the optional
fields). This supports per-node static network configuration without embedding
that policy in qtr.

## Hypervisor nemesis

The adapter accepts explicit `:reset`, `:reboot`, `:suspend`, and `:resume`
operations. `:value` must be one logical node name, one discovered address, or
a collection of either. It never chooses a random target. Suspended VMs are
best-effort resumed during nemesis teardown.

These are out-of-band hypervisor faults. Continue to use Jepsen's normal SSH
control path and in-guest nemeses for:

- process kill/pause faults;
- clock skew and file faults.

## Managed faults

With `:managed-run? true`, `:partition`, `:netem`, `:disconnect` and
`:block-fault` use the [native API](../../docs/fault-injection.md). The
adapter maps logical names or addresses to VM IDs. One fault can be pending
per nemesis. `:observe` returns `:qtr/observation` and persists a sample.
`:heal` and teardown use the original fault ID. A lost response triggers
reconciliation and best-effort healing; check `:qtr/error` and
`qtr/teardown-diagnostics`, then clean up the managed run. Missing host
capabilities fail the operation without a guest fallback.
Connection setup failures leave the nemesis free for another injection.
After an ambiguous timeout, use `:heal` before injecting again. A missing
fault is cleared only after the run's fault listing confirms its absence.

```clojure
{:f :partition :value {:from "n1" :to ["n2" "n3"] :direction :both
                        :protocol "tcp" :ports [2380]}}
{:f :observe}
{:f :heal}
{:f :netem :value {:node "n2" :delayMs 40 :lossPercent 2}}
{:f :heal}
{:f :block-fault :value {:node "n2" :mode "flushStall" :delayMs 500}}
{:f :heal}
```

Set `:wal-base-image-id` to a blank raw base to provision a dedicated
`<vm-id>-wal.raw` clone per VM. Mount and configure the WAL in database
setup. Use a fresh clone for destructive faults. Collect
[evidence](../../docs/evidence.md) before and after `with-cluster` cleanup.
For disk power loss, start a `:block-fault` with `:mode "volatileCache"`,
then issue `{:f :power-loss}` without a target. This reuses the pending cache
ID. Observe dirty and lost sectors before healing.

## Directed partitions

Use the same `qtr/qtr-nemesis` in a Jepsen test with `qtr/test-options`.
For example, after identifying `n1` as the Raft leader, isolate it from both
followers for five seconds, leaving the follower-to-follower link intact:

```clojure
(gen/phases
  {:type :info :f :partition
   :value {:from "n1" :to ["n2" "n3"] :direction :both}}
  (gen/sleep 5)
  {:type :info :f :heal})
```

Each side accepts one logical name or discovered IPv4 address, or a nonempty
collection. The groups must be disjoint. `:one-way` drops outgoing packets
from every `:from` node to every `:to` node; `:both` also drops the reverse
edges. `:qtr/edges` reports installed directions as logical name pairs.
Test one-way delivery with datagrams: TCP and ping need return traffic.

In managed runs the default covers all forwarded peer traffic, including
peer SSH. Specify ports to narrow the scope. Host SSH remains reachable.

**Legacy mode only:** This is an in-guest fault, using Jepsen SSH sessions and `sudo -n nft`
(included in `debian-cloud-config`). It covers the discovered IPv4 addresses
only. TCP source or destination port 22 is exempt for SSH. Other traffic
between selected peers, including client traffic, is affected.

One partition can be active per nemesis. Installation is atomic per guest,
not across guests. On error, check `:qtr/error`; the adapter attempts rollback
including guests with lost replies. `:heal` is idempotent and removes only
this partition's private nftables tables. Teardown retries outstanding cleanup;
check `qtr/teardown-diagnostics`. A guest reboot loses its rules. If the
controller dies, clean up the disposable run as described below.

## Cleanup and current scope

`with-cluster` runs cleanup in `finally`. Partial provisioning failures also
attempt rollback. Cleanup destroys and undefines only the exact VM IDs tracked
in memory, then deletes their seed media and linked-clone images. It never
searches by prefix and never deletes the base image. Successful cleanup is
idempotent; failed resources remain tracked for an explicit retry.

## Server-managed runs

Set `:managed-run? true` to use qtr's persistent run journal. This is opt-in for
compatibility with older servers. VM, clone and seed creations are sent through
`/api/v1/runs/{run-id}/resources`; the base image is never enrolled. The server
records intent before creation and checks VM UUIDs or pinned file identity during
recovery. A lost response no longer depends on the adapter having recorded a
successful creation locally.

Use a unique run ID per workload. Reusing an ID addresses the same run, including
its existing resources; it is not a new ownership boundary. Once cleaning starts,
new creation is rejected, and closed run IDs cannot be reused.

After losing the control process, explicitly clean its run from a new process:

```clojure
(qtr/cleanup-run! api "etcd-20260603-01")
```

This forcibly stops owned VMs. Identity mismatches or resources used elsewhere
block cleanup instead of deleting a replacement or unrelated image. Failed cleanup
can be retried, including after restarting qtr with the same state and resource
roots. There is no automatic expiry or cleanup timer. See
[Server-managed runs](../../docs/managed-runs.md) for state storage, security,
crash windows and recovery limits.

The preceding in-memory cleanup description applies to legacy mode. In managed
mode `with-cluster` and partial-provisioning rollback call server-side run cleanup.

Current limitations:

- one qtr endpoint and one libvirt hypervisor per `Cluster`;
- sequential provisioning;
- no automatic run expiry or distributed lease;
- in legacy mode (the default), a hard kill can bypass `finally`, and a lost
  creation response can require manual cleanup; opt into managed runs for
  persistent, identity-checked explicit recovery;
- readiness depends on QEMU Guest Agent network data, and optionally TCP/22;
- no automatic download or checksum verification of base images.

Use a unique, validated `:run-id` for every concurrent test. Resource name
collisions fail instead of overwriting existing resources.

## Development

From the repository root, run:

```bash
task jepsen:test
```

This uses the pinned official Clojure/Leiningen container and does not add
Clojure or Docker to `task check`.

## Real three-node smoke test

From a dedicated qtr test host, `task e2e:jepsen` runs this adapter against three
real cloud guests. It authenticates with the Jepsen SSHJ control path, checks
all directed peer TCP/22 connections, exercises suspend/resume/reset, verifies
boot IDs, and checks both normal managed-run cleanup and a deliberately failed
partial provision. It is not a database workload or consistency check.

The **CI** workflow exposes an opt-in `jepsen-smoke` input for manual runs. See
[Three-node Jepsen adapter smoke](../../docs/jepsen-smoke.md) for prerequisites,
diagnostics, timeouts, and recovery.
