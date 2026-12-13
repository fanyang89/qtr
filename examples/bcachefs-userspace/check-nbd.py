"""Exercise the disposable userspace worker through QEMU's NBD client."""

import os
import subprocess
import sys
from contextlib import contextmanager
from pathlib import Path

CLI = [sys.argv[1], "--pool", "probe.img"]
URL = "nbd+unix:///rustnbd?socket=base.sock"
SIZE = 16 << 20


def storage(*args, reject=False):
    result = subprocess.run([*CLI, *args], text=True, capture_output=True, timeout=20)
    if (result.returncode == 0) == reject:
        raise RuntimeError(f"unexpected status for {args}: {result.stderr}")
    return result.stdout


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
        result = subprocess.run(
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
            timeout=45,
            check=True,
        )
        if b"QTR_GUEST_VDA_OK" not in result.stdout:
            raise RuntimeError(result.stdout.decode(errors="replace"))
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
    expected[1048576:1049088] = b"D" * 512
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
storage("delete", "base")
storage("delete", "frozen")
with worker("child"):
    qemu_io("read -P 0x55 0 512", "read -P 0x42 3584 1024", name="child")
storage("delete", "child")
print("NBD: snapshot, clone isolation, growth and parent deletion passed")
