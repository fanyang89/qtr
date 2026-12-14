# SPDK vhost-user-blk and local NBD: guest fio results

On two Intel Optane 900P 280 GB drives, the [SPDK vhost-user-blk](vm-configuration.md#spdk-vhost-user-blk)
path reached **160,506 random read IOPS** and **5,116 MiB/s sequential
read throughput** with io_uring. These measurements compare complete
storage paths. SPDK bypassed both NBD and bcachefs, including the
filesystem's copy-on-write and snapshot semantics.

| Backend | Guest engine | 4 KiB randread IOPS | 4 KiB randwrite IOPS | 256 KiB write MiB/s | 256 KiB read MiB/s |
|---|---|---:|---:|---:|---:|
| SPDK RAID0 | libaio | 158,220 | 161,299 | 4,523 | 5,183 |
| SPDK RAID0 | io_uring | 160,506 | 163,096 | 4,518 | 5,116 |
| bcachefs + NBD | libaio | 5,635 | 4,306 | 194.8 | 266.4 |
| bcachefs + NBD | io_uring | 5,536 | 4,261 | 194.9 | 277.7 |

## Setup

Tested on 2026-12-14 with qtr `98e4591` plus the vhost-user disk changes.
The guest had 4 vCPUs, 4 GiB RAM, Linux `7.0.0-48-generic`, fio 3.41
and one virtio-blk data disk.

- **SPDK:** NVMe PCIe via VFIO, RAID0 with 64 KiB strips, one 8 GiB
  slice, one vhost poll group and four guest queues. The local SPDK
  v23.01 debug fork (`d3d90a053`) needed explicit vhost thread and
  guest memory registration in its launcher. Shared 2 MiB hugepages
  avoided a DMA registration failure with ordinary memfd RAM.
- **NBD:** one 16 GiB [qtr volume](local-storage-bcachefs.md) on a
  two-device bcachefs-tools 1.40.1 pool with one data and metadata
  replica, one Unix NBD export and QEMU `cache=none`. bcachefs allocated
  data across the drives without a fixed RAID0 stripe.

## Workload and checks

Prewrite an 8 GiB range on a disposable guest disk. Run each workload
separately, once per engine, with `direct=1`, `numjobs=1`, `iodepth=32`,
`time_based=1`, `ramp_time=3` and `runtime=20`. Writes did not request
per-I/O fsync. Each table cell represents one sample.

SPDK counters showed 4 GiB written per drive during prefill. A separate
128 MiB CRC32C write and readback passed. With a 5 s ramp and 20 s
measurement, io_uring random reads reached 168,423 IOPS at 4 jobs × QD32
and 162,023 at 16 jobs × QD32. Increasing job count did not improve
throughput consistently on this configuration.
