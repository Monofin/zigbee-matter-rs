"""Peer-initiated Zigbee services while native Matter controllers use the bridge."""
import asyncio
import datetime
import json
import time
from zoneinfo import ZoneInfo


def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    config["services"] = dict(time_zone="Europe/London", gateway_internet=False)
    config["service_interviews"] = []
    for short, maker in [(81, "_TZE200_cowvfni3"), (82, "_TZE284_oitavov2"), (83, "unlisted")]:
        name = interview(state, short, maker)
        config["service_interviews"].append(name)
    path.write_text(json.dumps(config))


def interview(state, short, maker):
    rows = [dict(event="target", ieee=f"{0x1122334455660000 + short:016x}", short=short, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1,
                 descriptor=dict(profile=260, device=81, version=1, servers=[0, 0xef00], clients=[]))]
    for attr, value in [(4, maker), (5, "TS0601")]:
        rows.append(dict(event="attribute", sequence=3, endpoint=1, cluster=0, attribute=attr,
                         result="value", data_type=0x42, bytes=[len(value)] + list(value.encode())))
    rows.append(dict(event="finished"))
    name = f"services-{short}.jsonl"
    (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **row)) + "\n" for row in rows))
    return name


async def verify(controllers, node, phase, root):
    from chip.clusters import Objects as C
    ledger = root / "unicast.jsonl"
    def rows():
        return [json.loads(line) for line in ledger.read_text().splitlines()] if ledger.exists() else []
    async def request(short, cluster, packet):
        first = len(rows())
        before = int(time.time())
        (root / "reports").write_text(f"zcl {short} {cluster} {packet.hex()}\n")
        # A concurrent user operation exercises the same session and command queue.
        await controllers[0].SendCommand(node, 20, C.OnOff.Commands.On())
        async with asyncio.timeout(5):
            while True:
                matches = [bytes.fromhex(row["zcl"]) for row in rows()[first:]
                           if row["short"] == short and row["cluster"] == cluster
                           and bytes.fromhex(row["zcl"])[1] == packet[1]]
                if matches:
                    assert len(matches) == 1, matches
                    return matches[0], before, int(time.time())
                await asyncio.sleep(.02)
    # Valid Query Next Image, including hardware version. Unavailable is a
    # specific OTA response even when the client disabled default responses.
    ota, _, _ = await request(20, 0x19, bytes.fromhex("11a1010134120100020000000300"))
    assert ota == bytes.fromhex("19a10298"), ota
    malformed, _, _ = await request(20, 0x19, bytes.fromhex("11a20101"))
    assert malformed == bytes.fromhex("18a20b0180"), malformed
    reply, before, after = await request(20, 10, bytes([0x10, 0xc1, 0, 0, 0, 1, 0, 7, 0]))
    assert reply[:3] == bytes([0x18, 0xc1, 1]), reply
    utc = int.from_bytes(reply[7:11], "little") + 946684800
    assert before <= utc <= after
    assert reply[11:16] == bytes([1, 0, 0, 0x18, 5])
    assert reply[16:20] == bytes([7, 0, 0, 0x23])
    offset = int(datetime.datetime.fromtimestamp(utc, ZoneInfo("Europe/London")).utcoffset().total_seconds())
    assert int.from_bytes(reply[20:24], "little") + 946684800 == utc + offset
    reply, before, after = await request(81, 0xef00, bytes([0x19, 0xc2, 0x24, 0x45, 0x67]))
    assert reply[:5] == bytes([0x11, 0xc2, 0x24, 0x45, 0x67])
    utc = int.from_bytes(reply[5:9], "big")
    assert before <= utc <= after
    assert int.from_bytes(reply[9:13], "big") == utc + offset
    reply, _, _ = await request(82, 0xef00, bytes([0x19, 0xc3, 0x25, 0x45, 0x67]))
    assert reply == bytes([0x11, 0xc3, 0x25, 0x45, 0x67, 0])
    report = bytes([0x09, 0xc4, 5, 0, 2, 3, 2, 0, 4, 0, 0, 0, 42])
    reply, _, _ = await request(82, 0xef00, report)
    assert reply == bytes([0x10, 0xc4, 11, 5, 0])
    reply, _, _ = await request(81, 0xef00, bytes([0x19, 0xc5, 0x24, 1]))
    assert reply == bytes([0x10, 0xc5, 11, 0x24, 0x80])
    first = len(rows())
    (root / "reports").write_text("zcl 83 61184 19c6240102\n")
    # Fence the callback through a following owned request; no guessed quiet delay.
    await request(20, 10, bytes([0x10, 0xc7, 0, 0, 0]))
    assert not any(row["short"] == 83 and row["cluster"] == 0xef00 for row in rows()[first:])
    for ctrl in controllers:
        value = await ctrl.ReadAttribute(node, [(20, C.OnOff.Attributes.OnOff)])
        assert value[20][C.OnOff][C.OnOff.Attributes.OnOff] is True
    print(f"PASS {phase} peer services: OTA no-image reply, Time, Tuya clock/status/alternate report ACK, profile refusal, preserved sequences; concurrent Matter command and both fabrics remain usable", flush=True)
