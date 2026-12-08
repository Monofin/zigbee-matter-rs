"""Exercise compound environmental sensors through both Matter fabrics."""
import asyncio
import json

CASES = [(0x402, "TemperatureMeasurement", 2150, 0x29, 0x8000),
         (0x405, "RelativeHumidityMeasurement", 5000, 0x21, 0xffff)]

def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for kind in ("temperature", "humidity"):
        config["sources"].append(dict(ieee="1122334455660032", endpoint=1,
                                      matter_endpoint=50, kind=kind))
    path.write_text(json.dumps(config))

async def verify(controllers, node, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    desc = C.Descriptor
    async def wait_value(ctrl, cls, expected):
        async with asyncio.timeout(2):
            while True:
                got = await ctrl.ReadAttribute(node, [(50, cls.Attributes.MeasuredValue)])
                if got[50][cls][cls.Attributes.MeasuredValue] == expected:
                    return
                await asyncio.sleep(0.05)
    def send(cluster, ty, raw):
        body = bytes([0x18, 1, 0x0a, 0, 0, ty]) + raw.to_bytes(2, "little")
        (root / "reports").write_text(f"zcl 50 {cluster} {body.hex()}\n")
    for ctrl in controllers:
        values = (await ctrl.ReadAttribute(node, [(50, desc.Attributes.DeviceTypeList),
                    (50, desc.Attributes.ServerList)]))[50][desc]
        assert {v.deviceType for v in values[desc.Attributes.DeviceTypeList]} == {0x302, 0x307, 0x13}
        assert all(values[desc.Attributes.ServerList].count(cl) == 1 for cl, *_ in CASES)
    queues, subscriptions = [], []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            queue = asyncio.Queue()
            sub = await ctrl.ReadAttribute(node, [(50, C.TemperatureMeasurement.Attributes.MeasuredValue)],
                                           reportInterval=(0, 2))
            def update(path, tx, q=queue):
                loop.call_soon_threadsafe(q.put_nowait, tx.GetAttribute(path))
            sub.SetAttributeUpdateCallback(update)
            queues.append(queue)
            subscriptions.append(sub)
        for cl, name, raw, ty, _ in CASES:
            send(cl, ty, raw)
            for ctrl in controllers:
                await wait_value(ctrl, getattr(C, name), raw)
        for q in queues:
            async with asyncio.timeout(2):
                while await q.get() != 2150:
                    pass
        send(0x402, 0x29, 0x8000)
        for q in queues:
            async with asyncio.timeout(2):
                while await q.get() != NullValue:
                    pass
        for ctrl in controllers:
            await wait_value(ctrl, C.RelativeHumidityMeasurement, 5000)
            await wait_value(ctrl, C.TemperatureMeasurement, NullValue)
        send(0x405, 0x21, 0xffff)
        for ctrl in controllers:
            await wait_value(ctrl, C.RelativeHumidityMeasurement, NullValue)
            info = C.BridgedDeviceBasicInformation
            live = await ctrl.ReadAttribute(node, [(50, info.Attributes.Reachable)])
            assert live[50][info][info.Attributes.Reachable] is True
        send(0x402, 0x29, 2250)
        for ctrl in controllers:
            await wait_value(ctrl, C.TemperatureMeasurement, 2250)
        await asyncio.sleep(4.5)
        for ctrl in controllers:
            # Silence keeps the last report; only an explicit unknown clears.
            await wait_value(ctrl, C.TemperatureMeasurement, 2250)
            await wait_value(ctrl, C.RelativeHumidityMeasurement, NullValue)
        print("PASS compound temperature/humidity: both device types, independent state, explicit unknown subscription, recovery and retention through silence on two fabrics", flush=True)
    finally:
        for sub in subscriptions:
            sub.Shutdown()
