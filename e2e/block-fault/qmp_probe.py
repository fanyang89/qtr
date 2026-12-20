"""Check live blkdebug graph changes on a disposable raw slice."""

import json
import subprocess
import tempfile


def probe():
    with tempfile.NamedTemporaryFile() as disk:
        disk.truncate(1048576)
        raw = dict(driver="raw", file="base", offset=0, size=1048576)
        raw["node-name"] = "disk"
        commands = []

        def send(name, **args):
            commands.append(json.dumps(dict(execute=name, arguments=args)))

        send("qmp_capabilities")
        for op in ["read", "write", "flush"]:
            for errno in [0, 5]:
                rule = dict(event="none", iotype=op, errno=errno)
                if not errno:
                    rule["delay-ns"] = 100000000
                debug = {"driver": "blkdebug", "node-name": "debug", "image": "base"}
                send("blockdev-add", **debug)
                debug["inject-error"] = [rule]
                send("blockdev-reopen", options=[debug])
                send("blockdev-del", **{"node-name": "debug"})
                send("blockdev-add", **debug)
                send("blockdev-reopen", options=[dict(raw, file="debug")])
                for io in ["write 0 512", "read 0 512", "flush"]:
                    send(
                        "human-monitor-command",
                        **{"command-line": f'qemu-io disk "{io}"'},
                    )
                send("blockdev-reopen", options=[raw])
                send("blockdev-del", **{"node-name": "debug"})
        send("quit")
        result = subprocess.run(
            [
                "qemu-system-x86_64",
                "-machine",
                "none",
                "-nodefaults",
                "-display",
                "none",
                "-qmp",
                "stdio",
                "-blockdev",
                f"file,node-name=base,filename={disk.name}",
                "-blockdev",
                json.dumps(raw),
            ],
            input="\n".join(commands) + "\n",
            capture_output=True,
            text=True,
            check=True,
            timeout=15,
        )
        print(result.stdout, result.stderr)
        for op in ("read", "write"):
            assert f"{op} failed: Input/output error" in result.stdout
        assert "Cannot change the option 'inject-error" in result.stdout


if __name__ == "__main__":
    probe()
