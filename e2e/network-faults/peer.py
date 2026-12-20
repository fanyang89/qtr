"""Disposable guest probe: echo datagrams and record one-way delivery."""

import selectors
import socket

events = selectors.DefaultSelector()
tcp = socket.socket(socket.AF_INET6)
tcp.bind(("::", 31000))
tcp.listen()
events.register(tcp, selectors.EVENT_READ)
for port in (31000, 31001):
    udp = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    udp.bind(("::", port))
    events.register(udp, selectors.EVENT_READ)

with open("received", "w", buffering=1) as log:
    while True:
        for key, _ in events.select():
            if key.fileobj is tcp:
                conn, _ = tcp.accept()
                conn.close()
                continue
            packet, sender = key.fileobj.recvfrom(1500)
            if packet.startswith(b"mark:"):
                print(packet.hex(), file=log)
            key.fileobj.sendto(packet, sender)
