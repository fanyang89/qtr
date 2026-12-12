# Guest kernel tests and bisection

`qtr kernel test` builds one Linux commit and runs a shell script in a
fresh QEMU/KVM guest. `qtr kernel bisect` uses the same test to find the
first bad commit between two revisions. Neither command needs a persistent
VM, a disk image, SSH or a libvirt domain.

## Prerequisites

- Linux x86-64, read/write access to `/dev/kvm`, `qemu-system-x86_64`,
  [virtme-ng](https://github.com/arighi/virtme-ng) (`vng`, tested on
  1.42), Git, GNU `timeout` and kernel build tools. Some configurations
  need a static BusyBox on `PATH` for the initramfs.
- A local Linux Git checkout. For custom configs enable KVM guest support,
  virtio console, sysfs, and the filesystem transport used by vng. Keep
  boot messages enabled: qtr checks `Hypervisor detected: KVM`.
- Use trusted source trees and scripts. Kernel makefiles run on the host.
  The guest uses virtme-ng's host-derived userspace. Use a separate test
  host if the workload needs isolation from host files.

Omit `--config` to generate a small built-in guest config with `vng
--kconfig` once at `--rev` or `--good`. qtr saves it as `baseline.config`
and reuses it for every revision. See `config.log` for generation errors.

## Run a test

Write a self-contained POSIX shell script. qtr mounts a copy read-only
and runs `sh /mnt/repro.sh` in the guest. Test output is in the console
log. Return **0** for a verified pass, **42** only for the target
regression, and **125** for an unusable test. Other script failures
(including a missing command) also skip the revision.

For example, [kernel-memcg.sh](../examples/kernel-memcg.sh) checks an
interface specific to `kernel-smtx`. It first checks two neighboring
attributes to distinguish a missing feature from a removed attribute.
Run these examples from the qtr checkout, adjusting the kernel path:

```sh
qtr kernel test --repo ~/workspace/kernel-smtx --rev cece6e6e7 \
  --test examples/kernel-memcg.sh --out run-01

qtr kernel bisect --repo ~/workspace/kernel-smtx \
  --good cece6e6e7 --bad 7ac0083b6 \
  --test examples/kernel-memcg.sh --out run-02 -j 16 --timeout 120
```

Use a new output directory with an existing parent outside the Linux
checkout. The absolute path may contain ASCII letters, digits, `/`, `.`,
`_` and `-`. `-j` defaults to the available CPU count. `--timeout` is
per boot in seconds, including test execution (default 120). Each make
target has a one-hour limit.

## Reuse compiled objects across runs

Install `ccache` and pass the same `--ccache-dir` to `kernel test` and
`kernel bisect`. Use a different `--out` for each new run:

```sh
cache="$HOME/.cache/qtr/kernel"
qtr kernel test --repo ~/workspace/kernel-smtx --rev cece6e6e7 \
  --test examples/kernel-memcg.sh --out check --ccache-dir "$cache"
qtr kernel bisect --repo ~/workspace/kernel-smtx \
  --good cece6e6e7 --bad 7ac0083b6 --test examples/kernel-memcg.sh \
  --out search --ccache-dir "$cache"
ccache -d "$cache" -s
```

This option uses native `CC=ccache gcc` and sets `CCACHE_BASEDIR` to
each run directory so equivalent paths can match across worktrees.
GCC prefix maps normalize the DWARF build directory and source macros.
Unset `LLVM` and `CROSS_COMPILE` first. Kbuild output, module trees,
guest boots and verdicts stay local to each run. Cache hits depend on
compiler, config and source inputs.

## Test an in-tree module

Pass `--config` to override the generated baseline. If `olddefconfig`
resolves `CONFIG_MODULES=y`, qtr builds `modules` and lets vng expose
the matching module tree inside the guest. This requires `depmod` on
the host. No modules are installed in the host's `/lib/modules`.

For example, copy the generated config and enable the dummy network
driver as a module. The test checks its version, loads it and unloads it.

```sh
cp run-01/baseline.config modules.config
~/workspace/kernel-smtx/scripts/config --file modules.config \
  -e MODULES -e MODULE_UNLOAD -m DUMMY -d ASYNC_FORK
qtr kernel test --repo ~/workspace/kernel-smtx --rev cece6e6e7 \
  --config modules.config --test examples/kernel-module.sh --out run-03
```

The example disables `ASYNC_FORK` because this `kernel-smtx` revision
exports `copy_huge_pmd` and `copy_huge_pud` with that option even when
transparent huge pages are disabled, causing module-enabled builds to
fail at link time.

If your test depends on a module, check that it loads before assigning
a verdict. Treat missing prerequisites as a skip, not a regression.

## Match a panic, hung task or stack frame

Add `--console-match TEXT` to either command when a regression can
prevent the script from returning. For example, given a reproducer that
can block a writer on a filesystem, run:

```sh
qtr kernel bisect --repo ~/src/linux --good "$good" --bad "$bad" \
  --test ./writer.sh --config ./storage.config --out run-hang \
  --timeout 300 --console-match 'blocked for more than' \
  --console-match 'mnt_want_write+'
```

For a panic, use `--console-match 'Kernel panic - not syncing:'` and
another `--console-match` with a distinctive function name, omitting
unstable offsets. Matches are literal, case-sensitive and may appear in
any order on separate lines. All fragments must appear during the same
test, but they need not belong to the same trace. Use specific fragments.

This mode needs writable `/dev/kmsg` **in the guest**. qtr checks the
KVM boot and release, then matches between per-boot start and end
markers. Script stdout and stderr go to `stdout-N.log` instead of the
console. Boot messages, shutdown messages after the end marker, and
ordinary script output cannot satisfy the signature.

| Outcome | Verdict |
| --- | --- |
| Guest times out or crashes during the test, all fragments present | Bad |
| Guest times out or crashes without the full signature | Skip |
| Script exits 0 | Bad if all fragments match, otherwise good |
| Script exits 42 | Bad if all fragments match, otherwise skip |
| Other script status, including 125 | Skip |

The generated config requests `CONFIG_DETECT_HUNG_TASK=y`. Check the
resolved config and allow time for the detector to report the task
before qtr's timeout. The kernel default is often 120 seconds; the
default qtr timeout also includes boot time. Capture the full signature
from a known bad guest first. qtr saves the requested fragments in
`console-match.txt`.

## Results and recovery

`kernel test` exits 0 (good), 42 (bad), 125 (skip), or 128 (runner
error). `kernel bisect` requires good to be a strict ancestor of bad.
It boots each endpoint twice, then votes directly with `git bisect
good`, `bad` or `skip`. A build failure or timeout alone cannot vote
bad. A launcher error, malformed guest response, or mismatched kernel
stops the run. Three consecutive skips stop the search. If Git reports
multiple candidates, inspect `bisect.log` and fix the skipped revisions
before trying again.

For a unique result qtr retests each parent and the suspected commit
twice. Only a confirmed result prints `First bad commit:` and exits 0.
The search assumes deterministic, monotonic behavior. Without
`--console-match`, a panic or hang does not count as reproduction.

The run directory contains:

- `baseline.config` and `input/repro.sh`: frozen inputs.
- `build/`: incremental Kbuild output. Each revision starts with the
  original config and runs `olddefconfig` and `bzImage`. qtr adds the
  short SHA to `LOCALVERSION` and compares `uname -r` with the build.
- `<sha>/<attempt>/`: build log, resolved config, numbered console and
  guest protocol logs, and the verdict with elapsed time once available.
- `bisect.log`: Git's decisions during a search.
- `bisect.json`: resolved endpoints, run settings, input hashes and
  completed bisection steps. qtr replaces it atomically after each step.

Once `bisect.json` exists, resume an interrupted search in place:

```sh
qtr kernel resume --out run-02
```

Keep the original checkout, output directory and toolchain in place.
qtr verifies `baseline.config` and `input/repro.sh`, requires a clean
detached `linux/` worktree and rejects concurrent use of the same run.
If a build or guest is still running, let it exit before resuming.
qtr restarts Git bisect with the saved SHAs and replays completed
votes, including skips. An unfinished step starts again, with new logs.
Endpoint checks, probes and final confirmations are independent, even
for the same commit. Start a new run to change inputs or retry skipped
votes. Runs interrupted before the initial checkpoint need a new `--out`.

The detached `linux/` worktree is removed on normal completion. After
an error or interruption, inspect the logs and `git -C run-02/linux
status`. Once finished with that checkout, remove it with
`git -C ~/workspace/kernel-smtx worktree remove "$PWD/run-02/linux"`.
The build directory can be large; retain it only as long as needed.

## Reference experiment

The original harness tested 21 commits including two merges in the
example range. Four Git probes (`da9054bbb`, `a90c8926c`, `e2e6feabb`,
`d48ee6b86`) took about 53 seconds excluding the initial build and
confirmation. Twelve guest boots took 1.31–1.53 seconds each with two
vCPUs and 1 GiB. The expected boundary is `e2e6feabb` (`mm:
memcg_zombie_reaper: remove unused sysfs attr`), an intentional interface
change. Its parent `d48ee6b86` still exposes `scan_interval`.

Interrupting qtr with `SIGINT` at the first probe and resuming restored
both endpoint checks and found the same boundary. In two separate
`kernel test` runs at `cece6e6e7` with the same config, the build and
guest test took 69.7 seconds with an empty cache and 17.1 seconds with
the shared cache. The second run hit 2,020 of 2,123 cacheable calls.
