# SPDK vhost-user-blk and local NBD: guest fio results

On two Intel Optane 900P 280 GB drives, the [SPDK vhost-user-blk](vm-configuration.md#spdk-vhost-user-blk)
release build averaged **1,036,354 random read IOPS** across five runs
with 16 io_uring jobs at QD32 each. One job reached 196,127 IOPS.
These measurements compare complete
storage paths. SPDK bypassed both NBD and bcachefs, including the
filesystem's copy-on-write and snapshot semantics.

## Single job at QD32

| Backend | Guest engine | 4 KiB randread IOPS | 4 KiB randwrite IOPS | 256 KiB write MiB/s | 256 KiB read MiB/s |
|---|---|---:|---:|---:|---:|
| SPDK RAID0 release | libaio | 183,580 | 181,779 | 4,518 | 5,134 |
| SPDK RAID0 release | io_uring | 196,127 | 187,054 | 4,521 | 5,081 |
| SPDK RAID0 debug fork | libaio | 158,220 | 161,299 | 4,523 | 5,183 |
| SPDK RAID0 debug fork | io_uring | 160,506 | 163,096 | 4,518 | 5,116 |
| bcachefs + NBD | libaio | 5,635 | 4,306 | 194.8 | 266.4 |
| bcachefs + NBD | io_uring | 5,536 | 4,261 | 194.9 | 277.7 |

## Setup

Tested on 2026-12-14 with qtr's vhost-user disk support (`e9f37ad`).
The guest had 4 vCPUs, 4 GiB RAM, Linux `7.0.0-48-generic`, fio 3.41
and one virtio-blk data disk.

- **SPDK:** NVMe PCIe via VFIO, RAID0 with 64 KiB strips, one 8 GiB
  slice and four guest queues. `task build:spdk` built upstream SPDK
  v26.09 (`0bbb7fe4dccf`) with DPDK 26.03.0. Reactors ran on CPUs 12
  and 13, with one controller thread on CPU 13. The earlier local SPDK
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
128 MiB CRC32C write and readback passed on both SPDK builds.

## Concurrent 4 KiB random reads

Run inside the guest on the prefilled data disk:

```sh
fio --name=randread --filename=/dev/vdb --size=8G --ioengine=io_uring \
  --direct=1 --rw=randread --bs=4k --iodepth=32 --numjobs=16 \
  --group_reporting --time_based --ramp_time=5 --runtime=20
```

The release runs used one queue per vCPU. The 4-vCPU guest was unpinned;
larger guests used consecutive host CPUs starting at 16. Nonzero interrupt
coalescing delays used a 10,000 IOPS threshold. Each row reports the
mean IOPS and the mean of the per-run p99 completion latencies.

| vCPUs | Jobs | Delay (µs) | Runs | IOPS | p99 (µs) |
|---:|---:|---:|---:|---:|---:|
| 4 | 16 | 0 | 5 | 1,036,354 | 791 |
| 8 | 16 | 0 | 1 | 966,873 | 766 |
| 8 | 16 | 4 | 3 | 1,014,692 | 2,075 |
| 8 | 32 | 0 | 1 | 908,701 | 1,892 |
| 15 | 32 | 12 | 1 | 896,981 | 5,341 |

All five 4-vCPU runs exceeded one million IOPS (1,027,363–1,052,240).
The earlier debug fork reached 162,023 IOPS at the same 16 × QD32.
The version, launcher and build flags changed together, so the 6.4×
difference cannot be attributed to compiler optimization alone.
