"""Paired straight-through electrical meters with known synthetic calibration data."""
import asyncio
import json

CASES = [(40, "ac_active_power", 0x0B04, 0x050B, 0x29),
         (41, "cumulative_imported_energy", 0x0702, 0, 0x25)]


def install(state):
    conf_file = state / "bench.json"
    config = json.loads(conf_file.read_text())
    for endpoint, kind, cluster, _, _ in CASES:
        ieee = f"{0x1122334455660000 + endpoint:016x}"
        records = [
            dict(event="target", ieee=ieee, short=endpoint, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1, descriptor=dict(
                profile=0x0104, device=0x0053, version=0, servers=[cluster], clients=[])),
            dict(event="finished"),
        ]
        name = f"meter-{endpoint}.jsonl"
        (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in records))
        # The simulated measurement instrument has a documented uniform error range.
        limits = dict(minimum=-5_000_000_000 if endpoint == 40 else 0,
                      maximum=5_000_000_000 if endpoint == 40 else 1 << 60, fixed_max=100)
        config["sources"].append(dict(kind={kind: limits}, endpoint=1, matter_endpoint=endpoint,
                                      ieee=ieee, interview=name))
    # One existing outlet identity with two additional clusters on its own load.
    ep = 42
    ieee = f"{0x1122334455660000 + ep:016x}"
    name = "metered-outlet.jsonl"
    records = [
        dict(event="target", ieee=ieee, short=ep, identity_source="announcement"),
        dict(event="active_endpoints", sequence=1, endpoints=[1]),
        dict(event="simple_descriptor", sequence=2, endpoint=1, descriptor=dict(profile=0x0104,
             device=0x0051, version=0, servers=[6,0x0b04,0x0702], clients=[])),
        # A plug-in unit needs a typed OnOff the bridge can follow.
        dict(event="attribute", sequence=3, endpoint=1, cluster=6, attribute=0, result="value", data_type=0x10, bytes=[0]),
        dict(event="finished"),
    ]
    (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in records))
    for kind in ({"cumulative_imported_energy":dict(minimum=0, maximum=1<<60, fixed_max=210)},
                 "outlet", {"ac_active_power":dict(minimum=0,maximum=3_000_000,fixed_max=11)}):
        config["sources"].append(dict(kind=kind,endpoint=1,matter_endpoint=ep,ieee=ieee,interview=name))
    conf_file.write_text(json.dumps(config))


def radio_values(root, short, cluster, attr):
    if short not in (40, 41, 42):
        return None
    path = root / "meter-values.json"
    record = json.loads(path.read_text()).get(str(short), {}) if path.exists() else {}
    if short == 42:
        record = record.get(str(cluster), {})
    if short in (40,42) and cluster == 0x0B04:
        attrs = {0x604:(0x21, 2, "factor"), 0x605:(0x21, 2, "divisor"),
                 0x50b:(0x29, 2, "value")}
    elif short in (41,42) and cluster == 0x0702:
        attrs = {0x300:(0x30, 1, "unit"), 0x301:(0x22, 3, "factor"),
                 0x302:(0x22, 3, "divisor"), 0:(0x25, 6, "value")}
    else:
        return None
    if attr not in attrs or attrs[attr][2] not in record:
        return None
    wire, width, key = attrs[attr]
    return wire, record[key].to_bytes(width, "little", signed=wire == 0x29)


async def verify(controllers, node, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    power = C.ElectricalPowerMeasurement
    energy = C.ElectricalEnergyMeasurement
    topology = C.PowerTopology
    current = {40: dict(factor=500, divisor=2, value=-12_000),
               41: dict(factor=13, divisor=4, unit=0, value=0x1_0000_0001)}
    path = root / "meter-values.json"

    def update(short, case=None):
        temp = path.with_suffix(".tmp")
        temp.write_text(json.dumps(current))
        temp.replace(path)
        _, _, cluster, attr, wire = CASES[short - 40 if case is None else case]
        body = bytes.fromhex("18110a") + attr.to_bytes(2, "little") + bytes([wire]) + bytes(2 if wire == 0x29 else 6)
        (root / "reports").write_text(f"zcl {short} {cluster} {body.hex()}\n")

    async def wait_value(ctrl, ep, cluster, attr, want):
        async with asyncio.timeout(2.8 if want == NullValue else 5):
            while True:
                response = (await ctrl.ReadAttribute(node, [(ep, attr)]))[ep][cluster][attr]
                if response == NullValue:
                    if want == NullValue:
                        return
                elif cluster == energy:
                    if response.energy == want:
                        assert response.endTimestamp > 0
                        return
                elif response == want:
                    return
                await asyncio.sleep(0.05)

    queues = []
    subscriptions = []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            for ep, cluster in [(40, power), (41, energy)]:
                attr = cluster.Attributes
                row = (await ctrl.ReadAttribute(node, [(ep, C.Descriptor.Attributes.DeviceTypeList),
                    (ep, attr.Accuracy), (ep, attr.FeatureMap), (ep, topology.Attributes.FeatureMap)]))[ep]
                assert row[C.Descriptor][C.Descriptor.Attributes.DeviceTypeList][0].deviceType == 0x0510
                assert row[topology][topology.Attributes.FeatureMap] == 2
                assert row[cluster][attr.FeatureMap] == (2 if ep == 40 else 5)
                cal = row[cluster][attr.Accuracy]
                if ep == 40:
                    assert len(cal) == 1
                    cal = cal[0]
                assert cal.accuracyRanges[0].fixedMax == 100
                assert int(cal.measurementType) == (5 if ep == 40 else 14)
            sub = await ctrl.ReadEvent(node, [(41, energy.Events.CumulativeEnergyMeasured, True)],
                                       reportInterval=(0, 3))
            q = asyncio.Queue()
            def callback(event, _subscription, queue=q):
                loop.call_soon_threadsafe(queue.put_nowait, event)
            sub.SetEventUpdateCallback(callback)
            subscriptions.append(sub)
            queues.append(q)

        want = (0x1_0000_0001 * 13 * 1_000_000) // 4
        update(40)
        for ctrl in controllers:
            await wait_value(ctrl, 40, power, power.Attributes.ActivePower, -3_000_000_000)
        update(41)
        for ctrl in controllers:
            await wait_value(ctrl, 41, energy, energy.Attributes.CumulativeEnergyImported, want)
        for queue in queues:
            async with asyncio.timeout(4):
                while True:
                    record = await queue.get()
                    if record.Data.energyImported.energy == want:
                        assert record.Data.energyImported.endTimestamp > 0
                        break
        current[41]["unit"] = 1
        current[40]["divisor"] = 0
        for ep, cluster, attr in [(41,energy,energy.Attributes.CumulativeEnergyImported),
                                  (40,power,power.Attributes.ActivePower)]:
            update(ep)
            for ctrl in controllers:
                await wait_value(ctrl, ep, cluster, attr, NullValue)
        current[40].update(divisor=4, value=3)
        update(40)
        for ctrl in controllers:
            await wait_value(ctrl, 40, power, power.Attributes.ActivePower, 375_000)
        current[42] = {"2820":dict(factor=2,divisor=1,value=130),
                       "1794":dict(factor=1,divisor=100,unit=0,value=501)}
        update(42,0)
        update(42,1)
        for ctrl in controllers:
            row=(await ctrl.ReadAttribute(node, [(42,C.Descriptor.Attributes.DeviceTypeList),
                 (42,C.Descriptor.Attributes.ServerList),(42,power.Attributes.Accuracy),
                 (42,energy.Attributes.Accuracy),(42,C.BridgedDeviceBasicInformation.Attributes.UniqueID)]))[42]
            assert [d.deviceType for d in row[C.Descriptor][C.Descriptor.Attributes.DeviceTypeList]] == [0x10a,0x510,0x13]
            clusters=row[C.Descriptor][C.Descriptor.Attributes.ServerList]
            assert all(clusters.count(i)==1 for i in (6,0x90,0x91,0x9c))
            uid=row[C.BridgedDeviceBasicInformation][C.BridgedDeviceBasicInformation.Attributes.UniqueID]
            assert uid==json.loads((root/"state"/"bench.json").read_text())["instance_id"][:28]+"-2a"
            assert row[power][power.Attributes.Accuracy][0].accuracyRanges[0].fixedMax==11
            assert row[energy][energy.Attributes.Accuracy].accuracyRanges[0].fixedMax==210
            await wait_value(ctrl,42,power,power.Attributes.ActivePower,260000)
            await wait_value(ctrl,42,energy,energy.Attributes.CumulativeEnergyImported,5010000)
        for command,want in [(C.OnOff.Commands.Off(),False),(C.OnOff.Commands.On(),True)]:
            await controllers[0].SendCommand(node,42,command)
            for ctrl in controllers:
                await wait_value(ctrl,42,C.OnOff,C.OnOff.Attributes.OnOff,want)
        print("PASS one metered outlet endpoint on both fabrics: original UniqueID, On/Off, per-quantity calibration, active power and imported energy",flush=True)
        print("PASS AC active power and cumulative imported energy, 64-bit scale, accuracy, topology and cumulative event on both fabrics; invalid unit/divisor and recovery", flush=True)
    finally:
        for sub in subscriptions:
            sub.Shutdown()
