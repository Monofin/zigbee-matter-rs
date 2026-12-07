"""Interviewed motion profiles, exercised through independent Matter controllers."""
import asyncio
import json


PROFILES = (
    (520, "TUYATEC-b5g40alm", "RH3040", 1026, [0, 1, 0x500], []),
    (521, "_TZ3000_otvn3lne", "TS0202", 1026, [0, 1, 0x500], [6]),
    (522, "IKEA of Sweden", "TRADFRI motion sensor", 2128, [0, 1], [6, 8]),
    (523, "LUMI", "lumi.motion.ac02", 263, [0, 0xfcc0], []),
    (524, "_TYZB01_jytabjkb", "TS0202", 1026, [0, 1, 0x500], []),
)


def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for ep, maker, model, device, servers, clients in PROFILES:
        ieee = f"{0x1122334455660000 + ep:016x}"
        rows = [
            dict(event="target", ieee=ieee, short=ep, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1,
                 descriptor=dict(profile=260, device=device, version=1, servers=servers, clients=clients)),
        ]
        for attr, value in [(4, maker), (5, model)]:
            rows.append(dict(event="attribute", sequence=3, endpoint=1, cluster=0, attribute=attr,
                             result="value", data_type=0x42, bytes=[len(value), *value.encode()]))
        rows.append(dict(event="finished"))
        name = f"motion-{ep}.jsonl"
        (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in rows))
        source = dict(kind={"occupancy": "pir"}, endpoint=1, matter_endpoint=ep, ieee=ieee, interview=name)
        if ep == 524:
            source["motion_hold_seconds"] = 1
        config["sources"].append(source)
    path.write_text(json.dumps(config))


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Attribute import ValueDecodeFailure

    occupancy = C.OccupancySensing
    attr = occupancy.Attributes.Occupancy

    def inject(command):
        (root / "reports").write_text(command + "\n")

    async def both(ep, expected):
        for ctrl in controllers:
            async with asyncio.timeout(4):
                while True:
                    result = await ctrl.ReadAttribute(node, [(ep, attr)])
                    value = result[ep][occupancy][attr]
                    matches = isinstance(value, ValueDecodeFailure) if expected is None else value == expected
                    if matches:
                        break
                    await asyncio.sleep(.04)

    # Landing issues notifications, while Kitchen can use an attribute report.
    inject("520 33 1280 1")
    inject("521 1 1280 0")
    await both(520, 1)
    await both(521, 1)
    inject("520 36 1280 1")  # restore plus tamper; occupancy must clear
    inject("521 0 1280 0")
    await both(520, 0)
    await both(521, 0)

    # This is a client-to-server lamp command. Only the reviewed source can
    # turn it into occupancy. Nothing is transmitted to a lamp.
    inject("zcl 522 6 1101420014000000")  # two seconds
    await both(522, 1)
    subs = []
    try:
        loop = asyncio.get_running_loop()
        clears = [asyncio.Event() for _ in controllers]
        for ctrl, clear in zip(controllers, clears):
            sub = await ctrl.ReadAttribute(node, [(522, attr)], reportInterval=(0, 3))
            subs.append(sub)
            def changed(path, transaction, event=clear):
                if transaction.GetAttribute(path) == 0:
                    loop.call_soon_threadsafe(event.set)
            sub.SetAttributeUpdateCallback(changed)
        await asyncio.sleep(1.1)
        inject("zcl 522 6 1102420014000000")
        await asyncio.sleep(1.05)
        await both(522, 1)  # original deadline has passed
        assert not any(clear.is_set() for clear in clears)
        async with asyncio.timeout(4):
            await asyncio.gather(*(clear.wait() for clear in clears))
        await both(522, 0)
    finally:
        for sub in subs:
            sub.Shutdown()

    # Sensor-configured one second plus the profile's two-second allowance.
    inject("zcl 523 64704 1c5f11010a02012001")
    inject("zcl 523 64704 1c5f11020a12012364000100")
    await both(523, 1)
    await both(523, 0)
    inject("524 1 1280 1")
    await both(524, 1)
    await both(524, 0)

    # Rejoin at the same address while an implicit clear is pending.
    inject("zcl 522 6 110342000a000000")
    await both(522, 1)
    inject("member 522 0 3")
    await both(522, None)
    await asyncio.sleep(1.1)
    await both(522, None)
    inject("zcl 522 6 1104420005000000")
    await both(522, 1)
    await both(522, 0)
    print(f"PASS {phase} motion: reported IAS restores, retriggered IKEA hold, Aqara pulse, timed IAS, rejoin cancellation on two fabrics", flush=True)
