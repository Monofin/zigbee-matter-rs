"""Typed electrical quantities and both energy directions from one instrument.

All calibration values here belong to a synthetic instrument. They are not
manufacturer accuracy claims for household products.
"""
import asyncio
import json

SHORT = 29
EP = 200
POWER = 0x0B04
ENERGY = 0x0702
STATE = "typed-meter-values.json"
# quantity, Matter attribute, measurement type, Zigbee sample, multiplier/divisor
QUANTITIES = (
    ("active_power", 8, 5, 0x050B, 0x0604, 0x0605),
    ("reactive_power", 9, 6, 0x050E, 0x0604, 0x0605),
    ("apparent_power", 10, 7, 0x050F, 0x0604, 0x0605),
    ("rms_voltage", 11, 8, 0x0505, 0x0600, 0x0601),
    ("rms_current", 12, 9, 0x0508, 0x0602, 0x0603),
    ("frequency", 14, 11, 0x0300, 0x0400, 0x0401),
    ("power_factor", 17, 12, 0x0510, None, None),
)
ENERGY_ACCURACY = dict(minimum=0, maximum=1 << 60, fixed_max=107)
WIDTHS = {0x20: 1, 0x21: 2, 0x22: 3, 0x25: 6, 0x28: 1, 0x29: 2, 0x30: 1}
PHASES = (("a", EP, 0), ("b", EP + 1, 0x400), ("c", EP + 2, 0x500))


def quantities(phase="a"):
    offset = next(offset for name, _, offset in PHASES if name == phase)
    return tuple((name, matter, ty, sample + (offset if sample >= 0x500 else 0), multiplier, divisor)
                 for name, matter, ty, sample, multiplier, divisor in QUANTITIES
                 if phase == "a" or name != "frequency")


def calibration(index):
    if QUANTITIES[index][0] == "power_factor":
        return dict(minimum=-10000, maximum=10000, fixed_max=100)
    return dict(minimum=-5_000_000_000 if index < 2 else 0,
                maximum=5_000_000_000 if index < 3 else 1_000_000,
                fixed_max=101 + index)


def baseline():
    result = {str(POWER): {
        str(0x0604): [0x21, 3], str(0x0605): [0x21, 2],
        str(0x0600): [0x21, 1], str(0x0601): [0x21, 10],
        str(0x0602): [0x21, 1], str(0x0603): [0x21, 1000],
        str(0x0400): [0x21, 1], str(0x0401): [0x21, 100],
        str(0x050B): [0x29, -1234], str(0x050E): [0x29, 345],
        str(0x050F): [0x21, 2222], str(0x0505): [0x21, 2301],
        str(0x0508): [0x21, 1234], str(0x0300): [0x21, 4999],
        str(0x0510): [0x28, -90],
    }, str(ENERGY): {str(0x0300): [0x30, 0], str(0x0301): [0x22, 13],
                    str(0x0302): [0x22, 4], "0": [0x25, 0x100000001],
                    "1": [0x25, 0x10000000A]}}
    for phase, _, offset in PHASES[1:]:
        # Different readings on every phase prevent a reused A sample from
        # passing as phase B/C. Formatting ratios are shared, as Zigbee defines.
        raws = (-200, 300, 400, 2310, 800) if phase == "b" else (-300, -400, 500, 2280, 600)
        for row, raw in zip(QUANTITIES, raws):
            sample = row[3]
            result[str(POWER)][str(sample + offset)] = [0x29 if sample in (0x50B, 0x50E) else 0x21, raw]
        result[str(POWER)][str(0x0510 + offset)] = [0x28, 85 if phase == "b" else -70]
    return result


def save(root, values, **faults):
    path = root / STATE
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(dict(values=values, **faults)))
    temporary.replace(path)


def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    ieee = f"{0x1122334455660000 + SHORT:016x}"
    rows = [dict(event="target", ieee=ieee, short=SHORT, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1,
                 descriptor=dict(profile=260, device=0x0053, version=0,
                                 servers=[POWER, ENERGY], clients=[])), dict(event="finished")]
    name = "typed-meter.jsonl"
    (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in rows))
    for phase, endpoint, _ in PHASES:
        kinds = [dict(electrical_measurement=dict(quantity=row[0], accuracy=calibration(QUANTITIES.index(next(q for q in QUANTITIES if q[0] == row[0])))))
                 for row in quantities(phase)]
        if phase == "a":
            kinds += [dict(cumulative_imported_energy=ENERGY_ACCURACY),
                      dict(cumulative_exported_energy=ENERGY_ACCURACY)]
        for kind in kinds:
            source = dict(ieee=ieee, endpoint=1, matter_endpoint=endpoint, interview=name, kind=kind)
            if phase != "a":
                source["phase"] = phase
            config["sources"].append(source)
    path.write_text(json.dumps(config))
    save(state, baseline())


def encode(ty, value):
    return bytes([ty]) + value.to_bytes(WIDTHS[ty], "little", signed=ty in (0x28, 0x29))


def read(peers, short, endpoint, cluster, seq, body):
    """Complete read-response hook; the caller has already logged the request."""
    from fixture_radio import incoming
    assert short == SHORT and cluster in (POWER, ENERGY) and len(body) % 2 == 0
    request = [int.from_bytes(body[i:i + 2], "little") for i in range(0, len(body), 2)]
    path = peers.directory / STATE
    state = json.loads(path.read_text()) if path.exists() else dict(values=baseline())
    with (peers.directory / "typed-meter-reads.jsonl").open("a") as log:
        print(json.dumps(dict(cluster=cluster, attrs=request, sequence=seq)), file=log)
    if cluster in state.get("drop", []):
        return []
    result = bytearray([0x18, seq, 1])
    for attr in request:
        key = f"{cluster}/{attr}"
        if key in state.get("omit", []):
            continue
        entry = state["values"].get(str(cluster), {}).get(str(attr))
        record = attr.to_bytes(2, "little") + (b"\x00" + encode(*entry) if entry else b"\x86")
        result.extend(record)
        if key in state.get("duplicate", []):
            result.extend(record)
    return [incoming(short, endpoint, cluster, bytes(result))]


def trigger(root, values, clusters=(POWER, ENERGY)):
    lines = []
    for cluster in clusters:
        # A report triggers a new correlated sample+ratio read. The report is
        # deliberately not a replacement for the read's calibration operands.
        attrs = [row[3] for phase, _, _ in PHASES for row in quantities(phase)] if cluster == POWER else [0, 1]
        raw = b"".join(attr.to_bytes(2, "little") + encode(*values[str(cluster)][str(attr)]) for attr in attrs)
        lines.append(f"zcl {SHORT} {cluster} {(bytes([0x18,0x79,10])+raw).hex()}\n")
    (root / "reports").write_text("".join(lines))


def expected(values, phase="a"):
    def scaled(cluster, sample, factor, divisor, unit):
        fields = values[str(cluster)]
        if factor is None:
            return fields[str(sample)][1] * 100
        numerator = fields[str(sample)][1] * fields[str(factor)][1] * unit
        denominator = fields[str(divisor)][1]
        sign = -1 if numerator < 0 else 1
        return sign * ((abs(numerator) + denominator // 2) // denominator)
    result = {(0x90, matter): scaled(POWER, sample, factor, divisor, 1000)
              for _, matter, _, sample, factor, divisor in quantities(phase)}
    if phase == "a":
        result.update({(0x91, attr + 1): scaled(ENERGY, attr, 0x0301, 0x0302, 1_000_000) for attr in (0, 1)})
    return result


def sdk_paths():
    from chip.clusters import Objects as C
    power, energy = C.ElectricalPowerMeasurement, C.ElectricalEnergyMeasurement
    names = ("ActivePower", "ReactivePower", "ApparentPower", "RMSVoltage", "RMSCurrent", "Frequency", "PowerFactor")
    result = {(0x90, row[1]): (power, getattr(power.Attributes, name)) for row, name in zip(QUANTITIES, names)}
    result.update({(0x91, 1): (energy, energy.Attributes.CumulativeEnergyImported),
                   (0x91, 2): (energy, energy.Attributes.CumulativeEnergyExported)})
    return result


async def verify(controllers, node, root, run_phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    power, energy, topology = C.ElectricalPowerMeasurement, C.ElectricalEnergyMeasurement, C.PowerTopology
    paths = sdk_paths()
    async def read_value(ctrl, key, endpoint=EP):
        cluster, attr = paths[key]
        value = (await ctrl.ReadAttribute(node, [(endpoint, attr)]))[endpoint][cluster][attr]
        return value if value == NullValue or key[0] == 0x90 else value.energy
    async def both(key, want, endpoint=EP):
        for ctrl in controllers:
            async with asyncio.timeout(6):
                while await read_value(ctrl, key, endpoint) != want:
                    await asyncio.sleep(.025)
    async def all_values(values):
        # Read every phase's quantities in one request per controller. One
        # trigger produces one set of samples, and the fixture's 4 s freshness
        # can lapse while a slow controller reads them one attribute at a time.
        wanted = {(endpoint, key): want for phase, endpoint, _ in PHASES
                  for key, want in expected(values, phase).items()}
        request = [(endpoint, paths[key][1]) for endpoint, key in wanted]
        def value(rows, endpoint, key):
            cluster, attr = paths[key]
            v = rows[endpoint][cluster][attr]
            return v if v == NullValue or key[0] == 0x90 else v.energy
        for ctrl in controllers:
            got = {}
            try:
                async with asyncio.timeout(6):
                    while True:
                        rows = await ctrl.ReadAttribute(node, request)
                        got = {k: value(rows, *k) for k in wanted}
                        if got == wanted:
                            break
                        await asyncio.sleep(.025)
            except TimeoutError:
                raise AssertionError(f"typed meter values differ: {[(k, got.get(k), w) for k, w in wanted.items() if got.get(k) != w]}")
    def update(values, **faults):
        save(root, values, **faults)
        trigger(root, values)

    values = baseline()
    update(values)
    await all_values(values)
    for ctrl in controllers:
        row = (await ctrl.ReadAttribute(node, [(EP, C.Descriptor), (EP, power), (EP, energy), (EP, topology),
                                               (EP, C.BridgedDeviceBasicInformation)]))[EP]
        for cluster in (0x90, 0x91, 0x9c):
            assert row[C.Descriptor][C.Descriptor.Attributes.ServerList].count(cluster) == 1
        assert row[power][power.Attributes.FeatureMap] == 2
        assert row[energy][energy.Attributes.FeatureMap] == 7
        assert row[topology][topology.Attributes.FeatureMap] == 2
        assert row[power][power.Attributes.NumberOfMeasurementTypes] == 7
        advertised = set(row[power][power.Attributes.AttributeList])
        assert {8, 9, 10, 11, 12, 14, 17} <= advertised
        assert not advertised.intersection({4, 5, 6, 7, 13, 15, 16, 18})
        calibrations = {int(r.measurementType): r for r in row[power][power.Attributes.Accuracy]}
        assert set(calibrations) == {5, 6, 7, 8, 9, 11, 12}
        for index, (_, _, measurement, *_rest) in enumerate(QUANTITIES):
            actual, wanted = calibrations[measurement], calibration(index)
            assert actual.measured is True
            assert (actual.minMeasuredValue, actual.maxMeasuredValue) == (wanted["minimum"], wanted["maximum"])
            assert actual.accuracyRanges[0].fixedMax == wanted["fixed_max"]
        accuracy = row[energy][energy.Attributes.Accuracy]
        assert int(accuracy.measurementType) == 14 and accuracy.accuracyRanges[0].fixedMax == 107
        uid = row[C.BridgedDeviceBasicInformation][C.BridgedDeviceBasicInformation.Attributes.UniqueID]
        identity = root / "typed-meter-identity.json"
        if identity.exists():
            assert json.loads(identity.read_text()) == dict(endpoint=EP, unique_id=uid)
        else:
            identity.write_text(json.dumps(dict(endpoint=EP, unique_id=uid)))
        phase_ids = {uid}
        for phase, endpoint, _ in PHASES[1:]:
            row = (await ctrl.ReadAttribute(node, [(endpoint, C.Descriptor), (endpoint, power),
                                                   (endpoint, C.BridgedDeviceBasicInformation)]))[endpoint]
            assert row[power][power.Attributes.NumberOfMeasurementTypes] == 6
            assert row[power][power.Attributes.FeatureMap] == 2
            assert 14 not in row[power][power.Attributes.AttributeList]
            assert 0x91 not in row[C.Descriptor][C.Descriptor.Attributes.ServerList]
            phase_uid = row[C.BridgedDeviceBasicInformation][C.BridgedDeviceBasicInformation.Attributes.UniqueID]
            assert phase_uid not in phase_ids
            phase_ids.add(phase_uid)
            path = root / f"typed-meter-phase-{phase}-identity.json"
            if path.exists():
                assert json.loads(path.read_text()) == dict(endpoint=endpoint, unique_id=phase_uid)
            else:
                path.write_text(json.dumps(dict(endpoint=endpoint, unique_id=phase_uid)))

    # Every attribute, and both cumulative-event directions, reach both fabrics.
    subscriptions, queues, event_queues = [], [], []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            queue = asyncio.Queue()
            selections = [(endpoint, paths[key][1]) for phase, endpoint, _ in PHASES for key in expected(values, phase)]
            sub = await ctrl.ReadAttribute(node, selections, reportInterval=(0, 2), keepSubscriptions=True)
            sub.SetAttributeUpdateCallback(lambda path, tx, q=queue:
                loop.call_soon_threadsafe(q.put_nowait,
                    ((path.Path.EndpointId, path.AttributeType.cluster_id, path.AttributeType.attribute_id), tx.GetAttribute(path))))
            subscriptions.append(sub)
            queues.append(queue)
            queue = asyncio.Queue()
            sub = await ctrl.ReadEvent(node, [(EP, energy.Events.CumulativeEnergyMeasured, True)], reportInterval=(0, 3), keepSubscriptions=True)
            sub.SetEventUpdateCallback(lambda event, _sub, q=queue: loop.call_soon_threadsafe(q.put_nowait, event))
            subscriptions.append(sub)
            event_queues.append(queue)
        for phase, _, _ in PHASES:
            for _, _, _, sample, _, _ in quantities(phase):
                values[str(POWER)][str(sample)][1] += 1
        values[str(ENERGY)]["0"][1] += 1
        values[str(ENERGY)]["1"][1] += 2
        update(values)
        wanted = expected(values)
        wanted_paths = {(endpoint, *key): value for phase, endpoint, _ in PHASES for key, value in expected(values, phase).items()}
        for queue in queues:
            seen = set()
            async with asyncio.timeout(6):
                while len(seen) < len(wanted_paths):
                    path, value = await queue.get()
                    if value != NullValue and getattr(value, "energy", value) == wanted_paths.get(path):
                        seen.add(path)
        for queue in event_queues:
            seen = set()
            async with asyncio.timeout(6):
                while len(seen) < 2:
                    event = await queue.get()
                    for attr, name in [(1, "energyImported"), (2, "energyExported")]:
                        value = getattr(event.Data, name, None)
                        if value not in (None, NullValue) and value.energy == wanted[0x91, attr]:
                            assert value.endTimestamp > 0
                            seen.add(attr)
    finally:
        for sub in subscriptions:
            sub.Shutdown()

    # Bad power calibration affects three power quantities, not voltage/current.
    values[str(POWER)][str(0x0605)][1] = 0
    update(values)
    for attr in (8, 9, 10):
        await both((0x90, attr), NullValue)
    for key in ((0x90, 11), (0x90, 12), (0x90, 14), (0x90, 17)):
        await both(key, expected(baseline())[key] + (100 if key[1] in (11, 17) else 1 if key[1] == 12 else 10))
    values = baseline()
    # A bad B-phase value must not masquerade as A, C, or a fabricated total.
    values[str(POWER)][str(0x090B)] = [0x21, 200]
    update(values)
    await both((0x90, 8), NullValue, EP + 1)
    await both((0x90, 8), expected(values)[0x90, 8])
    await both((0x90, 8), expected(values, "c")[0x90, 8], EP + 2)
    values = baseline()
    update(values)
    await all_values(values)
    # A missing operand and a wrong type cannot reuse a previous valid ratio.
    for faults, changes, key in [
        (dict(omit=[f"{POWER}/{0x0601}"]), [], (0x90, 11)),
        ({}, [(POWER, 0x0300, [0x29, 50])], (0x90, 14)),
        (dict(duplicate=[f"{POWER}/{0x0602}"]), [], (0x90, 12)),
        (dict(duplicate=[f"{POWER}/{0x0510}"]), [], (0x90, 17)),
        (dict(omit=[f"{POWER}/{0x0510}"]), [], (0x90, 17)),
        ({}, [(POWER, 0x0510, [0x20, 90])], (0x90, 17)),
        ({}, [(ENERGY, 0x0300, [0x30, 1])], (0x91, 1)),
    ]:
        values = baseline()
        for cluster, attr, entry in changes:
            values[str(cluster)][str(attr)] = entry
        update(values, **faults)
        await both(key, NullValue)
        if key[0] == 0x91:
            await both((0x91, 2), NullValue)
        values = baseline()
        update(values)
        await all_values(values)
    # Invalid sample sentinels are unknown, never giant or negative measurements.
    for sample, wire, invalid, attr in [(0x050B, 0x29, -32768, 8), (0x050F, 0x21, 65535, 10), (0x0510, 0x28, -128, 17), (0x0510, 0x28, 101, 17)]:
        values = baseline()
        values[str(POWER)][str(sample)] = [wire, invalid]
        update(values)
        await both((0x90, attr), NullValue)
    values = baseline()
    update(values)
    await all_values(values)
    # An entire lost response is not a network event: the last physical
    # reading stays until the meter says otherwise or leaves the network.
    save(root, values, drop=[ENERGY])
    trigger(root, values, (ENERGY,))
    await asyncio.sleep(4.5)  # Past the bench's old four-second freshness.
    await all_values(values)
    update(values)
    await all_values(values)
    reads = [json.loads(line) for line in (root / "typed-meter-reads.jsonl").read_text().splitlines()]
    allowed = {(POWER, tuple(sorted((sample,) if multiplier is None else (sample, multiplier, divisor)))) for phase, _, _ in PHASES
               for _, _, _, sample, multiplier, divisor in quantities(phase)}
    allowed |= {(ENERGY, tuple(sorted((0x0300, 0x0301, 0x0302, attr)))) for attr in (0, 1)}
    # A read may share one transaction between quantities, but only as whole
    # sample+ratio sets of one cluster, and small enough for one frame.
    def whole_sets(r):
        attrs = set(r["attrs"])
        parts = [set(a) for c, a in allowed if c == r["cluster"] and set(a) <= attrs]
        return len(r["attrs"]) <= 8 and len(attrs) == len(r["attrs"]) and set().union(*parts) == attrs
    assert reads and all(whole_sets(r) for r in reads), [r for r in reads if not whole_sets(r)]
    await capture(controllers[0], node, root, run_phase)
    print(f"PASS {run_phase} typed meter: independent A/B/C quantities and import/export; two-fabric values/subscriptions/events; calibration isolation, invalid/missing operands and lost responses; stable phase identities; native HA evidence", flush=True)


async def capture(controller, node, root, run_phase):
    from chip.clusters import Objects as C
    from chip.clusters.Attribute import ValueDecodeFailure
    from capture_ha_inputs import json_value
    paths = [(0, C.Descriptor), (0, C.BasicInformation), (1, C.Descriptor),
             (EP, C.Descriptor), (EP, C.BridgedDeviceBasicInformation),
             (EP, C.ElectricalPowerMeasurement), (EP, C.ElectricalEnergyMeasurement), (EP, C.PowerTopology)]
    for _, endpoint, _ in PHASES[1:]:
        paths.extend((endpoint, cluster) for cluster in (C.Descriptor, C.BridgedDeviceBasicInformation,
                                                         C.ElectricalPowerMeasurement, C.PowerTopology))
    snapshots = []
    expected_snapshots = []
    for changed in (False, True):
        values = baseline()
        for phase, _, _ in PHASES:
            for _, _, _, sample, _, _ in quantities(phase):
                values[str(POWER)][str(sample)][1] += int(changed) * 2
        values[str(ENERGY)]["0"][1] += int(changed) * 3
        values[str(ENERGY)]["1"][1] += int(changed) * 5
        save(root, values)
        trigger(root, values)
        wanted = {(endpoint, *key): value for phase, endpoint, _ in PHASES for key, value in expected(values, phase).items()}
        async with asyncio.timeout(6):
            while True:
                response = await controller.ReadAttribute(node, paths)
                good = True
                for (endpoint, cluster_id, attr_id), expected_value in wanted.items():
                    cluster, attr = sdk_paths()[cluster_id, attr_id]
                    value = response[endpoint][cluster].get(attr)
                    actual = getattr(value, "energy", value)
                    if actual != expected_value:
                        good = False
                if good:
                    break
                await asyncio.sleep(.025)
        snapshot = {}
        for ep, clusters in response.items():
            for cluster, attributes in clusters.items():
                for attr, value in attributes.items():
                    if isinstance(value, ValueDecodeFailure) or not hasattr(attr, "attribute_id"):
                        continue
                    snapshot[f"{ep}/{cluster.id}/{attr.attribute_id}"] = json_value(value)
        snapshots.append(snapshot)
        expected_snapshots.append({f"{endpoint}/{cluster}/{attr}": value for (endpoint, cluster, attr), value in wanted.items()})
    (root / f"ha-typed-meters-{run_phase}.json").write_text(json.dumps(dict(
        node_id=node, snapshots=snapshots, expected=expected_snapshots), indent=2))
