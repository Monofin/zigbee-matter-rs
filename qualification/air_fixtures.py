"""Qualify numeric air measurements from paired Matter fabrics on a simulated serial network."""
import asyncio
import sys
import json
import math
import struct

# Explicit synthetic endpoint assignment keeps commissioned identities stable.
CASES = [
    (30, "carbon_monoxide", 0x040C, "CarbonMonoxideConcentrationMeasurement", 0.000012),
    (31, "carbon_dioxide", 0x040D, "CarbonDioxideConcentrationMeasurement", 0.0004125),
    (32, "nitrogen_dioxide", 0x0413, "NitrogenDioxideConcentrationMeasurement", 0.00000009),
    (33, "ozone", 0x0415, "OzoneConcentrationMeasurement", 0.00000003),
    (34, "formaldehyde", 0x042B, "FormaldehydeConcentrationMeasurement", 0.00000005),
    (35, "pm25_mass", 0x042A, "Pm25ConcentrationMeasurement", 12.375),
]


def install(state):
    manifest = state / "bench.json"
    config = json.loads(manifest.read_text())
    for ep, kind, cluster, _, _ in CASES:
        ieee = f"{0x1122334455660000 + ep:016x}"
        name = f"air-{ep}.jsonl"
        records = [
            dict(event="target", ieee=ieee, short=ep, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1, descriptor=dict(
                profile=0x0104, device=0x0302, version=0, servers=[0, 3, cluster, 0x0415] if ep == 31 else [0,3,cluster], clients=[])),
        ]
        if kind == "pm25_mass":
            for attribute, text in [(4, b"IKEA of Sweden"), (5, b"VINDSTYRKA")]:
                records.append(dict(event="attribute", sequence=3, endpoint=1, cluster=0,
                                    attribute=attribute, result="value", data_type=0x42,
                                    bytes=[len(text), *text]))
        records.append(dict(event="finished"))
        (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in records))
        config["sources"].append(dict(kind={"air": kind}, endpoint=1, matter_endpoint=ep,
                                      ieee=ieee, interview=name, identify="visible_indicator"))
        if ep == 31:
            config["sources"].append(dict(kind={"air":"ozone"}, endpoint=1, matter_endpoint=ep,
                                          ieee=ieee, interview=name))
    manifest.write_text(json.dumps(config))


async def verify(controllers, node, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue

    co2 = C.CarbonDioxideConcentrationMeasurement
    quality = C.AirQuality
    cases = [(ep, getattr(C, name), wire, raw) for ep, _, wire, name, raw in CASES]

    def send(ep, wire, value):
        body = bytes.fromhex("18010a000039") + struct.pack("<f", value)
        (root / "reports").write_text(f"zcl-to {ep} 1 {4 if wire >= 0x041f else 3} {wire} {body.hex()}\n")

    for ctrl in controllers:
        for ep, cluster, _, _ in cases:
            attr = cluster.Attributes
            view = (await ctrl.ReadAttribute(node, [
                (ep, C.Descriptor.Attributes.DeviceTypeList), (ep, quality.Attributes.AirQuality),
                *[(ep, member) for member in (attr.MeasuredValue, attr.MinMeasuredValue,
                    attr.MaxMeasuredValue, attr.MeasurementUnit, attr.MeasurementMedium, attr.FeatureMap)],
            ]))[ep]
            assert view[C.Descriptor][C.Descriptor.Attributes.DeviceTypeList][0].deviceType == 0x002C
            assert int(view[quality][quality.Attributes.AirQuality]) == 0
            assert int(view[cluster][attr.MeasurementUnit]) == (4 if ep == 35 else 0)
            assert int(view[cluster][attr.MeasurementMedium]) == 0 and view[cluster][attr.FeatureMap] == 1
            # Unknown on first start; a restart restores the last physical reports.
            assert sys.argv[1] == "restore" or all(view[cluster][a] == NullValue for a in (
                attr.MeasuredValue, attr.MinMeasuredValue, attr.MaxMeasuredValue))

    queues = []
    subs = []
    loop = asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            queue = asyncio.Queue()
            sub = await ctrl.ReadAttribute(node, [(31, co2.Attributes.MeasuredValue)], reportInterval=(0, 2))
            def update(path, tx, queue=queue):
                loop.call_soon_threadsafe(queue.put_nowait, tx.GetAttribute(path))
            sub.SetAttributeUpdateCallback(update)
            subs.append(sub)
            queues.append(queue)

        # Wait for delivery at each endpoint. Sending multiple writes to a PTY
        # control pipe does not establish that the bridge processed any report.
        for ep, cluster, wire, raw in cases:
            send(ep, wire, raw)
            attr = cluster.Attributes.MeasuredValue
            want = raw if ep == 35 else raw * 1_000_000
            for ctrl in controllers:
                async with asyncio.timeout(4):
                    while True:
                        value = (await ctrl.ReadAttribute(node, [(ep, attr)]))[ep][cluster][attr]
                        if value != NullValue and math.isclose(value, want, rel_tol=1e-6):
                            break
                        await asyncio.sleep(0.05)
            if cluster == co2:
                for queue in queues:
                    async with asyncio.timeout(3):
                        while True:
                            value = await queue.get()
                            if value != NullValue and math.isclose(value, want, rel_tol=1e-6):
                                break
                # An explicit unknown clears the value without waiting for its freshness timer.
                send(ep, wire, math.nan)
                for queue in queues:
                    async with asyncio.timeout(2):
                        while await queue.get() != NullValue:
                            pass
        # This second gas shares the physical endpoint and bridged node with CO2.
        send(31,0x0415,0.00000125)
        for ctrl in controllers:
            desc=C.Descriptor
            ozone=C.OzoneConcentrationMeasurement
            async with asyncio.timeout(3):
                while True:
                    res=await ctrl.ReadAttribute(node,[(31,desc.Attributes.ServerList),(31,ozone.Attributes.MeasuredValue),
                                                       (1,desc.Attributes.PartsList),(31,co2.Attributes.MeasuredValue)])
                    measured=res[31][ozone][ozone.Attributes.MeasuredValue]
                    if measured!=NullValue and math.isclose(measured,1.25,rel_tol=1e-6):
                        break
                    await asyncio.sleep(.05)
            servers=res[31][desc][desc.Attributes.ServerList]
            assert all(servers.count(c.id)==1 for c in (co2,ozone,C.AirQuality,C.Identify))
            assert res[1][desc][desc.Attributes.PartsList].count(31)==1
            assert res[31][co2][co2.Attributes.MeasuredValue]==NullValue
        print("PASS two concentrations share one bridged endpoint and retain independent state on both fabrics",flush=True)
        print("PASS six air measurements on two fabrics, fractional ppm, fingerprinted mass units, subscriptions and explicit unknown", flush=True)
    finally:
        for sub in subs:
            sub.Shutdown()
