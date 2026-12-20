# Managed network fault E2E

From the repository root, as a regular user:

```sh
virsh -c qemu:///system net-info default
task e2e:network-faults
```

Run twice sequentially to check repeatability. The task builds `target/debug/qtr`
and starts its own loopback server with a fresh token, journal and storage roots.
It never restarts the installed service. Allow 15 minutes per invocation plus
90 seconds for cleanup. Avoid concurrent changes to libvirt or qtr fault tables.

## Host requirements

- Linux x86-64, KVM, access to `qemu:///system`, an active `default` Linux
  bridge network with DHCPv4, three free leases, and room for three 1 GiB VMs.
  The host must reach guests over IPv4 SSH and UDP 31000. Guest peers use
  IPv6 link-local TCP 22/31000 and UDP 31000/31001 on that bridge.
- Rust build prerequisites, Task, Python 3.11+, OpenSSH, `virsh`, `qemu-img`,
  `genisoimage` or compatible `mkisofs`, `setfacl`, `setpriv`, `tc`, `nft`,
  `/dev/net/tun`, kernel bridge nftables and `sch_netem` support.
- Use a trusted checkout on a test host with `sudo -n` access to `setpriv`.
  The harness drops back to the invoking UID with ambient `CAP_NET_ADMIN`
  for its server, table inspection and temporary TAP helper. The retry test
  also starts the server without that capability. Do not grant this access
  to untrusted CI jobs.
- Set `QTR_NET_TMP` to a local ACL-capable directory traversable by QEMU
  if the Python temporary directory is unsuitable. Allow at least 3 GiB
  free. The test applies a default read ACL for its user on the private
  image root because libvirt may change the owner of the backing image.
- The [cloud VM fixture](../../docs/cloud-vm-e2e.md) checks the pinned Ubuntu
  image in `.tmp/cloud-images/` or downloads it over HTTPS. `QTR_CLOUD_IMAGE_URL`
  may point to an identical mirror. Guests need no package downloads.

## Reading results

Each invocation prints its `.tmp/network-faults/<id>/` directory. `server.log`
captures the dedicated service across restarts. `results.jsonl` records epoch
seconds, run IDs, VM boots, TAP indices, observations and probe results.

- Link: check the SSH banner before, during and after a live disconnect.
- Partition: each direction reports four delivery bits, in order: UDP 31000,
  UDP 31001, TCP 31000, TCP 22. `1111` is healthy. Guest receivers record
  unique datagrams so loss of the return path cannot mimic one-way isolation.
  Host SSH controls both guests during the fault.
- Netem: send 200 numbered 1,000-byte UDP echoes 3 ms apart from the host.
  Check median RTT, RTT standard deviation, missing replies, adjacent sequence
  inversions and payload kbit/s. Each trial must return to the baseline
  tolerances in `run.py`. Rate is measured on a complete, lossless train.
- Recovery: destroy and start a VM, hold its former TAP name with a new
  index and matching qdisc handle, and verify repeated healing leaves that
  qdisc intact. The unbridged replacement exists only while its file descriptor
  is open. Restart the server with an active partition, force cleanup to fail
  without privileges, then retry with privileges while a second run stays active.

## Troubleshooting

- A failing baseline invalidates the trial. Check DHCP leases, IPv6 link-local
  addresses, bridge filtering, SSH and host load. Use a suitable test host;
  do not flush firewall rules or replace existing qdiscs.
- For `403` or `Operation not permitted`, check capabilities and kernel support.
  A `409` during the explicit unprivileged cleanup trial is expected. For disk
  permission errors inspect parent traversal, ACLs and SELinux labels.
- If cleanup fails the work directory is retained. Use the `setup` record to
  locate it. Restart the same binary with its original `--state-dir`, image,
  media and log roots and `--api-token-file` as in `Lab.restart`. Restore
  the required capabilities and retry `qtr run cleanup` for **only** the
  recorded IDs. Verify both are closed, then remove the recorded base through
  the image API and discard the private directory. Never publish its credentials.
