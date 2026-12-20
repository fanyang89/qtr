"""Real managed-run database experiments. Run only on an isolated KVM host."""

import argparse
import importlib.util
import ipaddress
import itertools
import json
import os
import secrets
import shlex
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.error
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "network", ROOT / "e2e/network-faults/run.py"
)
network = importlib.util.module_from_spec(spec)
spec.loader.exec_module(network)
check, until = network.check, network.until
BLOCK = {"writeLatency": 200, "writeEio": None, "flushStall": 500}


def cached(relative):
    check(not relative.startswith("/") and ".." not in relative.split("/"), relative)
    path = ROOT / ".tmp/noble" / relative
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        mirror = os.environ.get(
            "QTR_UBUNTU_MIRROR", "https://mirrors.aliyun.com/ubuntu"
        )
        tmp = path.with_suffix(f".{os.getpid()}.part")
        subprocess.run(
            [
                "curl",
                "-fsSL",
                "--max-time",
                "60",
                "--retry",
                "1",
                mirror + "/" + relative,
                "-o",
                tmp,
            ],
            check=True,
        )
        tmp.replace(path)
    return path


def peer_ip(suffix, index):
    # MySQL matches numeric host grants against the canonical address string.
    return str(
        ipaddress.IPv6Address(f"fd{suffix[:2]}:{suffix[2:6]}:{suffix[6:]}:1::{index}")
    )


def verify_bundle(out, nodes):
    def read(name):
        return json.loads((out / name).read_text())

    run = read("run.json")
    manifest = read("manifest.json")
    check(run["state"] == "closed" and run["id"] == out.name, run["state"])
    check(not manifest["partial"], manifest["issues"])
    check(
        {vm["name"] for vm in read("topology.json")} == set(nodes),
        "incomplete topology",
    )
    for node in nodes:
        check((out / "serial" / (node + ".log")).stat().st_size > 0, node)
    events = [
        json.loads(line) for line in (out / "events.jsonl").read_text().splitlines()
    ]
    check(
        events and all(a["seq"] < b["seq"] for a, b in itertools.pairwise(events)),
        "event order",
    )
    faults = read("faults.json")
    check(len(faults) == 1 and faults[0]["state"] == "healed", "missing healed fault")
    samples = [
        json.loads(line)
        for line in (out / "observations.jsonl").read_text().splitlines()
    ]
    states = [
        s["detail"]["activeOnHost"] for s in samples if s["subject"] == faults[0]["id"]
    ]
    check(True in states and states[-1] is False, "missing host observations")


class Experiment(network.Lab):
    def __init__(self, work, artifacts):
        self.collection_errors = []
        super().__init__(work, artifacts)

    def record(self, stage, **data):
        # A full evidence volume must not interrupt resource cleanup.
        try:
            super().record(stage, **data)
        except OSError as error:
            self.collection_errors.append(error)

    def server_prefix(self):
        # virtlogd produces root-only serial logs on system libvirt.
        mode = "sys_ptrace" if self.case in BLOCK else "net_admin"
        return network.ADMIN[:-2] + [
            f"--inh-caps=+{mode},+dac_read_search",
            f"--ambient-caps=+{mode},+dac_read_search",
        ]

    def extra_disks(self, run, node):
        if self.case not in BLOCK:
            return []
        base = self.fixture.images / "blank.raw"
        if not base.exists():
            with base.open("xb") as f:
                f.truncate(512 << 20)
            self.fixture.resources.append(("images", base.name))
        image = node + "-wal.raw"
        self.api(
            "POST",
            f"/runs/{run}/resources",
            {
                "kind": "imageClone",
                "sourceImageId": base.name,
                "request": {"id": image},
            },
        )
        return [
            {
                "imageId": image,
                "format": "raw",
                "bus": "virtio-blk",
                "blockFaults": True,
            }
        ]

    def prepare_peer(self, node):
        # Keep DHCPv4 for host management. Some hosts filter bridged IPv4.
        suffix = self.prefix[3:]
        ip = peer_ip(suffix, list(self.address).index(node) + 1)
        self.remote(
            node,
            f"""nic=$(ip -o -4 route show default | awk 'NR==1 {{print $5}}')
sudo ip -6 addr add {ip}/64 dev "$nic" nodad""",
        )
        self.peer[node] = ip
        self.record("peer", vm=node, address=ip)

    def remote(self, node, script, timeout=30, stdin=None):
        try:
            return subprocess.run(
                self.fixture.ssh_options
                + ["qtr@" + self.address[node], "set -eu\n" + script],
                timeout=timeout,
                input=stdin,
                text=True,
                check=True,
                capture_output=True,
            ).stdout.strip()
        except subprocess.CalledProcessError as error:
            raise RuntimeError(f"{node}: {error.stderr[-500:]}") from None

    def install(self, node):
        packages = (
            "mysql-server-core-8.0 mysql-client-core-8.0 libevent-core-2.1-7t64/noble"
            if self.case == "mysql"
            else "etcd-server etcd-client"
        )

        def transfer(files):
            for f in files:
                cached(f)
            with subprocess.Popen(
                ["tar", "-C", ROOT / ".tmp/noble", "-cf", "-", *files],
                stdout=subprocess.PIPE,
            ) as tar:
                subprocess.run(
                    self.fixture.ssh_options
                    + [
                        "qtr@" + self.address[node],
                        "mkdir -p /tmp/repo && tar -C /tmp/repo -xf -",
                    ],
                    stdin=tar.stdout,
                    timeout=60,
                    check=True,
                )
                check(tar.wait() == 0, "tar failed")

        transfer(
            [
                "dists/noble/" + p
                for p in [
                    "InRelease",
                    "main/binary-amd64/Packages.xz",
                    "universe/binary-amd64/Packages.xz",
                ]
            ]
        )
        script = f"""echo 'Dir::Etc::Parts "-";' | sudo tee /root/lab-apt.conf >/dev/null
echo 'deb [by-hash=no] file:/tmp/repo noble main universe' | sudo tee /etc/apt/sources.list.d/lab.list >/dev/null
sudo mv /etc/apt/sources.list.d/ubuntu.sources /root/
sudo env APT_CONFIG=/root/lab-apt.conf apt-get -o Acquire::Languages=none -o APT::Update::Error-Mode=any update
sudo apt-get -y --allow-downgrades --no-install-recommends --print-uris install {packages} || {{ sudo apt-get -s install {packages} >&2; exit 1; }}
"""
        listing = self.remote(node, script, 90)
        files = [
            shlex.split(line)[0].removeprefix("file:/tmp/repo/")
            for line in listing.splitlines()
            if line.startswith("'file:")
        ]
        check(files, listing[-400:])
        transfer(files)
        script = f"sudo env DEBIAN_FRONTEND=noninteractive apt-get -y --allow-downgrades --no-install-recommends install {packages}\n"
        version = self.remote(
            node,
            script + ("mysql --version" if self.case == "mysql" else "etcd --version"),
            240,
        )
        self.record("installed", vm=node, version=version.splitlines()[-4:])

    def collect(self):
        subprocess.run(
            [
                ROOT / "target/debug/qtr",
                "run",
                "collect",
                self.prefix,
                "--api-url",
                "http://" + self.listen,
                "--output",
                self.artifacts,
            ],
            check=True,
            timeout=45,
        )

    def capture(self, *, reopen=False):
        try:
            if reopen:
                self.restart()
            self.collect()
        except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as error:
            self.collection_errors.append(error)

    def close(self, run):
        self.capture()
        try:
            super().close(run)
        except OSError as error:
            self.record("cleanup-retry", run=run, error=str(error))
            self.restart()
            super().close(run)
        self.closed = True
        self.capture(reopen=True)

    def finalize(self, verdict):
        try:
            self.finish()
        except Exception as error:
            if self.collection_errors:
                raise ExceptionGroup(
                    "cleanup and evidence failed", [error, *self.collection_errors]
                ) from None
            raise
        verdict["clean"] = self.closed
        shutil.rmtree(self.work)
        if self.collection_errors:
            verdict["error"] = "collection failed"
            raise ExceptionGroup("evidence collection failed", self.collection_errors)

    def partition(self, source, targets, port):
        route = self.inject(
            "networkPartition",
            **{
                "from": [source],
                "to": targets,
                "direction": "both",
                "protocol": "tcp",
                "ports": [port],
            },
        )
        self.observe(route, True)
        self.restart()
        self.observed = self.observe(route, True)["droppedPackets"] > 0
        return route

    def ctl(self, node, cmd):
        return self.remote(node, "ETCDCTL_API=3 etcdctl --command-timeout=3s " + cmd)

    def mysql(self):
        def sql(node, statement):
            return self.remote(
                node,
                "mysql --no-defaults -uroot -S /home/qtr/db.sock -B"
                + ("" if statement.startswith("SHOW") else "N"),
                130,
                stdin=statement + "\n",
            )

        for i, node in enumerate(self.address, 1):
            config = f"""[mysqld]
server-id={i}
bind-address={self.peer[node]}
gtid-mode=ON
enforce-gtid-consistency=ON
log-bin=mysql-bin
datadir=/home/qtr/data
socket=/home/qtr/db.sock
pid-file=/home/qtr/db.pid
log-error=/home/qtr/db.log
mysqlx=OFF
secure-file-priv=NULL
skip-name-resolve
"""
            self.remote(
                node,
                f"""echo {shlex.quote(config)} > lab.cnf
mkdir -m700 data
/usr/sbin/mysqld --defaults-file=/home/qtr/lab.cnf --initialize-insecure || {{ tail db.log >&2; exit 1; }}
/usr/sbin/mysqld --defaults-file=/home/qtr/lab.cnf --daemonize || {{ tail db.log >&2; exit 1; }}""",
                60,
            )
            check(sql(node, "SELECT @@gtid_mode") == "ON", "GTID disabled")
        password = secrets.token_hex(16)
        account = f"'replica'@'{self.peer[self.b]}'"
        sql(
            self.a,
            f"CREATE USER {account} IDENTIFIED BY '{password}'; GRANT REPLICATION SLAVE ON *.* TO {account}; CREATE DATABASE lab; CREATE TABLE lab.t(id INT PRIMARY KEY); INSERT INTO lab.t VALUES(0)",
        )
        sql(
            self.b,
            f"CHANGE REPLICATION SOURCE TO SOURCE_HOST='{self.peer[self.a]}',SOURCE_USER='replica',SOURCE_PASSWORD='{password}',SOURCE_AUTO_POSITION=1,SOURCE_CONNECT_RETRY=1,GET_SOURCE_PUBLIC_KEY=1; START REPLICA",
        )

        def gtid(node):
            return sql(node, "SELECT @@GLOBAL.gtid_executed")

        def catchup():
            target = gtid(self.a)
            result = sql(self.b, f"SELECT WAIT_FOR_EXECUTED_GTID_SET('{target}',110)")
            state = sql(self.b, "SHOW REPLICA STATUS\\G")
            self.record(
                "replication",
                threads=[
                    line.strip()
                    for line in state.splitlines()
                    if line.strip().startswith(
                        (
                            "Replica_IO_Running:",
                            "Replica_SQL_Running:",
                            "Last_IO_Errno:",
                            "Last_SQL_Errno:",
                        )
                    )
                ],
            )
            check(result == "0", "replica timeout")
            for text in (
                "Replica_IO_Running: Yes",
                "Replica_SQL_Running: Yes",
                "Last_IO_Errno: 0",
                "Last_SQL_Errno: 0",
                "Auto_Position: 1",
            ):
                check(text in state, text)
            self.record("caught-up", target=target, replica=gtid(self.b))

        catchup()
        check(sql(self.b, "SELECT id FROM lab.t") == "0", "baseline")
        route = self.partition(self.a, [self.b], 3306)
        end = time.monotonic() + 30
        count = 0
        while time.monotonic() < end:
            count += 1
            sql(self.a, f"INSERT INTO lab.t VALUES({count})")
            self.record("ack", id=count)
            time.sleep(0.4)
        primary, replica = gtid(self.a), gtid(self.b)
        self.record("lag", primary=primary, replica=replica)
        self.observed = (
            self.observe(route, True)["droppedPackets"] > 0
            and sql(self.b, f"SELECT GTID_SUBSET('{primary}',@@GLOBAL.gtid_executed)")
            == "0"
            and sql(self.b, "SELECT MAX(id) FROM lab.t") == "0"
        )
        check(self.observed, "missing GTID lag or drops")
        self.heal(route)
        begin = time.monotonic()
        catchup()
        for node in self.address:
            check(
                sql(node, "SELECT id FROM lab.t ORDER BY id").splitlines()
                == list(map(str, range(count + 1))),
                node,
            )
        elapsed = time.monotonic() - begin
        self.record("converged", seconds=elapsed, confirmed=count)
        check(elapsed <= 120, "catch-up deadline")

    def probe(self, node):
        script = """import os,time,errno
fd=os.open('/wal/probe',os.O_RDWR)
start=time.monotonic()
try:
    os.pwrite(fd,os.urandom(4096),0)
    os.fsync(fd)
    print(time.monotonic()-start)
except OSError as e:
    if e.errno!=errno.EIO: raise
    print('EIO')
"""
        result = self.remote(node, "sudo python3 -c " + shlex.quote(script))
        self.record("wal-probe", node=node, result=result)
        return result

    def block(self, node, primary, write):
        before = float(self.probe(node))
        ms = BLOCK[self.case]
        args = {"delayMs": ms} if ms else {}
        route = self.inject(
            "block", vm=node, imageId=node + "-wal.raw", mode=self.case, **args
        )
        self.observe(route, True)
        self.restart()
        self.observe(route, True)
        measured = self.probe(node)
        self.observed = (
            measured == "EIO"
            if not ms
            else float(measured) >= ms / 1000 * 0.9 and before < ms / 2000
        )
        check(self.observed, "WAL device effect missing")
        end = time.monotonic() + 15
        confirmed = 0
        while time.monotonic() < end:
            write(primary)
            confirmed += 1
            time.sleep(0.4)
        check(confirmed > 0, "no confirmed write during WAL fault")
        self.record("wal-progress", confirmed=confirmed)
        self.observe(route, True)
        self.heal(route)
        begin = time.monotonic()
        if not ms:
            self.remote(
                node,
                """sudo systemctl stop raft
sudo umount /wal
sudo e2fsck -p -f /dev/vdb || test $? = 1
sudo mount /dev/vdb /wal
sudo systemctl start raft""",
                60,
            )
            self.record("wal-remounted", node=node)
        check(float(self.probe(node)) < 0.1, "WAL did not recover")
        return begin

    def raft(self):
        cluster = ",".join(f"{n}=http://[{ip}]:2380" for n, ip in self.peer.items())
        for n, ip in self.peer.items():
            wal = ""
            if self.case in BLOCK:
                self.remote(
                    n,
                    """test "$(sudo blockdev --getsize64 /dev/vdb)" = 536870912
sudo mkfs.ext4 -q -E lazy_itable_init=0,lazy_journal_init=0 /dev/vdb
sudo mkdir /wal
sudo mount /dev/vdb /wal
sudo dd if=/dev/zero of=/wal/probe bs=4096 count=1 conv=fsync""",
                )
                wal = "--wal-dir=/wal/etcd"
            unit = f"""[Service]
ExecStart=/usr/bin/etcd --name={n} --data-dir=/var/lib/raft {wal} \
 --listen-peer-urls=http://[{ip}]:2380 --initial-advertise-peer-urls=http://[{ip}]:2380 \
 --listen-client-urls=http://127.0.0.1:2379 --advertise-client-urls=http://127.0.0.1:2379 \
 --initial-cluster={cluster}
"""
            self.remote(
                n,
                f"""sudo systemctl disable --now etcd
echo {shlex.quote(unit)} | sudo tee /run/systemd/system/raft.service >/dev/null
sudo systemctl daemon-reload
sudo systemctl start raft""",
            )

        def status(n):
            return json.loads(self.ctl(n, "endpoint status -w json"))[0]["Status"]

        def leader(nodes):
            try:
                states = {n: status(n) for n in nodes}
                ids = {s.get("leader", 0) for s in states.values()}
                if len(ids) == 1 and 0 not in ids:
                    return next(
                        (
                            n
                            for n, s in states.items()
                            if s["header"]["member_id"] in ids
                        ),
                        None,
                    )
            except RuntimeError:
                return None

        primary = until(lambda: leader(self.address))
        peers = [n for n in self.address if n != primary]
        self.record("leader", node=primary)
        expected = {}

        def write(n):
            key = f"lab/{len(expected):04}"
            start = time.monotonic()
            check(self.ctl(n, f"put {key} {key}") == "OK", key)
            self.record("ack", node=n, key=key, seconds=time.monotonic() - start)
            expected[key] = key

        write(primary)
        if self.case in BLOCK:
            begin = self.block(peers[0], primary, write)
        else:
            begin = self.isolate(primary, peers, leader, write, expected)
        self.recover(leader, expected, begin)

    def isolate(self, primary, peers, leader, write, expected):
        route = self.partition(primary, peers, 2380)
        end = time.monotonic() + 15
        new = until(lambda: leader(peers), 10)
        self.record("election", node=new)
        try:
            self.ctl(primary, "put lab/minority uncertain")
        except RuntimeError as error:
            check("deadline exceeded" in str(error), str(error))
            self.record("unknown", key="lab/minority")
        else:
            raise AssertionError("minority acknowledged a write")
        while time.monotonic() < end:
            write(new)
            time.sleep(0.3)
        check(len(expected) > 1, "majority made no progress")
        check(self.observe(route, True)["droppedPackets"] > 0, "no packet drops")
        self.observed = True
        self.heal(route)
        return time.monotonic()

    def recover(self, leader, expected, begin):
        def converged():
            try:
                if not leader(self.address):
                    return False
                for n in self.address:
                    rows = self.ctl(n, "get lab/ --prefix --consistency=s").splitlines()
                    if dict(zip(rows[::2], rows[1::2], strict=True)) != expected:
                        return False
                return True
            except RuntimeError:
                return False

        deadline = 120 if self.case in BLOCK else 60
        until(converged, deadline)
        check(time.monotonic() - begin <= deadline, "recovery deadline")
        self.record(
            "converged", seconds=time.monotonic() - begin, confirmed=len(expected)
        )


def trial(case):
    image = network.cloud.verified_image(ROOT / ".tmp/cloud-images")
    artifacts = ROOT / ".tmp/distributed" / secrets.token_hex(6)
    artifacts.mkdir(parents=True, mode=0o700)
    work = Path(tempfile.mkdtemp(prefix="qtr-db-", dir=os.environ.get("QTR_NET_TMP")))
    work.chmod(0o711)
    lab = Experiment(work, artifacts)
    lab.case = case
    lab.observed = lab.closed = False
    nodes = [lab.a, lab.b] if case == "mysql" else [lab.a, lab.b, lab.c]
    out = artifacts / lab.prefix
    out.mkdir(mode=0o700)
    print("Evidence:", out, flush=True)
    verdict = {"case": case, "runId": lab.prefix, "status": "BLOCKED", "clean": False}

    def interrupt(*_):
        raise SystemExit(143)

    signal.signal(signal.SIGTERM, interrupt)
    try:
        lab.provision(
            image,
            groups=[(lab.prefix, nodes)],
            user_options={"sudo": "ALL=(ALL) NOPASSWD:ALL"},
            memory=2048,
        )
        # Keep subprocesses in the signal-handling thread. SIGTERM must
        # interrupt installation immediately, without waiting for pool shutdown.
        for node in nodes:
            lab.install(node)
        verdict["status"] = "INCONCLUSIVE"
        if case == "mysql":
            lab.mysql()
        else:
            lab.raft()
        check(lab.observed, "unobserved fault")
    except BaseException as error:
        if lab.observed:
            verdict["status"] = "FAIL"
        verdict["error"] = type(error).__name__
        if isinstance(error, urllib.error.HTTPError):
            print(error.read().decode(), flush=True)
        raise
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        try:
            lab.finalize(verdict)
            if "error" not in verdict:
                verify_bundle(out, nodes)
                verdict["status"] = "PASS"
        finally:
            (out / "workload").mkdir(exist_ok=True)
            with (
                (artifacts / "results.jsonl").open() as src,
                (out / "workload/history.jsonl").open("w") as dest,
            ):
                for line in src:
                    item = json.loads(line)
                    if item["stage"] == "setup":
                        continue
                    if item["stage"] == "converged":
                        verdict.update(
                            recoverySeconds=item["seconds"], confirmed=item["confirmed"]
                        )
                    print(line, end="", file=dest)
            verdict["observed"] = lab.observed
            (out / "verdict.json").write_text(json.dumps(verdict, indent=2))
            print(verdict, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("cases", nargs="+", choices=["raft", "mysql", *BLOCK])
    for case in parser.parse_args().cases:
        trial(case)
