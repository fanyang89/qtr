"""Exercise the disposable userspace worker through QEMU's NBD client."""

import os
import subprocess
import sys
from contextlib import contextmanager
from pathlib import Path

CLI = [sys.argv[1], "--pool", "probe.img"]
URL = "nbd+unix:///rustnbd?socket=base.sock"
SIZE = 16 << 20


def storage(*args, reject=False, online=False):
    cli = [sys.argv[1], "--control", "control.grpc"] if online else CLI
    result = subprocess.run([*cli, *args], text=True, capture_output=True, timeout=20)
    if (result.returncode == 0) == reject:
        raise RuntimeError(f"unexpected status for {args}: {result.stderr}")
    return result.stdout


def control(*args, reject=False):
    return storage(*args, reject=reject, online=True)


@contextmanager
def worker(*names):
    with subprocess.Popen(
        [*CLI, "serve", "--dir", ".", *names], stdout=subprocess.PIPE, text=True
    ) as proc:
        try:
            for line in proc.stdout:
                if line.startswith("ready:"):
                    break
            else:
                raise RuntimeError("worker exited before binding its socket")
            yield
            proc.terminate()
            if proc.wait(timeout=15) != 0:
                raise RuntimeError(f"worker failed: {proc.returncode}")
        finally:
            if proc.poll() is None:
                proc.kill()


def qemu_io(*commands, name="base"):
    args = ["qemu-io", "-f", "raw"]
    for command in commands:
        args.extend(["-c", command])
    url = f"nbd+unix:///rustnbd?socket={name}.sock"
    subprocess.run([*args, url], check=True, timeout=30)


storage("init", "--size-mib", "1024")
storage("create", "base", "--size-mib", "16")
storage("create", "base", "--size-mib", "8", reject=True)
with worker():
    if Path("control.grpc").stat().st_mode & 0o777 != 0o600:
        raise RuntimeError("unexpected control socket permissions")
    control("create", "scratch", "--size-mib", "4")
    control("grow", "scratch", "--size-mib", "8")
    control("export", "scratch")
    control("export", "scratch", reject=True)
    control("delete", "scratch", reject=True)
    control("grow", "scratch", "--size-mib", "12", reject=True)
    qemu_io("write -P 0x22 0 512", "flush", name="scratch")
    control("snapshot", "scratch", "point")
    control("export", "point", reject=True)
    qemu_io("write -P 0x33 0 512", "flush", name="scratch")
    control("rollback", "point", "scratch", reject=True)
    control("unexport", "scratch")
    control("grow", "scratch", "--size-mib", "12")
    control("rollback", "base", "scratch", reject=True)
    control("export", "scratch")
    qemu_io("read -P 0x33 0 512", "read -P 0 10M 512", name="scratch")
    control("unexport", "scratch")
    control("rollback", "point", "scratch")
    control("export", "scratch")
    qemu_io("read -P 0x22 0 512", "write -P 0x33 0 512", "flush", name="scratch")
    control("clone", "point", "copy")
    control("export", "copy")
    qemu_io("read -P 0x22 0 512", name="copy")
    if "scratch\t8388608\trw" not in control("list"):
        raise RuntimeError("missing online volume")
    for name in ["scratch", "copy"]:
        control("unexport", name)
        control("delete", name)
    control("delete", "point")
print("gRPC: online volume management and dynamic exports passed")
if Path("control.grpc").exists() or Path("scratch.sock").exists():
    raise RuntimeError("worker left stale sockets")
with worker("base"):
    storage("delete", "base", reject=True)
    qemu_io(
        "write -P 0x41 0 128k",
        "write -P 0x42 3584 1024",
        f"write -P 0x43 {SIZE - 512} 512",
        "flush",
    )
    qemu_io(
        "read -P 0x41 0 3584",
        "read -P 0x42 3584 1024",
        "read -P 0x41 4608 512",
        "read -P 0 1M 4k",
    )

kernel = os.environ.get("QTR_NBD_GUEST_KERNEL")
if kernel:
    with worker("base"):
        with subprocess.Popen(
            [
                "qemu-system-x86_64",
                "-machine",
                "accel=kvm:tcg",
                "-cpu",
                "max",
                "-m",
                "512M",
                "-nodefaults",
                "-no-reboot",
                "-display",
                "none",
                "-serial",
                "stdio",
                "-kernel",
                kernel,
                "-initrd",
                "initramfs.cpio",
                "-append",
                "console=ttyS0 quiet panic=1",
                "-drive",
                f"file={URL},format=raw,if=none,id=volume",
                "-device",
                "virtio-blk-pci,drive=volume",
            ],
            stdout=subprocess.PIPE,
            stdin=subprocess.PIPE,
        ) as guest:
            try:
                for line in guest.stdout:
                    if b"QTR_GUEST_SNAPSHOT_READY" in line:
                        break
                else:
                    raise RuntimeError("guest failed before snapshot")
                control("unexport", "base", reject=True)
                control("create", "other", "--size-mib", "8")
                control("snapshot", "base", "live")
                control("clone", "live", "fork")
                control("export", "fork")
                qemu_io("read -P 0x44 1M 512", name="fork")
                output, _ = guest.communicate(b"resume\n", timeout=30)
                if guest.returncode or b"QTR_GUEST_VDA_OK" not in output:
                    raise RuntimeError(output.decode(errors="replace"))
                qemu_io("read -P 0x44 1M 512", name="fork")
                control("unexport", "fork")
                for name in ["fork", "live", "other"]:
                    control("delete", name)
            finally:
                if guest.poll() is None:
                    guest.kill()
        print("gRPC: snapshot and clone during a live Linux NBD session passed")
        print("NBD: Linux guest read, write and sync on /dev/vda passed")

with worker("base"):
    subprocess.run(
        ["qemu-img", "convert", "-f", "raw", "-O", "raw", URL, "readback.raw"],
        check=True,
        timeout=45,
    )

expected = bytearray(SIZE)
expected[: 128 << 10] = b"A" * (128 << 10)
expected[3584:4608] = b"B" * 1024
expected[-512:] = b"C" * 512
if kernel:
    expected[1048576:1049088] = b"E" * 512
if Path("readback.raw").read_bytes() != expected:
    raise RuntimeError("reopened NBD volume differs from expected disk contents")
print("NBD: all 16 MiB match after worker restart")

storage("snapshot", "base", "frozen")
storage("grow", "frozen", "--size-mib", "20", reject=True)
storage("clone", "frozen", "child")
storage("grow", "child", "--size-mib", "20")
storage("grow", "child", "--size-mib", "8", reject=True)
listing = storage("list")
if "child\t20971520\trw" not in listing or "frozen\t16777216\tro" not in listing:
    raise RuntimeError(listing)
with worker("base", "child"):
    qemu_io("write -P 0x55 0 512", "flush", name="child")
    qemu_io("read -P 0x41 0 512", "write -P 0x66 512 512", "flush")
    qemu_io("read -P 0x41 512 512", "read -P 0 18M 4k", name="child")
storage("snapshot", "child", "before")
storage("rollback", "frozen", "before", reject=True)
storage("rollback", "frozen", "missing", reject=True)
storage("rollback", "base", "child", reject=True)
storage("rollback", "missing", "child", reject=True)
with worker("child"):
    qemu_io("read -P 0x55 0 512", "read -P 0 18M 4k", name="child")
storage("rollback", "frozen", "child")
listing = storage("list")
if f"child\t{SIZE}\trw" not in listing or f"frozen\t{SIZE}\tro" not in listing:
    raise RuntimeError(listing)
storage("delete", "before")
storage("delete", "base")
storage("delete", "frozen")
with worker("child"):
    qemu_io("read -P 0x41 0 1024", "read -P 0x42 3584 1024", name="child")
storage("delete", "child")
print("NBD: snapshot, clone isolation, growth, rollback and parent deletion passed")
