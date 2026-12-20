"""Hold a fresh, unbridged TAP until the parent closes stdin."""

import fcntl
import socket
import struct
import subprocess
import sys

tap, handle = sys.argv[1:]
with open("/dev/net/tun", "r+b", buffering=0) as device:
    # Linux TUNSETIFF, IFF_TUN_EXCL | IFF_NO_PI | IFF_TAP. Never attach to
    # an existing device, even if another domain reused the name first.
    request = struct.pack("16sH22x", tap.encode(), 0x8000 | 0x1000 | 0x0002)
    fcntl.ioctl(device, 0x400454CA, request)
    subprocess.run(
        [
            "tc",
            "qdisc",
            "add",
            "dev",
            tap,
            "root",
            "handle",
            handle,
            "netem",
            "delay",
            "7ms",
        ],
        check=True,
        timeout=5,
    )
    print(socket.if_nametoindex(tap), flush=True)
    sys.stdin.read()
