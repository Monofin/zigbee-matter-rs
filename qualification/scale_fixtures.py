"""Add synthetic sensor endpoints so a trial serves more endpoints than a real house.

The base fixture serves about 83 bridged endpoints. A household migration can
need more (Daniels: 152), so the scale phase adds ZMR_SCALE_ENDPOINTS sensors
and checks discovery, names, a whole-node subscription and label storage at
that size on both fabrics.
"""
import asyncio
import json
import os
import time

FIRST = 1000


def extra():
    return int(os.environ.get("ZMR_SCALE_ENDPOINTS", "0"))


def install(state):
    count = extra()
    if not count:
        return
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for i in range(count):
        ieee = f"5ca1e0000000{i:04x}"
        kind = ("temperature", "humidity")[i % 2]
        config["sources"].append(dict(ieee=ieee, endpoint=1, matter_endpoint=FIRST + i, kind=kind))
        config["endpoint_labels"][str(FIRST + i)] = f"Sensor {i}"
    path.write_text(json.dumps(config))


def label(ep):
    return f"Scale sensor {ep}"


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    config = json.loads((root / "state" / "bench.json").read_text())
    configured = {s["matter_endpoint"] for s in config["sources"]}
    synthetic = sorted(ep for ep in configured if ep >= FIRST)
    assert synthetic, "no synthetic scale endpoints configured"
    basic = C.BridgedDeviceBasicInformation
    for n, ctrl in enumerate(controllers):
        started = time.monotonic()
        await ctrl.number(node, synthetic[0])  # learn the endpoint numbers
        parts = (await ctrl.ReadAttribute(node, [(0, C.Descriptor.Attributes.PartsList)]))[0][C.Descriptor][C.Descriptor.Attributes.PartsList]
        assert configured <= set(parts), sorted(configured - set(parts))[:10]
        labels = await ctrl.ReadAttribute(node, [basic.Attributes.NodeLabel])
        # Only an endpoint with a configured name has the attribute.
        named = {int(ep) for ep in config["endpoint_labels"]}
        assert named == set(labels) - {0}, sorted(named ^ (set(labels) - {0}))[:10]
        serials = await ctrl.ReadAttribute(node, [basic.Attributes.SerialNumber])
        by_ep = {}
        for s in config["sources"]:
            by_ep.setdefault(s["matter_endpoint"], f'{s["ieee"]}-{s["endpoint"]:02x}')
        shared = [v for v in by_ep.values() if list(by_ep.values()).count(v) > 1]
        by_ep = {ep: f"{v}-{ep:x}" if v in shared else v for ep, v in by_ep.items()}
        wrong = [ep for ep in configured if serials[ep][basic][basic.Attributes.SerialNumber] != by_ep[ep]]
        assert not wrong, [(ep, serials[ep][basic][basic.Attributes.SerialNumber], by_ep[ep]) for ep in wrong[:5]]
        print(f"INFO controller {n}: SerialNumber is IEEE-endpoint on all {len(configured)} endpoints", flush=True)
        print(f"INFO controller {n}: {len(parts)} endpoints in PartsList, names read in {time.monotonic() - started:.1f}s", flush=True)
    if phase == "scale-only":
        started = time.monotonic()
        for ep in synthetic:
            await controllers[0].WriteAttribute(node, [(ep, basic.Attributes.NodeLabel(label(ep)))])
        print(f"INFO wrote {len(synthetic)} names in {time.monotonic() - started:.1f}s", flush=True)
    for ctrl in controllers:
        labels = await ctrl.ReadAttribute(node, [basic.Attributes.NodeLabel])
        wrong = [ep for ep in synthetic if labels[ep][basic][basic.Attributes.NodeLabel] != label(ep)]
        assert not wrong, wrong[:10]
    # A controller such as Apple Home subscribes to the whole node at once.
    subs = []
    try:
        for n, ctrl in enumerate(controllers):
            started = time.monotonic()
            sub = await ctrl.ReadAttribute(node, ["*"], reportInterval=(0, 30))
            subs.append(sub)
            primed = sub.GetAttributes()
            assert configured <= set(primed), sorted(configured - set(primed))[:10]
            print(f"INFO controller {n}: whole-node subscription primed {len(primed)} endpoints in {time.monotonic() - started:.1f}s", flush=True)
        # Values still flow while both subscriptions are open.
        loop = asyncio.get_running_loop()
        seen = asyncio.Event()
        def update(path, tx):
            if path.Path.EndpointId == 50:
                loop.call_soon_threadsafe(seen.set)
        subs[0].SetAttributeUpdateCallback(update)
        # The last reading survives the restart, so the check after it needs another.
        reading = 1999 if phase == "scale-only" else 2099
        body = bytes([0x18, 1, 0x0a, 0, 0, 0x29]) + reading.to_bytes(2, "little")
        (root / "reports").write_text(f"zcl 50 1026 {body.hex()}\n")
        async with asyncio.timeout(10):
            await seen.wait()
    finally:
        for sub in subs:
            sub.Shutdown()
    total = len(configured)
    print(f"PASS {phase}: {total} bridged endpoints discovered, named and subscribed on both fabrics" +
          (", names written" if phase == "scale-only" else ", names kept across restart"), flush=True)
