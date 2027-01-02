"""One two-axis Zigbee blind, controlled through both native Matter fabrics.

The fixture motor reports its positions independently. Accepting a command
records a target; it does not manufacture an arrival report.
"""
import asyncio
import json

SHORT = 24
EP = 180
CLUSTER = 0x0102
STATE = "combined-cover-values.json"


def values(root):
    path = root / STATE
    return json.loads(path.read_text()) if path.exists() else dict(lift=31, tilt=67, status=1)


def store(root, **updates):
    state = values(root)
    state.update(updates)
    temporary = root / (STATE + ".tmp")
    temporary.write_text(json.dumps(state))
    temporary.replace(root / STATE)
    return state


def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    ieee = f"{0x1122334455660000 + SHORT:016x}"
    rows = [dict(event="target", ieee=ieee, short=SHORT, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1,
                 descriptor=dict(profile=260, device=0x202, version=0,
                                 servers=[0x100, CLUSTER], clients=[]))]
    for cluster, attr, ty, value in [(CLUSTER, 0, 0x30, 8), (CLUSTER, 7, 0x18, 0x19),
                                    (CLUSTER, 8, 0x20, 31), (CLUSTER, 9, 0x20, 67),
                                    (CLUSTER, 23, 0x18, 0), (0x100, 2, 0x18, 1)]:
        rows.append(dict(event="attribute", sequence=3, endpoint=1, cluster=cluster,
                         attribute=attr, result="value", data_type=ty, bytes=[value]))
    rows += [dict(event="cover_commands_reviewed", endpoint=1, commands=[5, 8]), dict(event="finished")]
    name = "combined-cover.jsonl"
    (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **row)) + "\n" for row in rows))
    config["sources"].append(dict(ieee=ieee, endpoint=1, matter_endpoint=EP,
                                  interview=name, kind=dict(position_aware_cover="tilt_blind_lift_and_tilt")))
    path.write_text(json.dumps(config))
    store(state, lift=31, tilt=67, status=1)


def attribute(peers, short, endpoint, cluster, attr):
    assert short == SHORT
    if (short, endpoint, cluster, attr) in peers.values:
        return peers.values[short, endpoint, cluster, attr]
    state = values(peers.directory)
    readings = {(CLUSTER, 0): (0x30, 8), (CLUSTER, 7): (0x18, 0x19),
                (CLUSTER, 8): (0x20, state["lift"]), (CLUSTER, 9): (0x20, state["tilt"]),
                (CLUSTER, 23): (0x18, 0), (0x100, 2): (0x18, state["status"])}
    reading = readings.get((cluster, attr))
    return (reading[0], bytes([reading[1]])) if reading else None


def report_frames(short, endpoint, state):
    from fixture_radio import incoming
    position = bytes([0x18, 0x73, 10, 8, 0, 0x20, state["lift"], 9, 0, 0x20, state["tilt"]])
    status = bytes([0x18, 0x74, 10, 2, 0, 0x18, state["status"]])
    return [incoming(short, endpoint, CLUSTER, position), incoming(short, endpoint, 0x100, status)]


def command(peers, short, endpoint, seq, cmd, body):
    from fixture_radio import incoming
    assert short == SHORT
    marker = peers.directory / "combined-cover-response"
    response = marker.read_text().strip() if marker.exists() else "ack"
    marker.unlink(missing_ok=True)
    if response == "refuse":
        return [incoming(short, endpoint, CLUSTER, bytes([0x18, seq, 11, cmd, 1]))]
    assert cmd in (0, 1, 2, 5, 8), cmd
    assert len(body) == (1 if cmd in (5, 8) else 0), body
    targets = {}
    if cmd in (0, 1):
        targets = dict(lift=0 if cmd == 0 else 100, tilt=0 if cmd == 0 else 100)
    elif cmd in (5, 8):
        assert body[0] <= 100
        targets["lift" if cmd == 5 else "tilt"] = body[0]
    state = store(peers.directory, status=1 if cmd == 2 else 3)
    if response == "arrive-without-ack":
        state = store(peers.directory, status=1, **targets)
        return report_frames(short, endpoint, state)
    if response == "drop":
        return []
    return [incoming(short, endpoint, CLUSTER, bytes([0x18, seq, 11, cmd, 0]))]


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import InteractionModelError
    cover = C.WindowCovering
    attrs = cover.Attributes
    lift, tilt = attrs.CurrentPositionLiftPercent100ths, attrs.CurrentPositionTiltPercent100ths
    lift_target, tilt_target = attrs.TargetPositionLiftPercent100ths, attrs.TargetPositionTiltPercent100ths
    async def read(ctrl, attr):
        return (await ctrl.ReadAttribute(node, [(EP, attr)]))[EP][cover][attr]
    async def both(attr, expected):
        for ctrl in controllers:
            try:
                async with asyncio.timeout(5):
                    while (value := await read(ctrl, attr)) != expected:
                        await asyncio.sleep(.025)
            except TimeoutError:
                raise AssertionError((attr.__name__, value, expected)) from None
    def physical(**updates):
        state = store(root, **updates)
        position = bytes([0x18, 0x73, 10, 8, 0, 0x20, state["lift"], 9, 0, 0x20, state["tilt"]])
        status = bytes([0x18, 0x74, 10, 2, 0, 0x18, state["status"]])
        (root / "reports").write_text(f"zcl {SHORT} {CLUSTER} {position.hex()}\nzcl {SHORT} 256 {status.hex()}\n")
    def mutations():
        ledger = root / "unicast.jsonl"
        rows = [json.loads(line) for line in ledger.read_text().splitlines()] if ledger.exists() else []
        return [bytes.fromhex(r["zcl"])[2:] for r in rows if r["short"] == SHORT
                and r["cluster"] == CLUSTER
                and ((bytes.fromhex(r["zcl"])[0] & 3) == 1 or bytes.fromhex(r["zcl"])[2] == 2)]

    for ctrl in controllers:
        assert await read(ctrl, attrs.Type) == 8
        assert await read(ctrl, attrs.FeatureMap) == 0x17
        assert set(await read(ctrl, attrs.AcceptedCommandList)) == {0, 1, 2, 5, 8}
    physical(lift=32, tilt=68, status=1)
    await both(lift, 3200)
    await both(tilt, 6800)
    await both(attrs.OperationalStatus, 0)

    queues, subscriptions = [], []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            for attr, expected in ((lift, 3300), (tilt, 6900)):
                queue = asyncio.Queue()
                sub = await ctrl.ReadAttribute(node, [(EP, attr)], reportInterval=(0, 2), keepSubscriptions=True)
                sub.SetAttributeUpdateCallback(lambda path, tx, q=queue:
                    loop.call_soon_threadsafe(q.put_nowait, tx.GetAttribute(path)))
                subscriptions.append(sub)
                queues.append((queue, expected))
        physical(lift=33, tilt=69, status=1)
        for queue, expected in queues:
            async with asyncio.timeout(5):
                while await queue.get() != expected:
                    pass
    finally:
        for sub in subscriptions:
            sub.Shutdown()

    for ctrl, cmd, wire, target, value, other, unchanged in [
        (controllers[0], cover.Commands.GoToLiftPercentage(liftPercent100thsValue=7360), bytes([5, 74]), lift_target, 7400, tilt, 6900),
        (controllers[1], cover.Commands.GoToTiltPercentage(tiltPercent100thsValue=2100), bytes([8, 21]), tilt_target, 2100, lift, 3300),
    ]:
        before = len(mutations())
        await ctrl.SendCommand(node, EP, cmd)
        assert mutations()[before:] == [wire]
        await both(target, value)
        await both(other, unchanged)
    # Global adjusting/direction cannot identify two motors, and must not
    # become an opening-both bitmap: the node works each axis out from its
    # target and position. The lift closes to 74 and the tilt opens to 21;
    # the overall motion is the lift's (App 5.3.5.3.1).
    physical(lift=34, tilt=70, status=7)
    await both(lift, 3400)
    await both(attrs.OperationalStatus, 2 | 2 << 2 | 1 << 4)
    physical(lift=35, tilt=71, status=1)
    await both(lift, 3500)
    await both(attrs.OperationalStatus, 0)

    # OPEN/CLOSE/STOP each concern both axes, but are one physical command.
    for index, (cmd, wire, target) in enumerate([
        (cover.Commands.UpOrOpen(), bytes([0]), 0),
        (cover.Commands.DownOrClose(), bytes([1]), 10000),
    ]):
        before = len(mutations())
        await controllers[index].SendCommand(node, EP, cmd)
        assert mutations()[before:] == [wire]
        await both(lift_target, target)
        await both(tilt_target, target)
    before = len(mutations())
    await controllers[0].SendCommand(node, EP, cover.Commands.StopMotion())
    assert mutations()[before:] == [bytes([2])]
    await both(lift_target, 3500)
    await both(tilt_target, 7100)
    await both(attrs.OperationalStatus, 0)

    # Motor reversal is installed by the physical device. Percent-closed inputs
    # retain their orientation; the bridge must not invert them a second time.
    result = await controllers[0].WriteAttribute(node, [(EP, attrs.Mode(1))])
    assert all(int(r.Status) == 0 for r in result), result
    await both(attrs.Mode, 1)  # answered at once, and in the motor after that
    before = len(mutations())
    await controllers[1].SendCommand(node, EP, cover.Commands.GoToTiltPercentage(tiltPercent100thsValue=4600))
    assert mutations()[before:] == [bytes([8, 46])]
    result = await controllers[0].WriteAttribute(node, [(EP, attrs.Mode(0))])
    assert all(int(r.Status) == 0 for r in result), result
    await both(attrs.Mode, 0)  # answered at once, and in the motor after that

    for cmd in (cover.Commands.GoToLiftPercentage(liftPercent100thsValue=10001),
                cover.Commands.GoToTiltPercentage(tiltPercent100thsValue=10001)):
        before = len(mutations())
        try:
            await controllers[0].SendCommand(node, EP, cmd)
        except InteractionModelError:
            pass
        else:
            raise AssertionError("out-of-range combined cover control accepted")
        assert len(mutations()) == before

    for response in ("refuse", "drop", "arrive-without-ack"):
        (root / "combined-cover-response").write_text(response)
        before = len(mutations())
        try:
            await controllers[1].SendCommand(node, EP, cover.Commands.GoToLiftPercentage(liftPercent100thsValue=4200))
        except (InteractionModelError, TimeoutError):
            pass
        else:
            raise AssertionError("unacknowledged combined motor action succeeded")
        assert mutations()[before:] == [bytes([5, 42])]
        if response == "arrive-without-ack":
            # Post-failure reconciliation may read the same real arrival, but
            # must neither retry the motor nor restore its old position.
            await both(lift, 4200)
    physical(lift=43, tilt=255, status=1)
    await both(lift, 4300)
    await both(tilt, NullValue)
    physical(lift=44, tilt=72, status=1)
    await both(lift, 4400)
    await both(tilt, 7200)
    await both(attrs.OperationalStatus, 0)
    print(f"PASS {phase} combined cover: lift/tilt commands and reports on two fabrics; independent targets; open/close/stop; reversal; unknown axis/motion; refused/lost ACK without replay; restart phase", flush=True)
