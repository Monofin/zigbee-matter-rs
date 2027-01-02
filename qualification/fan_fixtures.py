"""Manual fans exercised from independent Matter fabrics through the serial simulator."""
import asyncio
import json


def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for ep, sequence in [(60, "low_medium_high"), (61, "low_high")]:
        ieee = f"{0x1122334455660000 + ep:016x}"
        name = f"fan-{ep}.jsonl"
        records = [dict(event="target", ieee=ieee, short=ep, identity_source="announcement"),
                   dict(event="active_endpoints", sequence=1, endpoints=[1]),
                   dict(event="simple_descriptor", sequence=2, endpoint=1, descriptor=dict(
                       profile=0x104, device=0x0302, version=0, servers=[0, 3, 0x202], clients=[]))]
        for attr, value in [(0, 0), (1, ep-60)]:
            records.append(dict(event="attribute", sequence=3, endpoint=1, cluster=0x202,
                attribute=attr, result="value", data_type=0x30, bytes=[value]))
        records.append(dict(event="finished"))
        (state/name).write_text("".join(json.dumps(dict(unix_ms=0, **r))+"\n" for r in records))
        config["sources"].append(dict(ieee=ieee, endpoint=1, matter_endpoint=ep,
            kind={"fan":sequence}, interview=name, identify="visible_indicator"))
    path.write_text(json.dumps(config))


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import Status
    fan = C.FanControl
    attrs = fan.Attributes
    async def read(ctrl, ep):
        return (await ctrl.ReadAttribute(node, [(ep, fan)]))[ep][fan]
    async def wait(ctrl, ep, mode, percent):
        # The fan runs at its mode's share of full speed, whatever was asked.
        want = (mode, percent, {0: 0, 1: 33, 2: 66, 3: 100}[mode] if ep == 60 else 100 * (mode > 1) + 50 * (mode == 1))
        for _ in range(60):
            data = await read(ctrl, ep)
            got = tuple(data[a] for a in (attrs.FanMode, attrs.PercentSetting, attrs.PercentCurrent))
            if got == want:
                return
            await asyncio.sleep(.05)
        raise AssertionError((ep, got, want))
    def mutations(ep):
        file = root / "unicast.jsonl"
        return sum(r["short"] == ep and r["cluster"] == 0x202 and bytes.fromhex(r["zcl"])[2] == 2
            for r in (json.loads(line) for line in file.read_text().splitlines()))
    for ep in (60,61):
        mode = 2 if ep == 60 and phase == "restore" else 0
        (root / "reports").write_text(f"zcl {ep} 514 18110a000030{mode:02x}\n")
        await asyncio.sleep(.1)
    for ctrl in controllers:
        for ep in (60, 61):
            data = await read(ctrl, ep)
            assert data[attrs.FeatureMap] == 0
            assert int(data[attrs.FanModeSequence]) == ep-60
            assert data[attrs.AcceptedCommandList] == []
            await wait(ctrl, ep, 2 if ep == 60 and phase == "restore" else 0,
                       64 if ep == 60 and phase == "restore" else 0)
    queues, subs = [], []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            q = asyncio.Queue()
            sub = await ctrl.ReadAttribute(node, [(60, attrs.PercentSetting)], reportInterval=(0, 2))
            def update(path, tx, q=q):
                loop.call_soon_threadsafe(q.put_nowait, tx.GetAttribute(path))
            sub.SetAttributeUpdateCallback(update)
            queues.append(q); subs.append(sub)
        for ep, attr, value, mode, percent in [(60, attrs.FanMode, 1, 1, 33),
                (60, attrs.PercentSetting, 64, 2, 64), (61, attrs.PercentSetting, 75, 3, 75),
                (61, attrs.FanMode, 0, 0, 0)]:
            before = mutations(ep)
            result = await controllers[0].WriteAttribute(node, [(ep, attr(value))])
            assert result[0].Status == Status.Success, result
            for ctrl in controllers:
                await wait(ctrl, ep, mode, percent)
            assert mutations(ep) == before + 1
        for q in queues:
            async with asyncio.timeout(3):
                while await q.get() != 64:
                    pass
        before = mutations(60) + mutations(61)
        for ep, attr, value in [(60, attrs.FanMode, 5), (61, attrs.FanMode, 2),
                               (60, attrs.PercentSetting, 101)]:
            result = await controllers[1].WriteAttribute(node, [(ep, attr(value))])
            assert result[0].Status == Status.ConstraintError, result
        result = await controllers[1].WriteAttribute(node, [(60, attrs.PercentSetting(NullValue))])
        assert result[0].Status == Status.Success, result  # App 4.4.6.3: no change
        assert mutations(60) + mutations(61) == before
        for ctrl in controllers:
            await wait(ctrl, 60, 2, 64)
        print("PASS manual fans on two fabrics: confirmed mode/percent writes, percentage intent, constraints, null rejection, one physical write and subscriptions", flush=True)
    finally:
        for sub in subs:
            sub.Shutdown()
