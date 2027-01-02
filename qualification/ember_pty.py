"""Linux bench double for an already formed EZSP 13 coordinator. No RF or network."""
import binascii
import collections
import os
import pathlib
import pty
import select
import sys
import tty
from fixture_radio import Peers, incoming

directory = pathlib.Path(sys.argv[1])
master, slave = pty.openpty()
tty.setraw(slave)
(directory / "tty").write_text(os.ttyname(slave))
control = directory / "reports"
os.mkfifo(control, 0o600)
queue = collections.deque()
peers = Peers(directory)
policies = {}
# 0x03 APS unicast message count and 0x2b broadcast table size are read at startup.
radio_config = {0x19: 2, 0x11: 32, 0x03: 128, 0x2b: 30}
tx_power = 0
# Devices that are not on the network: no address, and no answer.
absent = set()
extended = bytes(range(1, 9))
pan = b"\x34\x12"
rx = tx = 0
ready = waiting = online = False
reserved = (0x7e, 0x7d, 0x11, 0x13, 0x18, 0x1a)


def randomized(data):
    mask = 0x42
    result = bytearray()
    for byte in data:
        result.append(byte ^ mask)
        mask = (mask >> 1) ^ (0xb8 if mask & 1 else 0)
    return result


def send(control, data=b""):
    body = bytes([control]) + (randomized(data) if control < 0x80 else data)
    body += binascii.crc_hqx(body, 0xffff).to_bytes(2, "big")
    frame = bytearray()
    for byte in body:
        frame.extend([0x7d, byte ^ 0x20] if byte in reserved else [byte])
    os.write(master, frame + b"\x7e")


def command(request):
    global online, ready, tx_power
    if len(request) == 4 and request[1:3] == b"\0\0":
        queue.append(bytes([request[0], 0x80, 0, 13, 2, 0x40, 0x74]))
        return
    seq, ctl, ver, lo, hi = request[:5]
    assert (ctl, ver) == (0, 1)
    ident = lo | hi << 8
    args = request[5:]
    value = b"\0"
    after = []
    if ident == 0x102:
        value += (16).to_bytes(4,"little") + pan + bytes([0,20,2,1,0,0]) + extended
    elif ident == 0x52:
        value += radio_config[args[0]].to_bytes(2, "little")
    elif ident == 0x53:
        if args[0] in radio_config:
            radio_config[args[0]] = int.from_bytes(args[1:], "little")
    elif ident == 0x99:
        tx_power = args[0]
    elif ident == 0x55:
        policies[args[0]] = args[1]
    elif ident == 0x56:
        value += bytes([policies[args[0]]])
    elif ident == 0x18:
        value = bytes([2 if online else 0])
    elif ident == 0x17:
        online = True
        after.append(bytes([0,0x90,1,0x19,0,0x90]))
    elif ident == 0x28:
        value += bytes([1]) + extended + pan + bytes([tx_power,20,0,0,0,0]) + (1<<20).to_bytes(4,"little")
    elif ident == 0x26:
        value = (0x8877665544332211).to_bytes(8, "little")
    elif ident == 0x27:
        value += bytes([0])
    elif ident == 0x22:
        assert args == bytes([0])
    elif ident == 0x5a:
        value = (100).to_bytes(4,"little")
        ready = True
    elif ident == 0x60:
        known = int.from_bytes(args, "little") >> 16 == 0x112233445566 and args[0] not in absent
        value = args[:2] if known else b"\xff\xff"
    elif ident == 0x36:
        # A network address request: nobody answers for an absent device.
        value += bytes([seq])
    elif ident == 0x34:
        value += bytes([seq])
        after.extend(peers.accept(args))
    elif ident == 0x61:
        value += (0x1122334455660000 + int.from_bytes(args, "little")).to_bytes(8,"little")
    elif ident not in (0x02, 0x53, 0x10):
        raise ValueError(f"Unexpected EZSP command {ident:#x}")
    queue.append(bytes([seq,0x80,1,lo,hi]) + value)
    queue.extend(after)


def report(short, value, cluster=0x0402, form=0):
    signed = cluster in (0x0402, 0x0403)
    zcl = bytes([0x18, 1, 10, 0, 0, 0x29 if signed else 0x21]) + value.to_bytes(2, "little", signed=signed)
    if cluster == 0x0500:
        status = value.to_bytes(2, "little")
        zcl = (bytes([0x19, 1, 0]) + status + bytes(4) if form == 1
               else bytes([0x18, 1, 10, 2, 0, 0x19]) + status)
    elif cluster == 0x0406:
        zcl = bytes([0x18, 1, 10, 0, 0, 0x18, value])
    return incoming(short, 1, cluster, zcl)


# select() observes the kernel pipe. A buffered reader could consume the next
# complete command before the next select, leaving it stranded in userspace.
with os.fdopen(os.open(control, os.O_RDWR), "rb", buffering=0) as commands:
    raw = bytearray()
    esc = False
    while True:
        readable, _, _ = select.select([master, commands], [], [])
        if commands in readable:
            fields = commands.readline().decode("ascii").split()
            assert ready or fields[0] == "absent"
            if fields[0] == "member":
                _, short, update, decision = fields
                short = int(short,0)
                ieee = 0x1122334455660000 + short
                queue.append(bytes([0,0x90,1,0x24,0]) + short.to_bytes(2,"little")
                    + ieee.to_bytes(8,"little") + bytes([int(update,0),int(decision,0),0,0]))
            elif fields[0] == "route":
                # incomingRouteRecordHandler: SHORT's relays, nearest it first.
                short, *relays = (int(word, 0) for word in fields[1:])
                queue.append(bytes([0,0x90,1,0x59,0]) + short.to_bytes(2,"little")
                    + (0x1122334455660000 + short).to_bytes(8,"little") + bytes([200,0,len(relays)])
                    + b"".join(relay.to_bytes(2,"little") for relay in relays))
            elif fields[0] == "silence-tables":
                peers.silent_tables = {int(word, 0) for word in fields[1:]}
            elif fields[0] == "absent":
                absent.clear()
                absent.update(int(word, 0) for word in fields[1:])
            elif fields[0] == "asleep":
                peers.asleep = {int(word, 0) for word in fields[1:]}
            elif fields[0] == "value":
                # What the device answers a read of one attribute with.
                _, short, endpoint, cluster, attr, ty, value = fields
                peers.values[int(short,0),int(endpoint,0),int(cluster,0),int(attr,0)] = (int(ty,0), bytes.fromhex(value))
            elif fields[0] == "refuse":
                peers.reject = tuple(int(word, 0) for word in fields[1:])
            elif fields[0] == "climate-report":
                from climate_fixtures import observe
                _, short, endpoint, cluster, payload = fields
                short, endpoint, cluster = (int(value, 0) for value in (short, endpoint, cluster))
                body = bytes.fromhex(payload)
                observe(peers, short, endpoint, cluster, body)
                queue.append(incoming(short, endpoint, cluster, body))
            elif fields[0] == "zcl-ep":
                _, short, endpoint, cluster, payload = fields
                queue.append(incoming(int(short,0),int(endpoint,0),int(cluster,0),bytes.fromhex(payload)))
            elif fields[0] == "zcl-to":
                _, short, endpoint, destination, cluster, payload = fields
                queue.append(incoming(int(short,0),int(endpoint,0),int(cluster,0),bytes.fromhex(payload),int(destination,0)))
            elif fields[0] == "drop_reply":
                peers.drop_reply = tuple(int(word, 0) for word in fields[1:])
            elif fields[0] == "zcl":
                _, short, cluster, payload = fields
                queue.append(incoming(int(short, 0), 1, int(cluster, 0), bytes.fromhex(payload)))
            else:
                queue.append(report(*(int(word, 0) for word in fields)))
        if master in readable:
            for b in os.read(master,4096):
                if b == 0x1a:
                    raw.clear()
                    esc = False
                elif b == 0x7d:
                    esc = True
                elif b == 0x7e:
                    if raw:
                        assert binascii.crc_hqx(raw,0xffff) == 0
                        ctl = raw[0]
                        if ctl == 0xc0:
                            rx = tx = 0
                            online = waiting = ready = False
                            queue.clear()
                            policies.clear()
                            send(0xc1,bytes([2,11]))
                        elif ctl & 7 == tx:
                            waiting = False
                        if ctl < 0x80:
                            assert ctl >> 4 == rx
                            rx = (rx+1) % 8
                            command(randomized(raw[1:-2]))
                            send(0x80 | rx)
                        raw.clear()
                    esc = False
                else:
                    raw.append(b ^ 0x20 if esc else b)
                    esc = False
        if queue and not waiting:
            send(tx << 4 | rx, queue.popleft())
            tx = (tx + 1) % 8
            waiting = True
