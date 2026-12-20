"""Disposable qemu:///session experiment with a local kernel and serial probe."""

import json
import os
from pathlib import Path
import re
import secrets
import select
import shutil
import socket
import sqlite3
import subprocess as sp
import tempfile
import time
import urllib.request as http
from urllib.error import HTTPError, URLError
import xml.etree.ElementTree as ET

uri = "qemu:///session"
name = "qtr-io-" + secrets.token_hex(5)
token = secrets.token_hex(32)
qtr = Path("target/debug/qtr").resolve()
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    url = f"http://127.0.0.1:{s.getsockname()[1]}"


def virsh(*args, data=None):
    return sp.check_output(
        ["virsh", "-c", uri, *args], text=True, input=data, timeout=15
    ).strip()


def api(method, route="", data=None, expected=None, run_id=name):
    prefix = "/runs/" + run_id if run_id else ""
    req = http.Request(
        url + "/api/v1" + prefix + route,
        method=method,
        headers={
            "Authorization": "Bearer " + token,
            "Content-Type": "application/json",
        },
        data=json.dumps(data).encode() if data is not None else None,
    )
    try:
        with http.urlopen(req, timeout=20) as r:
            body = r.read()
            assert expected is None, body
            return json.loads(body) if body else None
    except HTTPError as e:
        if e.code == expected:
            return
        raise RuntimeError(e.read()) from e


def start(root):
    proc = sp.Popen(
        [
            qtr,
            "web",
            "--listen",
            url[7:],
            "--connect-uri",
            uri,
            "--state-dir",
            root / "state",
            "--image-root",
            root / "images",
            "--log-root",
            root / "logs",
            "--media-root",
            root / "media",
        ],
        env=dict(os.environ, QTR_API_TOKEN=token),
    )
    for _ in range(100):
        try:
            api("PUT")
            return proc
        except URLError:
            time.sleep(0.05)
    proc.kill()
    raise RuntimeError("qtr startup failed")


def initramfs(root):
    (root / "dev").mkdir()
    (root / "lib64").mkdir()
    for lib in ["libc.so.6", "ld-linux-x86-64.so.2"]:
        shutil.copy("/lib64/" + lib, root / "lib64" / lib)
    sp.run(["gcc", Path(__file__).with_name("init.c"), "-o", root / "init"], check=True)
    with (root / "ramfs").open("wb") as out:
        sp.run(
            ["cpio", "-oH", "newc"],
            cwd=root,
            check=True,
            stdout=out,
            input=b"dev\ninit\nlib64\nlib64/ld-linux-x86-64.so.2\nlib64/libc.so.6\n",
        )


def boot(root):
    xml = ET.fromstring(virsh("dumpxml", name))
    devices = xml.find("devices")
    for nic in devices.findall("interface"):
        devices.remove(nic)
    for tag, text in [
        ("kernel", "/boot/vmlinuz-" + os.uname().release),
        ("initrd", str(root / "ramfs")),
        ("cmdline", "console=ttyS0 quiet panic=-1"),
    ]:
        ET.SubElement(xml.find("os"), tag).text = text
    virsh("define", "/dev/stdin", data=ET.tostring(xml, encoding="unicode"))
    virsh("start", name)
    fd = os.open(virsh("ttyconsole", name), os.O_RDWR | os.O_NOCTTY)

    def wait(pattern):
        data = b""
        end = time.monotonic() + 20
        while time.monotonic() < end and select.select([fd], [], [], 20)[0]:
            data += os.read(fd, 4096)
            match = re.search(pattern, data)
            if match:
                return match
        raise RuntimeError(data[-1200:])

    wait(rb"PROBE READY")

    def io(op, disk=1, sector=16, value=33, error=0):
        os.write(fd, f"{op} {disk} {sector} {value}\n".encode())
        result = tuple(
            map(int, wait(rb"RESULT (-?\d+) (\d+) (\d+) (\d+)\r?\n").groups())
        )
        assert result[1] == error and result[0] == (
            -1 if error else 0 if op == "f" else 4096
        ), result
        return result

    return io


def run(root):
    initramfs(root)
    images = root / "images"
    images.mkdir()
    with (images / "base.raw").open("wb") as f:
        f.truncate(16 << 20)
    proc = start(root)
    try:
        disks = []
        for i in range(2):
            image = f"{name}-{i}.raw"
            api(
                "POST",
                "/resources",
                dict(
                    kind="imageClone", sourceImageId="base.raw", request=dict(id=image)
                ),
            )
            disks.append(dict(imageId=image, format="raw", blockFaults=bool(i)))
        api(
            "POST",
            "/resources",
            dict(
                kind="vm",
                request=dict(
                    name=name,
                    disks=disks,
                    resources=dict(vcpus=1, memoryMib=512),
                    networkId=name,
                    console=dict(graphics="none"),
                ),
            ),
        )

        def resize(disk, size, expected=None):
            return api(
                "POST",
                f"/images/{disk}/resize",
                dict(sizeBytes=size),
                expected,
                run_id=None,
            )

        resize(image, 16 << 20)
        resize(image, 32 << 20, 409)
        resize(disks[0]["imageId"], 32 << 20)
        assert (images / disks[0]["imageId"]).stat().st_size == 32 << 20
        attempt = sp.run(
            [qtr, "vm", "disk-resize", name, "vdb", "32MiB", "--connect-uri", uri],
            capture_output=True,
            text=True,
            timeout=10,
        )
        assert attempt.returncode and "fixed storage slice" in attempt.stderr, attempt
        assert (images / image).stat().st_size == 16 << 20
        print(
            "Offline resize rejected via CLI and REST; ordinary disk grew to 32 MiB",
            flush=True,
        )
        io = boot(root)

        def check_writer_lock():
            writer = sp.run(
                ["qemu-io", "-f", "raw", "-c", "length", images / image],
                capture_output=True,
                text=True,
                env=dict(os.environ, LC_ALL="C"),
                timeout=5,
            )
            assert (
                writer.returncode and 'Failed to get "write" lock' in writer.stderr
            ), writer

        check_writer_lock()
        io("w")
        io("f")
        io("r")
        assert io("r", 0)[2] < 150

        def cli(*args):
            return json.loads(
                sp.check_output(
                    [qtr, "fault", "--json", "--api-url", url, *args, "--run", name],
                    env=dict(os.environ, QTR_API_TOKEN=token),
                    timeout=15,
                )
            )

        for mode, op in [
            ("readEio", "r"),
            ("writeEio", "w"),
            ("readLatency", "r"),
            ("writeLatency", "w"),
            ("flushError", "f"),
            ("flushStall", "f"),
        ]:
            timed = mode.endswith(("Latency", "Stall"))
            spec = dict(kind="block", mode=mode, vm=name, imageId=image)
            if timed:
                spec["delayMs"] = 200
            if mode == "readEio":
                fid = cli("block", "read-eio", "--image", image, "--vm", name)["id"]
            else:
                fid = api("POST", "/faults", spec)["id"]
            fault = "/faults/" + fid
            if mode == "readEio":
                proc.kill()
                proc.wait()
                proc = start(root)
            assert api("GET", fault + "/observe")["activeOnHost"]
            check_writer_lock()
            if op == "f":
                io("w")
                io("w", 0)
            else:
                assert io("w" if op == "r" else "r")[2] < 150
            result = io(op, error=0 if timed else 5)
            print(mode, result, flush=True)
            if timed:
                assert result[2] >= 180
            assert io(op, 0)[2] < 150
            for _ in range(2):
                api("POST", fault + "/heal")
            if op == "f":
                io("w")
            assert io(op)[2] < 150
            assert not api("GET", fault + "/observe")["activeOnHost"]
            check_writer_lock()
        print("CLI, qtr restart, isolation and repeated heal OK", flush=True)
        cache = dict(kind="block", mode="volatileCache", vm=name, imageId=image)
        other = name + "-other"
        api("PUT", run_id=other)
        try:
            api("POST", "/faults", cache, 409, run_id=other)
            assert not api("GET", "/faults", run_id=other)
        finally:
            api("POST", "/cleanup", run_id=other)
        api("POST", "/faults", cache)
        io("w", value=99)
        cli("heal-all")
        assert io("r")[3] == 99
        for trial in range(50):
            fid = api("POST", "/faults", cache)["id"]
            fault = "/faults/" + fid
            io("w", value=trial + 1)
            io("w", sector=24, value=91 + trial)
            io("f")
            io("w", value=123)
            io("w", sector=24, value=124)
            assert io("r")[3] == 123
            if trial == 0:
                proc.kill()
                proc.wait()
                proc = start(root)
                check_writer_lock()
                api("POST", "/faults", dict(cache, mode="powerLoss", id="stale"), 409)
            assert api("GET", fault + "/observe")["counters"]["dirtySectors"] == 16
            cut = dict(cache, mode="powerLoss", id=fid)
            if trial == 0:
                db = sqlite3.connect(root / "state/runs/runs.sqlite3")
                try:
                    db.execute("""CREATE TRIGGER fail_cut BEFORE INSERT ON run_events
                                WHEN NEW.kind='power_loss' BEGIN SELECT RAISE(ABORT,'lost outcome'); END""")
                    api("POST", "/faults", cut, 500)
                    assert (
                        api("GET", fault + "/observe")["counters"]["lostSectors"] == 16
                    )
                    db.execute("DROP TRIGGER fail_cut")
                finally:
                    db.close()
                proc.kill()
                proc.wait()
                proc = start(root)
            api("POST", "/faults", cut)
            if trial == 0:
                api("POST", "/faults", cut)
                check_writer_lock()
                print(
                    "Second writer rejected before, during and after faults", flush=True
                )
            assert api("GET", fault + "/observe")["counters"]["lostSectors"] == 16
            io("r", error=5)
            io("r", 0)
            api("POST", fault + "/heal")
            assert io("r")[3] == trial + 1
            assert io("r", sector=24)[3] == 91 + trial
        events = api("GET", "/events")
        cuts = [e for e in events if e["kind"] == "power_loss"]
        requests = [e for e in events if e["kind"] == "power_loss_requested"]
        assert len(requests) == len({e["subject"] for e in cuts}) == 50
        assert len(cuts) == 50 and all(e["detail"]["lostSectors"] == 16 for e in cuts)
        print(
            "Lost outcome recovered after restart; 50 unique requests and outcomes",
            flush=True,
        )
        print(
            "Power loss: 50/50 flushed values retained, two overwrites lost", flush=True
        )
        api("POST", "/faults", dict(cache, imageId=disks[0]["imageId"]), 409)
        api("POST", "/faults", cache)
        api("POST", "/faults", cache, 409)
        original = images / image
        moved = images / "held.raw"
        original.rename(moved)
        original.write_bytes(b"replacement")
        try:
            api("POST", "/cleanup", expected=409)
            assert original.read_bytes() == b"replacement"
            assert name in virsh("list", "--name").splitlines()
        finally:
            moved.replace(original)
        virsh("destroy", name)
        xml = virsh("dumpxml", name)
        replacement = ET.fromstring(xml)
        replacement.remove(replacement.find("uuid"))
        virsh("undefine", name)
        virsh("define", "/dev/stdin", data=ET.tostring(replacement, encoding="unicode"))
        try:
            api("POST", "/cleanup", expected=409)
            assert virsh("domuuid", name) != ET.fromstring(xml).findtext("uuid")
        finally:
            virsh("undefine", name)
            virsh("define", "/dev/stdin", data=xml)
        assert api("POST", "/cleanup")["state"] == "closed"
        assert (images / "base.raw").read_bytes() == bytes(16 << 20)
        print(
            "Disk and VM replacement rejected; stopped VM cleanup retry and base image OK"
        )
    finally:
        try:
            assert api("POST", "/cleanup")["state"] == "closed"
        except Exception:
            if name in virsh("list", "--name").splitlines():
                virsh("destroy", name)
            api("POST", "/cleanup")
            raise
        finally:
            proc.terminate()
            proc.wait()


if __name__ == "__main__":
    virsh(
        "net-create",
        "/dev/stdin",
        data=f"<network><name>{name}</name><forward mode='bridge'/><bridge name='qtrtest'/></network>",
    )
    try:
        with tempfile.TemporaryDirectory(dir=Path.cwd(), prefix=".block-") as tmp:
            run(Path(tmp))
    finally:
        virsh("net-destroy", name)
