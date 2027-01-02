"""Radar settings exercised through standard Matter attributes, without a custom schema."""
import asyncio
import json
from tuya_fixtures import record

EP = 112


def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    source = next(s for s in config["sources"] if s["matter_endpoint"] == EP)
    # This is an explicitly supplied fixture default, not a claim about an actual
    # Tuya factory setting. Real installations need their device's documented value.
    source["tuya"]["radar_hold_time_default"] = 30
    path.write_text(json.dumps(config))


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.interaction_model import InteractionModelError

    sensitivity = C.BooleanStateConfiguration
    occupancy = C.OccupancySensing
    level = sensitivity.Attributes.CurrentSensitivityLevel
    hold = occupancy.Attributes.HoldTime
    ledger = root / "unicast.jsonl"

    def writes():
        return [r for r in map(json.loads, ledger.read_text().splitlines())
                if r["cluster"] == 0xef00 and bytes.fromhex(r["zcl"])[2] == 0]

    def send(*records):
        zcl = bytes([0x19, 0x72, 2, 0, 1]) + b"".join(records)
        (root / "reports").write_text(f"zcl 92 61184 {zcl.hex()}\n")

    async def read(ctrl, cluster, attr):
        return (await ctrl.ReadAttribute(node, [(EP, attr)]))[EP][cluster][attr]

    async def both(cluster, attr, expected):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while await read(ctrl, cluster, attr) != expected:
                    await asyncio.sleep(.025)


    await both(sensitivity, sensitivity.Attributes.FeatureMap, 8)
    await both(sensitivity, sensitivity.Attributes.SupportedSensitivityLevels, 10)
    await both(occupancy, occupancy.Attributes.FeatureMap, 32)
    for ctrl in controllers:
        attrs = await read(ctrl, sensitivity, sensitivity.Attributes.AttributeList)
        assert set(attrs) == {0, 1, 0xfff8, 0xfff9, 0xfffb, 0xfffc, 0xfffd}, attrs
        limits = await read(ctrl, occupancy, occupancy.Attributes.HoldTimeLimits)
        assert (limits.holdTimeMin, limits.holdTimeMax, limits.holdTimeDefault) == (1, 1500, 30), limits
        attrs = await read(ctrl, occupancy, occupancy.Attributes.AttributeList)
        assert 3 in attrs and 4 in attrs and 0x11 not in attrs, attrs

    # A settings-only report is sufficient: occupancy is not required alongside it.
    send(record(2, 2, 0), record(102, 2, 300))
    await both(sensitivity, level, 0)
    await both(occupancy, hold, 30)
    for ctrl, attr, value, dp, wire in [
        (controllers[0], level, 9, 2, 9),
        (controllers[1], hold, 1500, 102, 15000),
        (controllers[0], hold, 1, 102, 10),
    ]:
        before = len(writes())
        result = await ctrl.WriteAttribute(node, [(EP, attr(value))])
        assert all(int(r.Status) == 0 for r in result), result
        async with asyncio.timeout(5):
            while not (new := writes()[before:]):
                await asyncio.sleep(.05)
        assert len(new) == 1 and bytes.fromhex(new[0]["zcl"])[5:] == record(dp, 2, wire), new
        await both(sensitivity if attr is level else occupancy, attr, value)

    # Unsupported values fail before radio mutation; no fake PIR delay is exposed.
    for attr, value in [(level, 10), (hold, 0), (hold, 1501)]:
        before = len(writes())
        result = await controllers[0].WriteAttribute(node, [(EP, attr(value))])
        assert all(int(r.Status) == 0x87 for r in result), result
        assert len(writes()) == before

    # A fractional device setting is not changed or rounded to fit the standard.
    send(record(102, 2, 25))
    await asyncio.sleep(.2)
    await both(occupancy, hold, 1)
    await both(sensitivity, level, 9)
    send(record(102, 2, 20))
    await both(occupancy, hold, 2)

    # An adapter ACK and an old equal setting do not confirm a new write.
    (root / "tuya-drop-all").touch()
    before = len(writes())
    try:
        # The node answers a write when it takes it; the setting stays the
        # radar's last until the radar confirms another.
        result = await controllers[1].WriteAttribute(node, [(EP, hold(3))])
        assert all(int(r.Status) == 0 for r in result), result
        async with asyncio.timeout(5):
            while len(writes()) == before:
                await asyncio.sleep(.05)
        await asyncio.sleep(.5)
        await both(occupancy, hold, 2)
        assert len(writes()) == before + 1
    finally:
        (root / "tuya-drop-all").unlink()

    # Stable configuration survives silence while ordinary peer reports establish
    # liveness. Out-of-profile wire values are discarded by the shared decoder.
    loop = asyncio.get_running_loop()
    queues = [asyncio.Queue(), asyncio.Queue()]
    subscriptions = []
    try:
        for ctrl, queue in zip(controllers, queues):
            sub = await ctrl.ReadAttribute(node, [(EP, level)], reportInterval=(0, 2))
            sub.SetAttributeUpdateCallback(
                lambda path, tx, q=queue: loop.call_soon_threadsafe(q.put_nowait, tx.GetAttribute(path)))
            subscriptions.append(sub)
        send(record(2, 2, 4))
        for queue in queues:
            async with asyncio.timeout(3):
                while await queue.get() != 4:
                    pass
        freshness = json.loads((root/"state"/"bench.json").read_text())["freshness_seconds"]
        until = loop.time() + freshness + .5
        while loop.time() < until:
            send(record(1, 4, 1), record(102, 2, 40))
            await asyncio.sleep(.5)
        await both(occupancy, hold, 4)
        await both(sensitivity, level, 4)
        await both(C.BridgedDeviceBasicInformation,C.BridgedDeviceBasicInformation.Attributes.Reachable,True)
        send(record(2,2,10), record(102,2,50))
        await both(occupancy,hold,5)  # Fence the report using its valid field.
        await both(sensitivity,level,4)
    finally:
        for sub in subscriptions:
            sub.Shutdown()
    print(f"PASS {phase} radar: standard sensitivity/HoldTime controls on two fabrics, units, bounds, fractional unknown, one-write confirmation, stable settings and independent invalidation", flush=True)
