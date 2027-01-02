"""Standard battery and voltage attributes, not the development configuration API."""
import asyncio
import json
from tuya_fixtures import record


def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for ep in (102, 115):
        power = next(s for s in config["sources"] if s["matter_endpoint"] == ep)
        voltage = dict(power)
        voltage["kind"] = {"ac_voltage": dict(minimum=-300000, maximum=300000, fixed_max=500)}
        voltage["tuya"] = {"property": "voltage"}
        config["sources"].append(voltage)
    path.write_text(json.dumps(config))


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    power = C.PowerSource
    battery = power.Attributes
    electrical = C.ElectricalPowerMeasurement
    meter = electrical.Attributes

    async def read(ctrl, ep, cluster, attribute):
        return (await ctrl.ReadAttribute(node, [(ep, attribute)]))[ep][cluster][attribute]

    async def both(ep, cluster, attribute, value):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while await read(ctrl, ep, cluster, attribute) != value:
                    await asyncio.sleep(0.025)

    def send(short, *records):
        body = bytes.fromhex("1951020001") + b"".join(records)
        (root / "reports").write_text(f"zcl {short} 61184 {body.hex()}\n")

    for ctrl in controllers:
        view = (await ctrl.ReadAttribute(node, [(110, battery.FeatureMap), (110, battery.AttributeList),
            (110, battery.BatReplaceability), (110, battery.BatPercentRemaining)]))[110][power]
        assert view[battery.FeatureMap] == 2
        assert view[battery.BatReplaceability] == 0
        # Unknown on first start; after a restart the last physical report is restored.
        assert view[battery.BatPercentRemaining] == NullValue or phase == "restore", view[battery.BatPercentRemaining]
        assert {12, 14, 15, 16} <= set(view[battery.AttributeList])
        assert not set(range(0x13, 0x1a)) & set(view[battery.AttributeList])
        assert await read(ctrl, 110, power, battery.BatReplacementNeeded) is False  # never told
        for ep in (102, 115):
            view = (await ctrl.ReadAttribute(node, [(ep, meter.AttributeList),
                (ep, meter.NumberOfMeasurementTypes), (ep, meter.Accuracy), (ep, meter.Voltage)]))[ep][electrical]
            assert view[meter.NumberOfMeasurementTypes] == 2
            assert 4 in view[meter.AttributeList]
            assert not {5, 6, 7, 11, 12} & set(view[meter.AttributeList])
            # Unknown, or the startup read-all's physical 230.1 V (retained).
            assert view[meter.Voltage] in (NullValue, 230100), view[meter.Voltage]
            accuracies = {int(a.measurementType): a for a in view[meter.Accuracy]}
            assert set(accuracies) == {1, 5}, accuracies
            assert accuracies[1].minMeasuredValue == -300000
            assert accuracies[1].maxMeasuredValue == 300000
            assert accuracies[1].accuracyRanges[0].fixedMax == 500

    if phase == "restore":
        # The restored reading may already equal the first test value, which
        # would produce no subscription update; move it away first.
        send(91, record(15, 2, 50))
        await both(110, power, battery.BatPercentRemaining, 100)
    subscriptions, queues = [], []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            queue = asyncio.Queue()
            sub = await ctrl.ReadAttribute(node, [(110, battery.BatPercentRemaining)], reportInterval=(0, 2))
            sub.SetAttributeUpdateCallback(lambda path, tx, queue=queue:
                loop.call_soon_threadsafe(queue.put_nowait, tx.GetAttribute(path)))
            subscriptions.append(sub)
            queues.append(queue)
        send(91, record(15, 2, 87), record(14, 4, 0))
        await both(110, power, battery.BatPercentRemaining, 174)
        await both(110, power, battery.BatChargeLevel, 1)
        # A changed percentage is reported at most once every ten seconds
        # (Core 11.7.7.13), so this one may have to wait for the last to age.
        for queue in queues:
            async with asyncio.timeout(13):
                while await queue.get() != 174:
                    pass
        for state in (1, 2):
            send(91, record(14, 4, state))
            await both(110, power, battery.BatChargeLevel, 0)
            await both(110, power, battery.BatPercentRemaining, 174)
        # The shared decoder rejects an out-of-profile reading before projection;
        # it must neither overwrite nor refresh the previous valid percentage.
        send(91, record(15, 2, 255), record(14, 4, 0))
        await both(110, power, battery.BatChargeLevel, 1)
        await both(110, power, battery.BatPercentRemaining, 174)
        for short, ep in [(90, 102), (93, 115)]:
            send(short, record(23, 2, 2301))
            await both(ep, electrical, meter.Voltage, 230100)
            send(short, record(23, 2, 3100))
            await both(ep, electrical, meter.Voltage, NullValue)
        # A malformed report must not publish its valid prefix.
        send(91, record(15, 2, 99), bytes.fromhex("0e040001"))
        send(91, record(14, 4, 0))
        await both(110, power, battery.BatChargeLevel, 1)
        await both(110, power, battery.BatPercentRemaining, 174)
        # A sibling temperature report neither renews nor retires the
        # independent battery reading; it stays until the device reports again.
        await asyncio.sleep(3)
        send(91, record(5, 2, 21))
        await both(110, C.TemperatureMeasurement, C.TemperatureMeasurement.Attributes.MeasuredValue, 2100)
        await asyncio.sleep(1.5)
        await both(110, power, battery.BatPercentRemaining, 174)
        send(91, record(15, 2, 100))
        await both(110, power, battery.BatPercentRemaining, 200)
        for ctrl in controllers:
            assert await read(ctrl, 110, power, battery.BatReplacementNeeded) is False
        # Readiness is coalesced at the specification's one-second minimum;
        # ordinary reads still return the freshest report immediately.
        changes = asyncio.Queue()
        voltage_sub = await controllers[0].ReadAttribute(node, [(102, meter.Voltage)], reportInterval=(0, 2))
        voltage_sub.SetAttributeUpdateCallback(lambda path, tx:
            loop.call_soon_threadsafe(changes.put_nowait, (loop.time(), tx.GetAttribute(path))))
        subscriptions.append(voltage_sub)
        send(90, record(23, 2, 2301))
        async with asyncio.timeout(3):
            while True:
                first, value = await changes.get()
                if value == 230100:
                    break
        send(90, record(23, 2, 2302))
        await both(102, electrical, meter.Voltage, 230200)
        send(90, record(23, 2, 2303))
        await both(102, electrical, meter.Voltage, 230300)
        async with asyncio.timeout(3):
            while True:
                next_at, value = await changes.get()
                if value == 230300:
                    assert next_at - first >= 0.85, (first, next_at)
                    break
                assert value != 230200, "intermediate burst escaped readiness coalescing"
        print(f"PASS {phase} Tuya standard sensors: battery percentage/charge, unspecified cells, independent freshness, voltage/calibration, malformed batch rejection and two fabrics", flush=True)
    finally:
        for sub in subscriptions:
            sub.Shutdown()
