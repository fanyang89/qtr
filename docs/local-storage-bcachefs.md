# Userspace bcachefs for qtr

**Experimental, single-host storage.** `qtr-storage` manages single- and multi-device bcachefs pools in userspace. The qtr VM manifest accepts local NBD sockets. Neither a host bcachefs mount nor `bcachefs.ko` is required.

```text
Whole disks → qtr storage worker (userspace bcachefs)
            → named NBD export over a Unix socket
            → QEMU virtio-blk → guest /dev/vda
```

qtr starts one worker per pool on demand. QEMU is the NBD client; there is no `/dev/nbdN`, kernel NBD driver, TCP listener, or host file path for each volume.

## Manage disks with qtr

Build `qtr` and run `bash storage/build.sh` once. Install `qtr-storage` and
its matching `bcachefs` together, or set `QTR_STORAGE_BIN` to the absolute
path of `target/qtr-storage/qtr-storage`. Use the same local account and
configuration for storage and VM operations. For system libvirt, set
`QTR_STORAGE_GROUP` to the group used by QEMU (e.g. `libvirt-qemu`).

```sh
# Create a new disposable file pool. No host mount is needed.
qtr storage pool create lab /var/lib/qtr/lab.img --size 32G
qtr storage pool list
qtr storage volume create lab/root --size 20G --from ./system.qcow2
qtr storage volume list lab
qtr storage snapshot create lab/root clean
qtr storage snapshot list lab/root
```

Omit `--from` for a blank disk. For an existing bcachefs pool use
`qtr storage pool register lab /dev/disk/by-id/...` instead of `create`.
**`pool create NAME DEVICE` without `--size` formats a dedicated block device.**
Pool registration does not adopt arbitrary low-level volumes.

Use `volume: lab/root` and `bus: virtio` in the VM's `disks` list.
See [VM configuration](vm-configuration.md#managed-local-disks).

```sh
qtr vm apply -f node.yaml --start
# After the VM shuts down, with no saved memory state:
qtr storage snapshot rollback lab/root clean
qtr vm start node
```

Rollback discards changes since the snapshot, including capacity increases.
An active NBD client blocks rollback. Live snapshots do not flush guest caches.
`qtr storage pool stop lab` stops an idle worker without removing registration.
Start guests through qtr rather than libvirt autostart after host reboot.

Local registrations live under `/var/lib/qtr/pools` (`QTR_STORAGE_DIR`) and
sockets under `/run/qtr` (`QTR_STORAGE_RUN_DIR`). Use absolute, trusted
directories. These paths are separate from the iSCSI `--config` file.
Names use 1–32 ASCII letters, digits, `_` or `-`; a volume and its snapshot
share the worker's 63-byte key limit including the `s_LENGTH_` prefix and separator.

After `cargo build` and `bash storage/build.sh`, run
`bash examples/bcachefs-userspace/check-managed.sh` for a disposable CLI test.

## Multi-device pools

For two dedicated Optane devices, use stable member paths. **This formats both devices.**

```sh
qtr storage pool create optane /dev/disk/by-id/nvme-A /dev/disk/by-id/nvme-B --replicas 2
qtr storage volume create optane/root --size 100G
```

`--replicas` sets the bcachefs data and metadata copy counts together.
It is required for multiple members; use `1` explicitly for no redundancy.
For a disposable test, `--size` applies to **each** new sparse file:

```sh
qtr storage pool create pair ./a.img ./b.img --size 1G --replicas 2
```

To register an existing pool, supply all members to `pool register NAME DEVICE...`.
The worker locks and opens all registered paths together. At the low level,
repeat `--pool PATH` for each member before the subcommand. No degraded
startup, live member replacement or rebuild management is provided by qtr.

## Low-level worker interface

From the repository root, build the worker and its matching formatter. See [build requirements](#reproduce-the-userspace-probe). Use a new disposable pool image for the first run:

```sh
bash storage/build.sh
storage="$PWD/target/qtr-storage/qtr-storage"
pool="$PWD/target/demo-pool.img"
mkdir -p "$PWD/target/sockets"
"$storage" --pool "$pool" init --size-mib 1024
"$storage" --pool "$pool" create root --size-mib 256
"$storage" --pool "$pool" snapshot root clean
"$storage" --pool "$pool" clone clean node
"$storage" --pool "$pool" grow node --size-mib 512
"$storage" --pool "$pool" list
"$storage" --pool "$pool" serve --dir "$PWD/target/sockets" root node
```

`init --size-mib` exclusively creates a new sparse file. `init --device` instead **formats the specified block device** using the sibling `bcachefs` tool without `--force`. Use only an unused, dedicated device. Physical-device initialization has not been tested. All other commands open an existing pool; never mount it or open it with another tool while the worker is running.

With the worker running, inspect `node` from a second terminal in the repository root:

```sh
qemu-img info -f raw "nbd+unix:///rustnbd?socket=$PWD/target/sockets/node.sock"
```

To attach it, use the absolute socket path in the [VM manifest](vm-configuration.md#local-nbd-disks). For `qemu:///system`, use a protected runtime directory accessible to the worker and QEMU, with appropriate group ownership and SELinux policy. Each socket has mode `0660`. Only trusted clients should have access. A new volume is blank; install or import an OS before using it as a boot disk.

## Online volume management

`serve` creates `DIR/control.grpc` (mode `0600`) even when started with no volume names. Use `--control` instead of `--pool` while the worker holds the pool lock. The worker serializes management requests; each NBD export continues serving on its own thread. In another terminal:

```sh
ctl() { target/qtr-storage/qtr-storage --control "$PWD/target/sockets/control.grpc" "$@"; }
ctl list
ctl create scratch --size-mib 128
ctl snapshot node point
ctl clone point child
ctl export child
ctl list
```

`child.sock` is ready for QEMU when `export` succeeds. Export selections are not persistent: supply the desired names on each `serve` startup. `list` shows whether a volume is exported, not whether a guest is connected.

Snapshots and direct clones of active volumes briefly gate source writes and flush the journal. They do not flush guest caches or quiesce applications. A large in-flight NBD write may span multiple adapter transfers; the snapshot can fall between transfers. Quiesce the guest before requesting application-consistent snapshots.

Disconnect the guest using `child` before expanding it. Other volumes can stay connected:

```sh
ctl unexport child
ctl grow child --size-mib 1024
ctl export child
ctl delete scratch
```

`unexport` rejects an active session. `grow`, `rollback` and `delete` reject exported targets. Detach a volume from all VM definitions before deleting it; the worker has no libvirt ownership registry. Deleting a source or snapshot does not delete its clones.

### Roll back a disk

`rollback SNAPSHOT TARGET` replaces the existing writable target with a writable
clone of a read-only snapshot in the same pool. **This discards the target's
current contents and restores the snapshot's capacity**, even if smaller.
The snapshot remains reusable. Check both names: no ancestry check is made.
Stop the guest and discard any saved VM memory before switching its disk.

```sh
ctl unexport child
ctl rollback point child
ctl export child
```

The replacement keeps the name and socket path but gets a new subvolume ID.
Removal and creation share a single bcachefs transaction. With the worker
stopped, use `"$storage" --pool "$pool" rollback point child` instead.

The [Protobuf service](../storage/control/storage.proto) is available over local gRPC. For example, from the repository root:

```sh
grpcurl -plaintext -import-path storage/control -proto storage.proto \
  "unix://$PWD/target/sockets/control.grpc" qtr.storage.v1.Storage/List
```

To shut down, disconnect all clients and send `SIGINT` or `SIGTERM` to the foreground worker. It waits for active connections to close, removes the sockets, and shuts down the pool. After a crash, verify no worker owns the pool before removing any stale sockets.

## What upstream provides

Reviewed [bcachefs-tools 1.40.1](https://evilpiepirate.org/bcachefs-tools/), released December 12, 2026.

- Despite its name, [`bcachefs-kernel`](https://evilpiepirate.org/git/bcachefs-tools.git/plain/fs/Cargo.toml?h=v1.40.1) builds as a userspace Rust library with a Linux userspace shim. [`OpenFs::open`](https://evilpiepirate.org/git/bcachefs-tools.git/plain/fs/fs.rs?h=v1.40.1) accepts device names, options, and an optional key. The [tools' wrappers](https://evilpiepirate.org/git/bcachefs-tools.git/plain/src/wrappers/fs.rs?h=v1.40.1) illustrate filesystem open, inode reads and writes, and device addition.
- This is an internal interface. The [workspace](https://evilpiepirate.org/git/bcachefs-tools.git/plain/Cargo.toml?h=v1.40.1) includes custom Git dependencies. The [library](https://evilpiepirate.org/git/bcachefs-tools.git/plain/fs/mod.rs?h=v1.40.1) uses unstable features and upstream sets [crate-scoped `RUSTC_BOOTSTRAP`](https://evilpiepirate.org/git/bcachefs-tools.git/plain/.cargo/config.toml?h=v1.40.1). Pin an exact upstream revision and build the worker separately. Validate initialization, thread registration, shutdown, and linking against that revision before adopting the dependency.
- The upstream [FUSE daemon](https://evilpiepirate.org/git/bcachefs-tools.git/plain/src/commands/fusemount.rs?h=v1.40.1) is a working userspace consumer. `bcachefs mount -o fuse` uses the host's FUSE interface and a userspace daemon. The [release notes](https://evilpiepirate.org/git/bcachefs-tools.git/plain/Changelog.mdwn?h=v1.40.1) position it as a recovery option. The reviewed daemon does not implement a `FICLONE` handler. Do not assume host reflinks, bcachefs-specific mount ioctls, or kernel filesystem performance through FUSE.

## Integration contract

The [worker](../storage/main.rs) locks the pool device or image for each operation. A volume is a subvolume named `qtr-NAME` containing `volume.raw`. Use 1–63 ASCII letters, digits, hyphens, or underscores for names. Snapshot and clone use native bcachefs subvolumes. Snapshots are read-only; clone a snapshot to export it as a writable disk. Growth writes one zero block at the new end, leaving a sparse gap.

Each volume has a separate socket, one registered storage thread, and one active NBD session at a time. Clients may disconnect and reconnect. The worker uses the fixed export name `rustnbd` advertised by the crate. The [VM parser](../src/vm.rs), [XML generator](../src/domain_xml.rs), and [reconciler](../src/vm_reconcile.rs) preserve the socket path and guest bus.

Example [libvirt disk XML](https://libvirt.org/formatdomain.html#hard-drives-floppy-disks-cdroms), validated against the local domain schema:

```xml
<disk type='network' device='disk'>
  <driver name='qemu' type='raw'/>
  <source protocol='nbd' name='rustnbd'>
    <host transport='unix' socket='/run/qtr/nbd/pool.sock'/>
  </source>
  <target dev='vda' bus='virtio'/>
</disk>
```

## Reproduce the userspace probe

```sh
bash examples/bcachefs-userspace/run.sh
```

The [runner](../examples/bcachefs-userspace/run.sh) downloads the pinned vendored release or accepts its `.tar.zst` path as the only argument. It checks the SHA-256 digest, vendors the storage workspace's locked Cargo dependencies, builds offline in a temporary directory, and removes it on exit. Use Linux with Python 3, `qemu-io`, `qemu-img`, `protoc`, Cargo, Rust, a C toolchain, pkg-config, zstd, and the upstream [native build dependencies](https://evilpiepirate.org/git/bcachefs-tools.git/plain/debian/control?h=v1.40.1), including liburcu ≥ 0.15. No root privileges, host mounts, or physical test disks are needed.

The upstream CLI formats three disposable 1 GiB sparse files and runs `fsck -K -n -f`. The [Rust probe](../examples/bcachefs-userspace/probe.rs) is a separate binary built inside the upstream workspace, not a dependency of qtr. It calls `OpenFs::open`, creates a regular inode, and uses the tools' [internal I/O wrapper](https://evilpiepirate.org/git/bcachefs-tools.git/plain/src/wrappers/io.rs?h=v1.40.1). A 512-byte update uses a 4 KiB read-modify-write, not an unaligned engine write.

On Fedora with Rust 1.100.1, both clean shutdown and `_exit(77)` immediately after `journal_flush()` passed. A new process reopened each pool, looked up the inode by name, checked all 12 KiB including the zero-filled hole and overwritten sector, and closed cleanly. The second pool replayed its journal. Both userspace checks returned zero. This tests process loss after a flush, not power loss or concurrent writes.

### QEMU and Linux guest

The third pool holds a sparse 16 MiB volume. The [NBD adapter](../storage/nbd/src/lib.rs) delegates negotiation and transmission to [`nbd` 0.3.1](https://docs.rs/nbd/0.3.1/nbd/server/). The [volume adapter](../storage/volume/mod.rs) implements `Read`, `Write`, and `Seek`, aligns transfers, and maps flush to `journal_flush()`.

The [QEMU test](../examples/bcachefs-userspace/check-nbd.py) writes a 128 KiB pattern, overwrites a 4 KiB boundary, writes the last sector, flushes, and reconnects. After a worker restart, `qemu-img` reads the entire export for byte comparison.

To insert a real guest between the reconnect and final comparison, supply an absolute path to an x86_64 kernel with built-in virtio PCI, virtio-blk, devtmpfs, initramfs, and serial console support. This also requires `qemu-system-x86_64`, `cpio`, and the `x86_64-unknown-linux-musl` Rust target.

```sh
QTR_NBD_GUEST_KERNEL="/boot/vmlinuz-$(uname -r)" bash examples/bcachefs-userspace/run.sh
```

QEMU boots the supplied kernel and a small [Rust init](../examples/bcachefs-userspace/guest.rs) from an initramfs. The guest verifies the cross-block pattern on `/dev/vda`, writes and syncs a new sector, then powers off. The subsequent full comparison includes this sector. This tests a data disk, not booting an installed OS from NBD.

The test exercises online management and dynamic exports. With a guest kernel, it takes a snapshot while the guest remains connected, exports a clone, and checks isolation after the guest writes again. It also exercises offline growth, ancestor deletion, and rejection of duplicate creation, shrinking, snapshot modification, and deletion of exported volumes.

## Remaining gates and migration

Before production use, add persistent pool and volume identity checks, automatic attachment recovery, and request-level validation and error handling for interrupted NBD writes. The adapter currently checks each transfer chunk, not the complete request. Test concurrent writes, actual media, host power loss, SELinux access, and boot from an imported system disk. Compare random-write p99, flush latency, and CPU cost against QCOW2 on equivalent storage.

For offline migration, stop writers, exclude saved VM state and active block jobs, and inventory the backing chain, siblings, snapshots, and bitmaps. Flatten each selected disk view into a new raw staging file or a verified empty export. Compare virtual sizes separately from [content comparison](https://www.qemu.org/docs/master/tools/qemu-img.html), which can ignore a zero tail. Keep the original chain and XML until acceptance. Reverting XML after new writes loses those changes.

## What has been verified

- [QEMU's Unix socket client](https://www.qemu.org/docs/master/system/images.html) and a Linux guest completed the userspace bcachefs NBD test above. All 16 MiB matched after restarting the worker.
- A 32 MiB QCOW2 overlay with overlapping base and leaf writes converted to raw and passed `qemu-img compare` and byte checks after removal of both temporary sources.
- The existing file backend supports `qtr disk reflink --source template.raw --path node.raw`, [API cloning](web-api.md), managed runs, and [raw Fedora installation](fedora-installation.md). Reflink isolation and cleanup were tested on Btrfs. These file operations are separate from userspace pool integration.
