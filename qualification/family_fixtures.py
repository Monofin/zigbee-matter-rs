"""Standard cell sizes and reviewed completed button gestures, through Matter."""
import asyncio
import json

BATTERIES = [(530, 3, 2, "AA"), (531, 4, 1, "AAA"), (532, 5, 3, "C"), (533, 6, 4, "D")]
BUTTONS = [(534, 534, 1, "eWeLink", "SNZB-01P", 0, [0, 1], [6]),
           (535, 535, 1, "IKEA of Sweden", "SOMRIG shortcut button", 6, [0, 0xfc80], [0xfc80]),
           (536, 535, 2, "IKEA of Sweden", "SOMRIG shortcut button", 6, [0, 0xfc80], [0xfc80])]


def install(state):
    manifest = state / "bench.json"
    config = json.loads(manifest.read_text())

    def source(ep, short, source_ep, kind, servers, clients, device, attributes, **settings):
        ieee = f"{0x1122334455660000 + short:016x}"
        name = f"family-{ep}.jsonl"
        rows = [dict(event="target", ieee=ieee, short=short, identity_source="announcement"),
                dict(event="active_endpoints", sequence=1, endpoints=[source_ep]),
                dict(event="simple_descriptor", sequence=2, endpoint=source_ep, descriptor=dict(
                    profile=0x104, device=device, version=0, servers=servers, clients=clients))]
        rows += [dict(event="attribute", sequence=3, endpoint=source_ep, cluster=cluster,
                      attribute=attribute, result="value", data_type=ty, bytes=raw)
                 for cluster, attribute, ty, raw in attributes]
        rows.append(dict(event="finished"))
        (state/name).write_text("".join(json.dumps(dict(unix_ms=0, **row))+"\n" for row in rows))
        config["sources"].append(dict(ieee=ieee, endpoint=source_ep, matter_endpoint=ep,
            kind=kind, interview=name, **settings))

    for ep, size, _, _ in BATTERIES:
        source(ep, ep, 1, "temperature", [0,1,0x402], [], 0x302,
            [(0,7,0x30,[3]), (1,0x31,0x30,[size]), (1,0x33,0x20,[2]),
             (1,0x35,0x18,[15]), (1,0x3e,0x1b,[0,0,0,0]), (1,0x20,0x20,[30]), (1,0x21,0x20,[200])],
            battery="user_replaceable_primary")
    for ep, short, source_ep, maker, model, device, servers, clients in BUTTONS:
        attrs = [(0, attr, 0x42, [len(text), *text.encode()]) for attr,text in [(4,maker),(5,model)]]
        source(ep, short, source_ep, "button", servers, clients, device, attrs)
    manifest.write_text(json.dumps(config))


async def verify(controllers, node, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    attr = C.PowerSource.Attributes

    async def read(ctrl, ep, member):
        data = await ctrl.ReadAttribute(node, [(ep, member)])
        cluster = C.PowerSource if member.cluster_id == 0x2f else C.Switch
        return data[ep][cluster][member]

    async def wait(ep, member, expected):
        async with asyncio.timeout(4):
            for ctrl in controllers:
                while await read(ctrl, ep, member) != expected:
                    await asyncio.sleep(.04)

    for ep, _, designation, name in BATTERIES:
        for ctrl in controllers:
            assert await read(ctrl, ep, attr.BatCommonDesignation) == designation
            assert await read(ctrl, ep, attr.BatQuantity) == 2
            assert await read(ctrl, ep, attr.BatReplaceability) == 2
            assert await read(ctrl, ep, attr.BatReplacementDescription) == f"{name} primary cell"
            assert await read(ctrl, ep, attr.FeatureMap) == 10
        (root/"reports").write_text(f"zcl {ep} 1 18010a210020633e001b01000000\n")
        await wait(ep, attr.BatPercentRemaining, 99)
        await wait(ep, attr.BatChargeLevel, 2)
        await wait(ep, attr.BatReplacementNeeded, True)
        (root/"reports").write_text(f"zcl {ep} 1 18020a210020ff\n")
        await wait(ep, attr.BatPercentRemaining, NullValue)

    loop = asyncio.get_running_loop()
    subscriptions, queues = [], []
    try:
        for ctrl in controllers:
            queue = asyncio.Queue()
            historical = await ctrl.ReadEvent(node, [(ep, C.Switch, True) for ep, *_ in BUTTONS])
            baseline = max((event.Header.EventNumber for event in historical), default=-1)
            sub = await ctrl.ReadEvent(node, [(ep, C.Switch, True) for ep, *_ in BUTTONS],
                reportInterval=(0, 2), keepSubscriptions=True)
            def event_received(event, tx, q=queue, after=baseline):
                if event.Header.EventNumber > after:
                    loop.call_soon_threadsafe(q.put_nowait, event)
            sub.SetEventUpdateCallback(event_received)
            subscriptions.append(sub)
            queues.append(queue)
        for ep, short, source_ep, _, _, _, _, _ in BUTTONS:
            commands = [(6, "110102", C.Switch.Events.MultiPressComplete.event_id, 1), (6, "110201", C.Switch.Events.MultiPressComplete.event_id, 2), (6, "110300", C.Switch.Events.LongRelease.event_id, None)] if ep == 534 else [
                (0xfc80, "157c11010300", C.Switch.Events.MultiPressComplete.event_id, 1), (0xfc80, "157c11020600", C.Switch.Events.MultiPressComplete.event_id, 2),
                (0xfc80, "157c11030400", C.Switch.Events.LongRelease.event_id, None)]
            if ep != 534:
                # InitialPress/LongPress from the physical decoder do not become
                # independent completed actions. The release below supplies one.
                for frame in ["157c11000100", "157c11000200"]:
                    (root/"reports").write_text(f"zcl-to {short} {source_ep} 5 64640 {frame}\n")
                    await asyncio.sleep(.08)
                assert all(queue.empty() for queue in queues)
            for cluster, body, event_id, count in commands:
                (root/"reports").write_text(f"zcl-to {short} {source_ep} {5 if cluster == 0xfc80 else 1} {cluster} {body}\n")
                for queue in queues:
                    events = []
                    async with asyncio.timeout(4):
                        while True:
                            event = await queue.get()
                            assert event.Header.EndpointId == ep, event
                            events.append(event.Header.EventId)
                            if event.Header.EventId == event_id:
                                if count is not None:
                                    assert event.Data.totalNumberOfPressesCounted == count
                                break
                    assert events == ([C.Switch.Events.InitialPress.event_id, C.Switch.Events.MultiPressComplete.event_id] if count is not None else [C.Switch.Events.InitialPress.event_id, C.Switch.Events.LongPress.event_id, C.Switch.Events.LongRelease.event_id]), events
                for ctrl in controllers:
                    assert await read(ctrl, ep, C.Switch.Attributes.CurrentPosition) == 0
        print("PASS family breadth: AA/AAA/C/D metadata and live alarms; SONOFF and both SOMRIG buttons, completed single/double/hold on both fabrics", flush=True)
    finally:
        for sub in subscriptions:
            sub.Shutdown()
