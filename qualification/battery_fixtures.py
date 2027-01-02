"""Primary-cell detectors, exercised from two independent Matter fabrics."""
import asyncio
import sys
import json


def install(state):
    manifest = state / "bench.json"
    config = json.loads(manifest.read_text())
    for endpoint, size, voltage in [(7, 7, True), (8, 8, False)]:
        source = next(s for s in config["sources"] if s["matter_endpoint"] == endpoint)
        source["battery"] = "user_replaceable_primary"
        path = state / source["interview"]
        records = [json.loads(line) for line in path.read_text().splitlines()]
        descriptor = next(r["descriptor"] for r in records if r["event"] == "simple_descriptor")
        descriptor["servers"].extend([0, 1])
        evidence = [(0, 7, 0x30, [3]), (1, 0x31, 0x30, [size]),
            (1, 0x33, 0x20, [1]), (1, 0x35, 0x18, [15]),
            (1, 0x21, 0x20, [199]), (1, 0x3e, 0x1b, [0, 0, 0, 0])]
        if voltage:
            evidence.append((1, 0x20, 0x20, [30]))
        for cluster, attribute, ty, raw in evidence:
            records.insert(-1, dict(unix_ms=0, event="attribute", sequence=3, endpoint=1,
                cluster=cluster, attribute=attribute, result="value", data_type=ty, bytes=raw))
        path.write_text("".join(json.dumps(row) + "\n" for row in records))
    manifest.write_text(json.dumps(config))


async def verify(controllers, node, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    power = C.PowerSource
    attr = power.Attributes
    desc = C.Descriptor
    info = C.BridgedDeviceBasicInformation
    endpoint = 7

    async def read(ctrl, attribute):
        view = await ctrl.ReadAttribute(node, [(endpoint, attribute)])
        return view[endpoint][power][attribute]

    def send(records):
        body = bytes.fromhex("18010a") + records
        (root / "reports").write_text(f"zcl {endpoint} 1 {body.hex()}\n")

    async def wait(ctrl, attribute, expected):
        async with asyncio.timeout(2):
            while await read(ctrl, attribute) != expected:
                await asyncio.sleep(0.05)

    for ctrl in controllers:
        metadata = (await ctrl.ReadAttribute(node, [(endpoint, desc.Attributes.DeviceTypeList),
            (endpoint, attr.FeatureMap), (endpoint, attr.AttributeList), (endpoint, attr.EndpointList),
            (endpoint, attr.BatReplaceability), (endpoint, attr.BatQuantity), (endpoint, attr.BatCommonDesignation),
            (endpoint, attr.BatReplacementDescription)]))[endpoint]
        assert 0x11 in {t.deviceType for t in metadata[desc][desc.Attributes.DeviceTypeList]}
        view = metadata[power]
        assert view[attr.FeatureMap] == 10
        assert view[attr.EndpointList] == [endpoint], view[attr.EndpointList]
        assert view[attr.BatReplaceability] == 2 and view[attr.BatQuantity] == 1
        assert view[attr.BatCommonDesignation] == 30
        assert "CR2" in view[attr.BatReplacementDescription]
        assert all(a in view[attr.AttributeList] for a in (0, 1, 2, 11, 12, 14, 15, 16, 19, 20, 25, 31))
        # Unknown on first start; a restart restores the last physical report.
        restored = sys.argv[1] == "restore"
        assert await read(ctrl, attr.BatPercentRemaining) == (200 if restored else NullValue)
        assert await read(ctrl, attr.BatVoltage) == (3000 if restored else NullValue)

    # A percentage-only battery does not advertise a voltage instrument.
    for ctrl in controllers:
        values = (await ctrl.ReadAttribute(node, [(8, attr.AttributeList),
            (8, attr.BatCommonDesignation), (8, attr.BatReplacementDescription)]))[8][power]
        assert 11 not in values[attr.AttributeList] and 12 in values[attr.AttributeList]
        assert values[attr.BatCommonDesignation] == 29
        assert "CR123A" in values[attr.BatReplacementDescription]

    subscriptions, queues = [], []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            q = asyncio.Queue()
            sub = await ctrl.ReadAttribute(node, [(endpoint, attr.BatPercentRemaining)], reportInterval=(0, 2))
            def update(path, tx, queue=q):
                loop.call_soon_threadsafe(queue.put_nowait, tx.GetAttribute(path))
            sub.SetAttributeUpdateCallback(update)
            subscriptions.append(sub)
            queues.append(q)
        # Numeric readings are independent of the low-battery alarm.
        send(bytes.fromhex("2000201e21002063"))
        for ctrl in controllers:
            await wait(ctrl, attr.BatVoltage, 3000)
            await wait(ctrl, attr.BatPercentRemaining, 99)
        for q in queues:
            async with asyncio.timeout(2):
                while await q.get() != 99:
                    pass
        for alarm, charge, replacement in [(0, 0, False), (2, 1, False), (1, 2, True), (0x400, 0, False)]:
            send(bytes.fromhex("3e001b") + alarm.to_bytes(4, "little"))
            for ctrl in controllers:
                await wait(ctrl, attr.BatChargeLevel, charge)
                await wait(ctrl, attr.BatReplacementNeeded, replacement)
        # Unknown clears percentage immediately without clearing voltage or inventing a level.
        send(bytes.fromhex("210020ff"))
        for q in queues:
            async with asyncio.timeout(2):
                while await q.get() != NullValue:
                    pass
        await asyncio.sleep(4.5)
        for ctrl in controllers:
            # Silence does not retire the last physical voltage.
            assert await read(ctrl, attr.BatVoltage) == 3000
            assert await read(ctrl, attr.BatPercentRemaining) == NullValue
        send(bytes.fromhex("210020c8"))
        for ctrl in controllers:
            await wait(ctrl, attr.BatPercentRemaining, 200)
        print("PASS primary-cell battery: two fabrics, half-percent and voltage units, independent alarm states, replacement metadata, unknown, retention and recovery", flush=True)
    finally:
        for sub in subscriptions:
            sub.Shutdown()
