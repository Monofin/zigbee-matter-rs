"""Exercise one single-axis lift and one tilt from two independent Matter fabrics."""
import asyncio
import json
from pathlib import Path

LIFT = 21
TILT = 22
CLUSTER = 0x0102


def install(state):
    for ep in (LIFT,TILT):
        install_cover(state,ep)

def install_cover(state,ep):
    tilt=ep==TILT
    path = state / "bench.json"
    config = json.loads(path.read_text())
    ieee = f"{0x1122334455660000 + ep:016x}"
    records = [
        dict(event="target", ieee=ieee, short=ep, identity_source="announcement"),
        dict(event="active_endpoints", sequence=1, endpoints=[1]),
        dict(event="simple_descriptor", sequence=2, endpoint=1, descriptor=dict(
            profile=260, device=0x202, version=0, servers=[3, 0x100, CLUSTER], clients=[])),
    ]
    for cluster, attr, dtype, value in [
        (CLUSTER, 0, 0x30, 7 if tilt else 0), (CLUSTER, 7, 0x18, 17 if tilt else 9), (CLUSTER, 9 if tilt else 8, 0x20, 41),
        (CLUSTER, 0x17, 0x18, 0), (0x100, 2, 0x18, 1),
    ]:
        records.append(dict(event="attribute", sequence=3, endpoint=1, cluster=cluster,
                            attribute=attr, result="value", data_type=dtype, bytes=[value]))
    records += [dict(event="cover_commands_reviewed", endpoint=1, commands=[8 if tilt else 5]), dict(event="finished")]
    name = f"cover-{ep}.jsonl"
    (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r))+"\n" for r in records))
    config["sources"].append(dict(kind={"position_aware_cover":"tilt_blind_tilt_only" if tilt else "roller_shade"}, ieee=ieee, endpoint=1,
                                  matter_endpoint=ep, interview=name, identify="visible_indicator"))
    path.write_text(json.dumps(config))


async def verify(controllers, node, root):
    for ep in (LIFT,TILT):
        await verify_cover(controllers,node,root,ep)

async def verify_cover(controllers,node,root,ep):
    tilt=ep==TILT
    from chip.clusters import Objects as C
    cover = C.WindowCovering
    info = cover.Attributes
    position = info.CurrentPositionTiltPercent100ths if tilt else info.CurrentPositionLiftPercent100ths
    target = info.TargetPositionTiltPercent100ths if tilt else info.TargetPositionLiftPercent100ths
    async def read(controller, attr):
        response = await controller.ReadAttribute(node, [(ep, attr)])
        return response[ep][cover][attr]

    for controller in controllers:
        assert int(await read(controller, info.Type)) == (7 if tilt else 0)
        assert int(await read(controller, info.FeatureMap)) == (18 if tilt else 5)
        assert set(await read(controller, info.AcceptedCommandList)) == {0, 1, 2, 8 if tilt else 5}

    loop = asyncio.get_running_loop()
    queues = []
    subscriptions = []
    try:
        for controller in controllers:
            q = asyncio.Queue()
            sub = await controller.ReadAttribute(node, [(ep, position)], reportInterval=(0, 2))
            subscriptions.append(sub)
            sub.SetAttributeUpdateCallback(lambda path, tx, q=q: loop.call_soon_threadsafe(
                q.put_nowait, tx.GetAttribute(path)))
            queues.append(q)
        (root / "reports").write_text(f"zcl {ep} {CLUSTER} 18010a{9 if tilt else 8:02x}002025\n")
        for q in queues:
            async with asyncio.timeout(6):
                while await q.get() != 3700:
                    pass
        # Shade Configuration global & lift direction are derived from the actual
        # adjusting/opening bits, independently of any command issued by Matter.
        (root / "reports").write_text(f"zcl {ep} 256 18010a02001807\n")
        async with asyncio.timeout(4):
            while await read(controllers[0], info.OperationalStatus) != (17 if tilt else 5):
                await asyncio.sleep(.05)
        for controller in controllers:
            assert await read(controller, position) == 3700
    finally:
        for sub in subscriptions:
            sub.Shutdown()

    ledger = root / "unicast.jsonl"
    def mark():
        return ledger.stat().st_size if ledger.exists() else 0

    def mutations(offset):
        if not ledger.exists(): return []
        with ledger.open("rb") as stream:
            stream.seek(offset)
            rows = [json.loads(line) for line in stream]
        return [(row["short"], row["endpoint"], row["cluster"], zcl[2:])
                for row in rows if (zcl := bytes.fromhex(row["zcl"]))[0]&3 == 1 or zcl[2] == 2]

    from chip.interaction_model import InteractionModelError, Status
    wrong_axis = (cover.Commands.GoToLiftPercentage(liftPercent100thsValue=5000) if tilt
                  else cover.Commands.GoToTiltPercentage(tiltPercent100thsValue=5000))
    start = mark()
    try:
        await controllers[0].SendCommand(node, ep, wrong_axis)
    except InteractionModelError as error:
        assert error.status == Status.UnsupportedCommand, error.status
    else:
        raise AssertionError("opposite-axis motion accepted")
    assert mutations(start) == []

    cases = [(cover.Commands.DownOrClose(), bytes([1]), 10000),
             (cover.Commands.UpOrOpen(), bytes([0]), 0),
             (cover.Commands.GoToTiltPercentage(tiltPercent100thsValue=7360) if tilt else cover.Commands.GoToLiftPercentage(liftPercent100thsValue=7360), bytes([8 if tilt else 5, 74]), 7400),
             (cover.Commands.StopMotion(), bytes([2]), None)]
    for n, (command, expected, requested) in enumerate(cases):
        start = mark()
        await controllers[n % 2].SendCommand(node, ep, command)
        sent = mutations(start)
        assert sent == [(ep,1,CLUSTER,expected)], (sent, expected)
        peer = controllers[(n + 1) % 2]
        async with asyncio.timeout(3):
            while True:
                observed = await read(peer, target)
                if requested is None:
                    if observed == await read(peer, position):
                        break
                elif observed == requested:
                    break
                await asyncio.sleep(.05)
    for bits in [8, 4, 0]:
        start = mark()
        response = await controllers[0].WriteAttribute(node, [(ep,info.Mode(bits))])
        assert all(int(row.Status) == 0 for row in response), response
        # A write is answered at once, and goes to the cover after that.
        async with asyncio.timeout(3):
            while not (sent := mutations(start)):
                await asyncio.sleep(.02)
        assert sent == [(ep,1,CLUSTER,bytes([2,23,0,0x18,bits]))], sent
        async with asyncio.timeout(3):
            while await read(controllers[1],info.Mode) != bits:
                await asyncio.sleep(.05)
        if bits == 4:
            start = mark()
            try:
                await controllers[1].SendCommand(node, ep, cover.Commands.UpOrOpen())
            except InteractionModelError as e:
                assert e.status == Status.Busy, e.status
            else:
                raise AssertionError("maintenance mode accepted motor movement")
            assert mutations(start) == []
    print(f"PASS cover {ep} (single-axis): two-fabric reports, motor direction, open/close/stop and exact Matter target and whole-percent Zigbee command, confirmed mode writes and maintenance refusal, one Zigbee mutation each", flush=True)


if __name__ == "__main__":
    import sys
    install(Path(sys.argv[1]))
