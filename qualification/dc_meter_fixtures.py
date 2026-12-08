"""Standard DC instrument, deliberately independent of the AC fixture.

Accuracy is synthetic. Device capability, signed readings and all DC scales
arrive through the serial peer; the Matter side never receives pre-scaled data.
"""
import asyncio
import json

SHORT, EP, CLUSTER = 30, 203, 0x0B04
STATE = "dc-meter-values.json"
QUANTITIES = (("voltage", 4, 1, 0x100, 0x200),
              ("active_current", 5, 2, 0x103, 0x202),
              ("active_power", 8, 5, 0x106, 0x204))
ACCURACY = dict(minimum=-100_000_000, maximum=100_000_000, fixed_max=100)


def baseline():
    return {"0": [0x1b, 0x40], "256": [0x29, 481], "259": [0x29, -235],
            "262": [0x29, -1130], "512": [0x21, 1], "513": [0x21, 10],
            "514": [0x21, 1], "515": [0x21, 100], "516": [0x21, 1], "517": [0x21, 10]}


def save(root, values, **faults):
    path = root / STATE
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(dict(values=values, **faults)))
    temporary.replace(path)


def install(root):
    path = root / "bench.json"
    config = json.loads(path.read_text())
    ieee = f"{0x1122334455660000 + SHORT:016x}"
    interview = "dc-meter.jsonl"
    rows = [dict(event="target", ieee=ieee, short=SHORT, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1,
                 descriptor=dict(profile=260, device=0x0053, version=0, servers=[CLUSTER], clients=[])),
            dict(event="finished")]
    (root / interview).write_text("".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in rows))
    for name, *_ in QUANTITIES:
        config["sources"].append(dict(ieee=ieee, endpoint=1, matter_endpoint=EP, interview=interview,
            kind=dict(electrical_measurement=dict(quantity=name, power_mode="dc", accuracy=ACCURACY))))
    path.write_text(json.dumps(config))
    save(root, baseline())


def encode(ty, value):
    widths = {0x1b: 4, 0x21: 2, 0x29: 2}
    return bytes([ty]) + value.to_bytes(widths[ty], "little", signed=ty == 0x29)


def read(peers, short, endpoint, cluster, seq, body):
    from fixture_radio import incoming
    assert short == SHORT and cluster == CLUSTER and len(body) % 2 == 0
    path = peers.directory / STATE
    state = json.loads(path.read_text()) if path.exists() else dict(values=baseline())
    request = [int.from_bytes(body[i:i + 2], "little") for i in range(0, len(body), 2)]
    with (peers.directory / "dc-meter-reads.jsonl").open("a") as out:
        print(json.dumps(request), file=out)
    if state.get("drop"):
        return []
    response = bytearray([0x18, seq, 1])
    for attr in request:
        if attr in state.get("omit", []):
            continue
        value = state["values"].get(str(attr))
        record = attr.to_bytes(2, "little") + (b"\x00" + encode(*value) if value else b"\x86")
        response.extend(record)
        if attr in state.get("duplicate", []):
            response.extend(record)
    return [incoming(short, endpoint, cluster, bytes(response))]


def trigger(root, values):
    raw = bytes([0x18, 0x69, 10]) + b"".join(sample.to_bytes(2, "little") + encode(*values[str(sample)])
                                            for _, _, _, sample, _ in QUANTITIES)
    (root / "reports").write_text(f"zcl {SHORT} {CLUSTER} {raw.hex()}\n")


def expected(values):
    result = {}
    for _, attr, _, sample, ratio in QUANTITIES:
        numerator = values[str(sample)][1] * values[str(ratio)][1] * 1000
        denominator = values[str(ratio + 1)][1]
        result[attr] = (-1 if numerator < 0 else 1) * ((abs(numerator) + denominator // 2) // denominator)
    return result


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.clusters.Attribute import ValueDecodeFailure
    from capture_ha_inputs import json_value
    P = C.ElectricalPowerMeasurement
    attrs = {4: P.Attributes.Voltage, 5: P.Attributes.ActiveCurrent, 8: P.Attributes.ActivePower}
    async def value(ctrl, attr):
        return (await ctrl.ReadAttribute(node, [(EP, attrs[attr])]))[EP][P][attrs[attr]]
    async def both(wanted):
        for ctrl in controllers:
            async with asyncio.timeout(6):
                while any([await value(ctrl, attr) != want for attr, want in wanted.items()]):
                    await asyncio.sleep(.025)
    def update(values, **faults):
        save(root, values, **faults)
        trigger(root, values)
    values = baseline()
    update(values)
    await both(expected(values))
    for ctrl in controllers:
        row = (await ctrl.ReadAttribute(node, [(EP, P)]))[EP][P]
        assert row[P.Attributes.FeatureMap] == 1 and row[P.Attributes.PowerMode] == 1
        assert row[P.Attributes.NumberOfMeasurementTypes] == 3
        assert {a for a in row[P.Attributes.AttributeList] if a < 0xfff8} == {0, 1, 2, 4, 5, 8}
        assert {int(a.measurementType) for a in row[P.Attributes.Accuracy]} == {1, 2, 5}
    subscriptions, queues = [], []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            queue = asyncio.Queue()
            sub = await ctrl.ReadAttribute(node, [(EP, attr) for attr in attrs.values()], reportInterval=(0, 2), keepSubscriptions=True)
            sub.SetAttributeUpdateCallback(lambda path, tx, q=queue: loop.call_soon_threadsafe(q.put_nowait, (path.AttributeType.attribute_id, tx.GetAttribute(path))))
            subscriptions.append(sub)
            queues.append(queue)
        for _, _, _, sample, _ in QUANTITIES:
            values[str(sample)][1] += 3
        update(values)
        wanted = expected(values)
        for queue in queues:
            seen = set()
            async with asyncio.timeout(6):
                while len(seen) < len(wanted):
                    attr, sample = await queue.get()
                    if sample == wanted.get(attr):
                        seen.add(attr)
    finally:
        for sub in subscriptions:
            sub.Shutdown()
    for faults, changes, unknown in [
        ({}, {0: [0x1b, 8]}, (4, 5, 8)),
        ({}, {0x100: [0x29, -32768]}, (4,)),
        ({}, {0x103: [0x21, 235]}, (5,)),
        ({}, {0x205: [0x21, 0]}, (8,)),
        (dict(omit=[0x200]), {}, (4,)),
        (dict(duplicate=[0x202]), {}, (5,)),
        # A lost response is not a network event: the last physical reading
        # stays until the meter reports otherwise.
        (dict(drop=True), {}, ()),
    ]:
        values = baseline()
        values.update({str(k): v for k, v in changes.items()})
        print(f"dc meter case {faults} {changes}", flush=True)
        update(values, **faults)
        if not unknown:
            await asyncio.sleep(4.5)  # Past the bench's old four-second freshness.
        await both({a: NullValue for a in unknown} if unknown else expected(baseline()))
        values = baseline()
        update(values)
        await both(expected(values))
    captures, wants = [], []
    paths = [(0, C.Descriptor), (0, C.BasicInformation), (1, C.Descriptor)] + [(EP, cl) for cl in (C.Descriptor, C.BridgedDeviceBasicInformation, P, C.PowerTopology)]
    for changed in (False, True):
        values = baseline()
        for _, _, _, sample, _ in QUANTITIES:
            values[str(sample)][1] += 5 * changed
        update(values)
        await both(expected(values))
        row = await controllers[0].ReadAttribute(node, paths)
        captures.append({f"{ep}/{cl.id}/{attr.attribute_id}": json_value(v)
            for ep, clusters in row.items() for cl, entries in clusters.items() for attr, v in entries.items()
            if hasattr(attr, "attribute_id") and not isinstance(v, ValueDecodeFailure)})
        wants.append({f"{EP}/144/{attr}": v for attr, v in expected(values).items()})
    (root / f"ha-dc-meters-{phase}.json").write_text(json.dumps(dict(node_id=node, snapshots=captures, expected=wants), indent=2))
    reads = [json.loads(line) for line in (root / "dc-meter-reads.jsonl").read_text().splitlines()]
    allowed = {tuple(sorted((0, sample, ratio, ratio + 1))) for _, _, _, sample, ratio in QUANTITIES}
    # Quantities may share a read, but only as whole sample+ratio+capability sets.
    def whole_sets(attrs):
        parts = [set(a) for a in allowed if set(a) <= set(attrs)]
        return len(attrs) <= 8 and len(set(attrs)) == len(attrs) and set().union(*parts) == set(attrs)
    assert reads and all(whole_sets(attrs) for attrs in reads), [a for a in reads if not whole_sets(a)]
    print(f"PASS {phase} DC meter: exact DC metadata, signed independent scaled readings, two-fabric subscriptions, invalid/missing operands and recovery; native HA capture", flush=True)
