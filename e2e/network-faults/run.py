"""Real KVM tests for managed network faults; never attach to an existing server."""

import importlib.util
import itertools
import json
import os
import secrets
import select
import shlex
import shutil
import signal
import socket
import statistics
import subprocess
import tempfile
import time
import urllib.error
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("cloud", ROOT / "e2e/cloud-vm/run.py")
cloud = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(cloud)
command = cloud.command
VIRSH = ["virsh", "-c", "qemu:///system"]
ADMIN = [
    "sudo",
    "-n",
    "setpriv",
    f"--reuid={os.getuid()}",
    f"--regid={os.getgid()}",
    "--init-groups",
    "--inh-caps=+net_admin",
    "--ambient-caps=+net_admin",
]


def check(condition, detail):
    if not condition:
        raise AssertionError(detail)


def until(probe, timeout=30):
    deadline = time.monotonic() + timeout
    while True:
        try:
            value = probe()
            if value:
                return value
            last = value
        except (OSError, subprocess.SubprocessError) as error:
            last = error
        if time.monotonic() >= deadline:
            raise TimeoutError(f"{probe}: {last}")
        time.sleep(1)


def tables():
    return {
        line
        for line in command(ADMIN + ["nft", "list", "tables"]).splitlines()
        if line.startswith("table bridge qtr_flt_")
    }


def roots(tap):
    entries = json.loads(command(["tc", "-j", "qdisc", "show", "dev", tap]))
    return [(e["kind"], e["handle"]) for e in entries if e.get("root")]


def netem_handles(tap):
    return [handle for kind, handle in roots(tap) if kind == "netem"]


def measure(address, count=200):
    """Time an echo train. Drain replies while sending to avoid receive-buffer loss."""
    sent, received, rtts = [], [], []
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.connect((address, 31000))
        start = time.monotonic()
        while len(received) < count:
            now = time.monotonic()
            if len(sent) < count and now >= start + len(sent) * 0.003:
                sock.send(len(sent).to_bytes(4, "big") + bytes(996))
                sent.append(now)
            deadline = (
                start + len(sent) * 0.003 if len(sent) < count else sent[-1] + 1.8
            )
            if len(sent) == count and now >= deadline:
                break
            if select.select([sock], [], [], max(0, deadline - now))[0]:
                seq = int.from_bytes(sock.recv(1500)[:4], "big")
                received.append(seq)
                rtts.append(1000 * (time.monotonic() - sent[seq]))
    check(received, "no echo replies")
    return {
        "medianMs": round(statistics.median(rtts), 2),
        "stddevMs": round(statistics.pstdev(rtts), 2),
        "loss": count - len(received),
        "inversions": sum(x > y for x, y in itertools.pairwise(received)),
        "kbit": round(8 * len(received) / (time.monotonic() - start)),
    }


class Lab:
    def __init__(self, work, artifacts):
        self.work = work
        self.artifacts = artifacts
        self.server = None
        self.runs = []
        self.address = {}
        self.peer = {}
        self.taps = {}
        self.prefix = "nf-" + secrets.token_hex(5)
        self.a, self.b, self.c = [self.prefix + suffix for suffix in ("-a", "-b", "-c")]
        self.other = self.prefix + "-other"
        self.initial_tables = tables()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.listen = f"127.0.0.1:{sock.getsockname()[1]}"
        os.environ["QTR_API_URL"] = f"http://{self.listen}/api/v1"
        os.environ.pop("QTR_API_TOKEN", None)
        self.token = work / "token"
        self.token.touch(mode=0o600, exist_ok=False)
        self.token.write_text(secrets.token_hex(32))
        os.environ["QTR_API_TOKEN_FILE"] = str(self.token)
        for name in ("image", "media", "log"):
            folder = work / name
            folder.mkdir(mode=0o711)
            os.environ[f"QTR_{name.upper()}_ROOT"] = str(folder)
        self.fixture = cloud.CloudTest(work, artifacts)
        # libvirt can transfer ownership of a shared backing file to qemu.
        command(["setfacl", "-m", f"d:u:{os.getuid()}:rX", self.fixture.images])
        self.api = self.fixture.api
        self.bin = work / "bin"
        self.bin.mkdir(mode=0o700)
        if not shutil.which("genisoimage"):
            check(shutil.which("mkisofs"), "need genisoimage or mkisofs")
            (self.bin / "genisoimage").write_text('#!/bin/sh\nexec mkisofs "$@"\n')
            (self.bin / "genisoimage").chmod(0o700)
        self.record(
            "setup",
            work=str(work),
            runs=[self.prefix, self.other],
            base=self.fixture.base,
        )

    def record(self, stage, **data):
        line = json.dumps(dict(time=time.time(), stage=stage, **data))
        print(line, flush=True)
        with (self.artifacts / "results.jsonl").open("a") as stream:
            print(line, file=stream)

    def stop(self):
        if self.server and self.server.poll() is None:
            self.server.terminate()
            self.server.wait(timeout=15)

    def server_prefix(self):
        return ADMIN

    def restart(self, admin=True):
        self.stop()
        args = (self.server_prefix() if admin else []) + [
            "env",
            f"PATH={self.bin}:/usr/sbin:/usr/bin:/sbin:/bin",
            str(ROOT / "target/debug/qtr"),
            "web",
            "--listen",
            self.listen,
            "--api-token-file",
            str(self.token),
            "--state-dir",
            str(self.work / "state"),
            "--image-root",
            str(self.fixture.images),
            "--media-root",
            str(self.fixture.media),
            "--log-root",
            str(self.fixture.logs),
        ]
        with (self.artifacts / "server.log").open("a") as log:
            self.server = subprocess.Popen(
                args, stdout=log, stderr=log, start_new_session=True
            )
        self.admin = admin
        until(lambda: self.api("GET", "/runs") is not None, 10)
        self.record("server", admin=admin, pid=self.server.pid)

    def extra_disks(self, run, node):
        return []

    def provision(self, image, *, groups=None, user_options=None, memory=1024):
        self.restart()
        f = self.fixture
        command(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(f.key)])
        f.create(("images", f.base), "PUT", f"/images/{f.base}", image=image)
        check(cloud.digest(f.images / f.base) == cloud.IMAGE_SHA256, "import checksum")
        data = "#cloud-config\n" + json.dumps(
            {
                "users": [
                    {
                        "name": "qtr",
                        **(user_options or {}),
                        "shell": "/bin/bash",
                        "lock_passwd": True,
                        "ssh_authorized_keys": [
                            f.key.with_suffix(".pub").read_text().strip()
                        ],
                    }
                ],
                "ssh_pwauth": False,
            }
        )
        for run, nodes in groups or [
            (self.prefix, (self.a, self.b)),
            (self.other, (self.c,)),
        ]:
            self.runs.append(run)
            self.api("PUT", f"/runs/{run}")
            for node in nodes:
                disk, seed = node + ".qcow2", node + ".iso"
                route = f"/runs/{run}/resources"
                self.api(
                    "POST",
                    route,
                    {
                        "kind": "imageClone",
                        "sourceImageId": f.base,
                        "request": {"id": disk},
                    },
                )
                self.api(
                    "POST",
                    route,
                    {
                        "kind": "cloudInit",
                        "request": {
                            "id": seed,
                            "instanceId": node,
                            "localHostname": node,
                            "userData": data,
                        },
                    },
                )
                self.api(
                    "POST",
                    route,
                    {
                        "kind": "vm",
                        "request": {
                            "name": node,
                            "resources": {"vcpus": 1, "memoryMib": memory},
                            "disks": [
                                {
                                    "imageId": disk,
                                    "format": "qcow2",
                                    "bus": "virtio-blk",
                                },
                                *self.extra_disks(run, node),
                            ],
                            "networkId": "default",
                            "cdroms": [{"id": "cloud-init", "mediaId": seed}],
                            "console": {"graphics": "none", "serialLog": True},
                        },
                    },
                )
                self.start(node)
        for node in self.address:
            self.ready(node)

    def start(self, node):
        self.api("POST", f"/vms/{node}/start")
        xml = ET.fromstring(command(VIRSH + ["dumpxml", node]))
        check(xml.get("type") == "kvm", "KVM required")
        tap = xml.find("devices/interface/target").get("dev")
        self.taps[node] = (tap, socket.if_nametoindex(tap))
        self.address[node] = None
        self.record("started", vm=node, tap=self.taps[node], type=xml.get("type"))

    def ssh(self, node, script):
        self.fixture.address = self.address[node]
        return self.fixture.ssh(script)

    def ready(self, node):
        def login():
            leases = command(VIRSH + ["domifaddr", node, "--source", "lease"])
            for row in leases.splitlines():
                if "ipv4" in row:
                    self.address[node] = row.split()[-1].split("/")[0]
                    return self.ssh(node, "cat /proc/sys/kernel/random/boot_id")

        try:
            boot = until(login, 90)
        except TimeoutError as error:
            self.record(
                "login-timeout",
                vm=node,
                reason=str(error),
                leases=command(VIRSH + ["domifaddr", node]),
            )
            raise
        self.record("ready", vm=node, ip=self.address[node], boot=boot)
        self.prepare_peer(node)
        return boot

    def prepare_peer(self, node):
        nic = json.loads(self.ssh(node, "ip -j -6 addr show scope link"))[0]
        self.peer[node] = (nic["ifname"], nic["addr_info"][0]["local"])
        source = Path(__file__).with_name("peer.py").read_text()
        self.ssh(
            node,
            f"rm -f received\nnohup python3 -c {shlex.quote(source)} >peer.log 2>&1 </dev/null &",
        )
        until(lambda: self.ssh(node, "test -f received && echo ready"), 10)

    def inject(self, kind, run=None, **args):
        route = f"/runs/{run or self.prefix}/faults"
        fault = self.api("POST", route, {"kind": kind, **args})
        check(fault["state"] == "active", fault)
        self.record("inject", kind=kind, id=fault["id"], args=args)
        return route + "/" + fault["id"]

    def observe(self, route, active):
        obs = self.api("GET", route + "/observe")
        self.record("observe", **obs)
        check(obs["activeOnHost"] is active, obs)
        return obs["counters"]

    def heal(self, route):
        for _ in range(2):
            check(self.api("POST", route + "/heal")["state"] == "healed", route)
        self.observe(route, False)

    def reachable(self, node):
        try:
            with socket.create_connection((self.address[node], 22), timeout=1) as conn:
                return conn.recv(100).startswith(b"SSH-")
        except OSError:
            return False

    def traffic(self, stage, expected):
        # A reply would also traverse the partition. Inspect delivery at each
        # receiver over the independent host SSH path instead.
        results = []
        for src, dst in [(self.a, self.b), (self.b, self.a)]:
            marker = "mark:" + secrets.token_hex(8)
            probe = f"""
import socket
host = {self.peer[dst][1]!r}
scope = socket.if_nametoindex({self.peer[src][0]!r})
for port in (31000, 31001):
    with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as s:
        for _ in range(3):
            s.sendto(('{marker}' + str(port)).encode(), (host, port, 0, scope))
for port in (31000, 22):
    with socket.socket(socket.AF_INET6) as s:
        s.settimeout(0.6)
        print(int(s.connect_ex((host, port, 0, scope)) == 0))
"""
            tcp = self.ssh(src, "python3 -c " + shlex.quote(probe)).splitlines()
            delivered = self.ssh(dst, "cat received").splitlines()
            udp = [
                int((marker + str(p)).encode().hex() in delivered)
                for p in (31000, 31001)
            ]
            results.append("".join(map(str, udp + tcp)))
        self.record(stage, forward=results[0], reverse=results[1], management=True)
        check(results == expected, (stage, results, expected))

    def partition(self, **options):
        return self.inject(
            "networkPartition", **{"from": [self.a], "to": [self.b]}, **options
        )

    def partitions(self):
        healthy = ["1111", "1111"]
        self.traffic("partition-before", healthy)
        for direction, protocol, expected in [
            ("oneWay", "udp", ["0111", "1111"]),
            ("both", "udp", ["0111", "0111"]),
            ("both", "tcp", ["1101", "1101"]),
        ]:
            fault = self.partition(
                direction=direction, protocol=protocol, ports=[31000]
            )
            self.traffic(direction + "-" + protocol, expected)
            check(self.observe(fault, True)["droppedPackets"] > 0, fault)
            self.heal(fault)
            self.traffic("partition-after", healthy)

    def netem(self):
        def sample(stage):
            result = measure(self.address[self.a])
            self.record(stage, **result)
            return result

        def baseline(stage):
            r = sample(stage)
            check(
                r["medianMs"] < 10
                and r["stddevMs"] < 5
                and r["kbit"] > 1800
                and r["loss"] <= 2
                and r["inversions"] <= 2,
                r,
            )

        tap = self.taps[self.a][0]
        original = roots(tap)
        self.record("root-before", roots=original)
        baseline("netem-before")
        for name, spec, matches in [
            ("delay", {"delayMs": 50}, lambda r: 40 < r["medianMs"] < 70),
            (
                "jitter",
                {"delayMs": 50, "jitterMs": 25},
                lambda r: 35 < r["medianMs"] < 65 and r["stddevMs"] > 8,
            ),
            ("loss", {"lossPercent": 30}, lambda r: 30 <= r["loss"] <= 90),
            (
                "reorder",
                {"delayMs": 40, "reorderPercent": 50},
                lambda r: r["inversions"] >= 10,
            ),
            (
                "rate",
                {"rateKbit": 1000},
                lambda r: 700 < r["kbit"] < 1200 and not r["loss"],
            ),
        ]:
            fault = self.inject("networkNetem", vm=self.a, **spec)
            result = sample(name)
            counters = self.observe(fault, True)
            check(counters["sentPackets"] > 0, counters)
            check(matches(result), result)
            self.heal(fault)
            check(roots(tap) == original, roots(tap))
            self.record("root-restored", roots=original)
            baseline(name + "-after")

    def expect_error(self, status, route, data=None):
        try:
            self.api("POST", route, data)
        except urllib.error.HTTPError as error:
            self.record(
                "expected-error",
                route=route,
                status=error.code,
                body=error.read().decode(),
            )
            if error.code == status:
                return
            raise
        raise AssertionError(f"expected {status} from {route}")

    def restart_vm(self):
        old_boot = self.ssh(self.a, "cat /proc/sys/kernel/random/boot_id")
        self.ssh(self.a, "sync")
        tap, index = self.taps[self.a]
        partition = self.partition()
        netem = self.inject("networkNetem", vm=self.a, delayMs=20)
        self.observe(partition, True)
        self.observe(netem, True)
        (handle,) = netem_handles(tap)
        self.api("POST", f"/vms/{self.a}/destroy")
        until(lambda: tap not in dict(socket.if_nameindex()).values())
        self.observe(netem, False)
        self.observe(partition, False)
        with subprocess.Popen(
            ADMIN
            + ["python3", "-I", str(Path(__file__).with_name("reuse.py")), tap, handle],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        ) as holder:
            check(select.select([holder.stdout], [], [], 10)[0], "TAP setup timed out")
            replacement = int(holder.stdout.readline())
            check(index != replacement, "TAP index unchanged")
            self.start(self.a)
            check(self.ready(self.a) != old_boot, "VM did not restart")
            self.observe(partition, False)
            self.observe(netem, False)
            for _ in range(2):
                faults = self.api("POST", f"/runs/{self.prefix}/faults/heal-all")
                check(all(f["state"] == "healed" for f in faults), faults)
            check(netem_handles(tap) == [handle], "replacement qdisc lost")
            self.record(
                "reuse",
                tap=tap,
                original=index,
                replacement=replacement,
                preserved=handle,
            )
        until(lambda: (replacement, tap) not in socket.if_nameindex())
        self.traffic("restart-after", ["1111", "1111"])

    def retry_cleanup(self):
        route = f"/runs/{self.prefix}"
        self.expect_error(400, route + "/faults", {"kind": "networkLink", "vm": self.c})
        tap = self.taps[self.c][0]
        original = roots(tap)
        other = self.inject("networkNetem", run=self.other, vm=self.c, delayMs=30)
        partition = self.partition(direction="both", protocol="udp", ports=[31000])
        self.restart()
        self.traffic("server-restart", ["0111", "0111"])
        self.observe(partition, True)
        self.restart(admin=False)
        self.expect_error(409, route + "/cleanup")
        run = self.api("GET", route)
        check(
            run["state"] == "cleaning" and run["faults"][-1]["state"] == "failed", run
        )
        check(all(r["state"] == "ready" for r in run["resources"]), run)
        self.traffic("cleanup-blocked", ["0111", "0111"])
        self.restart()
        self.close(self.prefix)
        self.observe(other, True)
        sample = measure(self.address[self.c])
        self.record("other-run", **sample)
        check(25 < sample["medianMs"] < 50, sample)
        self.heal(other)
        check(roots(tap) == original, roots(tap))
        self.record("restart-root-restored", roots=original)
        self.close(self.other)

    def exercise(self):
        check(self.reachable(self.a), "baseline SSH")
        self.record("link-before", ssh=True)
        link = self.inject("networkLink", vm=self.a)
        self.observe(link, True)
        check(not self.reachable(self.a), "SSH reachable with link down")
        self.record("link-during", ssh=False)
        self.heal(link)
        until(lambda: self.reachable(self.a))
        self.record("link-after", ssh=True)
        self.netem()
        self.partitions()
        self.restart_vm()
        self.retry_cleanup()

    def close(self, run):
        result = self.api("POST", f"/runs/{run}/cleanup")
        check(result["state"] == "closed", result)
        check(all(r["state"] == "deleted" for r in result["resources"]), result)
        check(all(f["state"] == "healed" for f in result["faults"]), result)
        self.record(
            "closed",
            run=run,
            resources=len(result["resources"]),
            faults=len(result["faults"]),
        )

    def finish(self):
        try:
            if self.runs or self.fixture.resources:
                if not self.admin or self.server.poll() is not None:
                    self.restart()
                errors = []
                for run in self.runs:
                    try:
                        self.close(run)
                    except (OSError, ValueError, AssertionError, KeyError) as error:
                        self.record("cleanup-incomplete", run=run, error=str(error))
                        errors.append(error)
                if errors:
                    raise ExceptionGroup(f"cleanup failed; retain {self.work}", errors)
                self.fixture.cleanup()
                names = command(VIRSH + ["list", "--all", "--name"]).splitlines()
                for node, (tap, index) in self.taps.items():
                    check(node not in names, node)
                    check((index, tap) not in socket.if_nameindex(), tap)
                for root in (self.fixture.images, self.fixture.media):
                    leftovers = [str(p) for p in root.rglob("*") if not p.is_dir()]
                    check(not leftovers, leftovers)
                check(tables() == self.initial_tables, "partition table set changed")
                self.record(
                    "clean", domains=0, taps=0, images=0, seeds=0, extraTables=0
                )
        finally:
            self.stop()


def main():
    check(os.getuid() != 0, "run as an ordinary libvirt user")
    image = cloud.verified_image(ROOT / ".tmp/cloud-images")
    artifacts = ROOT / ".tmp/network-faults" / secrets.token_hex(6)
    artifacts.mkdir(parents=True, mode=0o700)
    print("Artifacts:", artifacts, flush=True)
    work = Path(tempfile.mkdtemp(prefix="qtr-net-", dir=os.environ.get("QTR_NET_TMP")))
    work.chmod(0o711)
    lab = Lab(work, artifacts)

    def interrupted(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, interrupted)
    try:
        lab.provision(image)
        lab.exercise()
    except urllib.error.HTTPError as error:
        print(error.url, error.read().decode(), flush=True)
        raise
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        lab.finish()
        shutil.rmtree(work)
    print("PASS", lab.prefix)


if __name__ == "__main__":
    main()
