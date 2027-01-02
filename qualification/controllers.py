"""Commission with two independent CHIP controllers and exercise native Matter reads."""
import asyncio
import json
import os
import pathlib
import sys
import traceback
import chip.native
from chip.ChipStack import ChipStack
from chip.CertificateAuthority import CertificateAuthorityManager
from chip.clusters import Objects as C
from chip.clusters.Types import NullValue

from bridged_node import BridgedNode

root = pathlib.Path.cwd()
chip.native.Init(999)
stack = ChipStack(persistentStoragePath=str(root / "controller.json"))
manager = CertificateAuthorityManager(stack)
manager.LoadAuthoritiesFromStorage()
while len(manager.activeCaList) < 2:
    authority = manager.NewCertificateAuthority()
    authority.NewFabricAdmin(vendorId=0xfff1, fabricId=len(manager.activeCaList))
controllers = [
    BridgedNode(ca.adminList[0].NewController(nodeId=112233, paaTrustStorePath=str(root / "paa")))
    for ca in manager.activeCaList[:2]
]
config = json.loads((root / "state" / "bench.json").read_text())
node = 77
basic = C.BridgedDeviceBasicInformation
temp = C.TemperatureMeasurement
creds = C.OperationalCredentials


async def audit(controller, expected):
    attrs = await controller.ReadAttribute(node, [
        (0, creds.Attributes.CommissionedFabrics), (0, creds.Attributes.Fabrics),
        (1, C.Descriptor.Attributes.PartsList), (2, basic.Attributes.UniqueID),
        (2, basic.Attributes.Reachable), (2, temp.Attributes.MeasuredValue),
    ], fabricFiltered=True)
    assert attrs[0][creds][creds.Attributes.CommissionedFabrics] == 2
    assert len(attrs[0][creds][creds.Attributes.Fabrics]) == 1
    assert 2 in attrs[1][C.Descriptor][C.Descriptor.Attributes.PartsList]
    assert attrs[2][basic][basic.Attributes.UniqueID] == config["instance_id"][:28] + "-2"
    # Reachable until a delivery fails or the device leaves, heard from or not.
    assert attrs[2][basic][basic.Attributes.Reachable]
    value = attrs[2][temp][temp.Attributes.MeasuredValue]
    assert value == (NullValue if expected is None else expected), (value, expected)


async def both(expected):
    for controller in controllers:
        await audit(controller, expected)


async def inject(short, value):
    (root / "reports").write_text(f"{short} {value}\n")
    await asyncio.sleep(0.35)

async def subscribed_updates():
    loop = asyncio.get_running_loop()
    updates = [asyncio.Queue() for _ in controllers]
    subscriptions = []
    try:
        for controller, updates_for_controller in zip(controllers, updates):
            sub = await controller.ReadAttribute(node, [(2, temp.Attributes.MeasuredValue)],
                                                 reportInterval=(0, 3))
            subscriptions.append(sub)

            def receive(path, transaction, queue=updates_for_controller):
                loop.call_soon_threadsafe(queue.put_nowait, transaction.GetAttribute(path))

            sub.SetAttributeUpdateCallback(receive)
        await inject(1, 1850)
        for queue in updates:
            async with asyncio.timeout(6):
                while await queue.get() != 1850:
                    pass
        # Silence is not a network event: no expiry update follows, and the next
        # physical report still reaches every subscriber.
        await asyncio.sleep(config["freshness_seconds"] + 0.5)
        for queue in updates:
            while not queue.empty():
                assert queue.get_nowait() == 1850
        await inject(1, 1900)
        for queue in updates:
            async with asyncio.timeout(6):
                while await queue.get() != 1900:
                    pass
    finally:
        for sub in subscriptions:
            sub.Shutdown()


async def measurements():
    cases = [
        (3, C.RelativeHumidityMeasurement, 0x405, 5384, 10001),
        (4, C.IlluminanceMeasurement, 0x400, 14500, 65535),
        (5, C.PressureMeasurement, 0x403, 1013, -32768),
        (6, C.FlowMeasurement, 0x404, 30, 65535),
    ]
    async def values(expected):
        # Poll briefly: after a restart the restored readings are valid, so an
        # invalid report must be observed to clear them rather than assumed.
        for controller in controllers:
            for attempt in range(40):
                attrs = await controller.ReadAttribute(node, [
                    (ep, cluster.Attributes.MeasuredValue) for ep, cluster, *_ in cases
                ])
                wrong = [(ep, want, attrs[ep][cluster][cluster.Attributes.MeasuredValue])
                         for (ep, cluster, *_), want in zip(cases, expected, strict=True)
                         if attrs[ep][cluster][cluster.Attributes.MeasuredValue] != want]
                if not wrong:
                    break
                await asyncio.sleep(0.05)
            assert not wrong, wrong

    # An out-of-range humidity (10001) is discarded and keeps any previous
    # reading (restored after a restart); the spec sentinels clear theirs.
    hum = C.RelativeHumidityMeasurement.Attributes.MeasuredValue
    prior = (await controllers[0].ReadAttribute(node, [(3, hum)]))[3][C.RelativeHumidityMeasurement][hum]
    for ep, _, cluster, value, invalid in cases:
        (root / "reports").write_text(f"1 {invalid} {cluster}\n")
        await asyncio.sleep(0.08)
    await values([prior] + [NullValue] * (len(cases) - 1))
    for ep, _, cluster, value, _ in cases:
        (root / "reports").write_text(f"1 {value} {cluster}\n")
        await asyncio.sleep(0.08)
    await values([value for _, _, _, value, _ in cases])
    await asyncio.sleep(config["freshness_seconds"] + 0.5)
    await values([value for _, _, _, value, _ in cases])  # Retained through silence.
    print("PASS humidity, illuminance, pressure, flow; invalid, fresh and retained through silence on both fabrics", flush=True)


async def lamp(endpoint):
    onoff=C.OnOff
    attr=onoff.Attributes.OnOff
    async def state(c):
        r=await c.ReadAttribute(node,[(endpoint, attr)])
        return r[endpoint][onoff][attr]
    async def both(value):
        for _ in range(15):
            got=[await state(c) for c in controllers]
            if all(type(s) is bool and s==value for s in got): return
            await asyncio.sleep(0.1)
        raise RuntimeError("the two fabric readings did not confirm state")
    initial=await state(controllers[0])
    print("INITIAL",type(initial).__name__,str(initial)[:120],flush=True)
    if type(initial) is not bool: raise RuntimeError("no confirmed starting state")
    await both(initial)
    try:
        for ctr,cmd,want in [(0,onoff.Commands.Off,False),(1,onoff.Commands.On,True),(0,onoff.Commands.Toggle,False)]:
            await controllers[ctr].SendCommand(node, endpoint, cmd())
            await both(want)
            print("PASS",cmd.__name__,"read on both fabrics",want,flush=True)
    finally:
        await controllers[0].SendCommand(node, endpoint, (onoff.Commands.On if initial else onoff.Commands.Off)())
        await both(initial)
        print("PASS restored initial state",initial,flush=True)


async def detectors():
    boolean = C.BooleanState
    occupancy = C.OccupancySensing
    info = C.BridgedDeviceBasicInformation
    desc = C.Descriptor

    async def put(ep, cluster, value, form=0):
        (root / "reports").write_text(f"{ep} {value} {cluster} {form}\n")
        await asyncio.sleep(0.08)

    async def check(phase):
        for controller in controllers:
            paths = []
            for ep in range(7, 13):
                paths.extend([(ep, info.Attributes.Reachable), (ep, desc.Attributes.DeviceTypeList)])
                if ep < 9:
                    paths.append((ep, boolean.Attributes.StateValue))
                else:
                    paths.extend((ep, a) for a in (
                        occupancy.Attributes.Occupancy, occupancy.Attributes.OccupancySensorType,
                        occupancy.Attributes.OccupancySensorTypeBitmap, occupancy.Attributes.FeatureMap
                    ))
            response = await controller.ReadAttribute(node, paths)
            for ep in range(7, 13):
                r = response[ep]
                want_type = {7: 0x15, 8: 0x43}.get(ep, 0x107)
                assert r[desc][desc.Attributes.DeviceTypeList][0].deviceType == want_type, ep
                assert r[info][info.Attributes.Reachable], ep
                if phase is None:
                    cluster, attr = (boolean, boolean.Attributes.StateValue) if ep < 9 else (occupancy, occupancy.Attributes.Occupancy)
                    # Neither can be null, so an unheard detector reads as its zero.
                    assert not r[cluster][attr], ep
                if ep >= 9:
                    attrs = r[occupancy]
                    assert attrs[occupancy.Attributes.FeatureMap] == (2, 4, 6, 8)[ep - 9]
                    assert attrs[occupancy.Attributes.OccupancySensorType] == ep - 9
                    assert attrs[occupancy.Attributes.OccupancySensorTypeBitmap] == (1, 2, 3, 4)[ep - 9]
                    if phase is not None:
                        assert int(attrs[occupancy.Attributes.Occupancy]) == int(phase)
                elif phase is not None:
                    assert r[boolean][boolean.Attributes.StateValue] is (not phase if ep == 7 else phase)

    # After a restart the cache restores the last physical (inactive) state.
    await check(False if sys.argv[1] == "restore" else None)
    subscriptions = []
    queues = []
    loop = asyncio.get_running_loop()
    try:
        for controller in controllers:
            queue = asyncio.Queue()
            sub = await controller.ReadAttribute(node, [(7, boolean.Attributes.StateValue)], reportInterval=(0, 2))
            def update(path, transaction, q=queue):
                loop.call_soon_threadsafe(q.put_nowait, transaction.GetAttribute(path))
            sub.SetAttributeUpdateCallback(update)
            queues.append(queue)
            subscriptions.append(sub)
        # The contact's first report is of a closed door, the other value than an
        # unheard contact reads as; after a restart it is closed already.
        for active in (True, False) if sys.argv[1] == "restore" else (False, True, False):
            for ep in (7, 8):
                await put(ep, 0x0500, 4 | int(active), int(active))
            for ep in range(9, 13):
                await put(ep, 0x0406, int(active))
            await check(active)
            for queue in queues:
                async with asyncio.timeout(3):
                    while await queue.get() is not (not active):
                        pass
    finally:
        for sub in subscriptions:
            sub.Shutdown()
    await asyncio.sleep(config["freshness_seconds"] + 0.5)
    await check(False)  # The last physical state survives silence.
    print("PASS contact, water leak and four occupancy technologies on both fabrics; identity, polarity, retained through silence", flush=True)


failures = []


async def step(check):
    """Run one check. A failure is reported, and the remaining checks still run."""
    only = os.environ.get("ONLY", "").split()
    if only and pathlib.Path(check.cr_code.co_filename).stem not in only:
        check.close()
        return
    try:
        await check
    except Exception:
        failures.append(f"{check.__qualname__} ({pathlib.Path(check.cr_code.co_filename).stem})")
        print(f"FAIL {failures[-1]}", flush=True)
        traceback.print_exc()


async def reports():
    # After a restart the cache restores the last physical report from the
    # previous run (1900, from subscribed_updates); silence never retired it.
    restored = 1900 if sys.argv[1] == "restore" else None
    await both(restored)
    await inject(2, 3000)  # Same cluster and endpoint, wrong IEEE.
    await both(restored)
    await inject(1, 2125)
    await both(2125)
    await asyncio.sleep(3)
    await inject(1, 2125)
    await asyncio.sleep(2)
    await both(2125)  # Past the original four-second expiry.
    await asyncio.sleep(2.5)
    # Silence is not a network event: the last reading stays until the sensor
    # reports again or leaves.
    await both(2125)
    await inject(1, -100)
    await both(-100)
    await subscribed_updates()


async def run():
    if sys.argv[1].startswith("storage-"):
        from storage_mutations import verify
        return await verify(controllers, node, sys.argv[1].removeprefix("storage-"))
    if sys.argv[1] in {"fault-commission", "fault-recovered"}:
        from fabric_faults import verify
        return await verify(controllers[:2], manager, node, root, sys.argv[1])
    if sys.argv[1].startswith("meter-"):
        from typed_meter_fixtures import verify as verify_ac
        from dc_meter_fixtures import verify as verify_dc
        phase = sys.argv[1].removeprefix("meter-")
        await verify_ac(controllers, node, root, phase)
        await verify_dc(controllers, node, root, phase)
        return
    if sys.argv[1] in {"scale-only", "scale-check"}:
        from scale_fixtures import verify
        return await verify(controllers, node, root, sys.argv[1])
    if sys.argv[1] == "colour-only":
        from color_fixtures import verify
        return await verify(controllers,node,root,"commission")
    if sys.argv[1] == "load-only":
        from load_fixtures import verify
        return await verify(controllers, node, root, sys.argv[1])
    if sys.argv[1] == "physical-level":
        from physical_level import verify
        await verify(controllers,node,int(sys.argv[2]))
        return
    if sys.argv[1] == "lamp":
        await lamp(int(sys.argv[2]))
        return
    if sys.argv[1] in {"commission", "commission-only"}:
        await controllers[0].CommissionIP("::1", config["passcode"], node)
        window = await controllers[0].OpenCommissioningWindow(node, 300, 1000, 1536, 1)
        await controllers[1].CommissionIP("::1", window.setupPinCode, node)
        if sys.argv[1] == "commission-only":
            await both(None)
            print("PASS commissioned two independent fabrics", flush=True)
            return
    from label_fixtures import verify as verify_labels
    await step(verify_labels(controllers, node, sys.argv[1]))
    from tuya_startup_fixtures import verify as verify_startup, finish as finish_startup
    await step(verify_startup(controllers,node,root,sys.argv[1]))
    from color_fixtures import verify as verify_colour
    await step(verify_colour(controllers,node,root,sys.argv[1]))
    from ordinary_hue_scenes import verify as verify_ordinary_hue
    await step(verify_ordinary_hue(controllers,node,root,sys.argv[1]))
    from scene_capacity import verify as verify_scene_capacity
    await step(verify_scene_capacity(controllers,node,sys.argv[1]))
    from color_reporting import verify as verify_colour_reporting
    await step(verify_colour_reporting(controllers,node,root,sys.argv[1]))
    from combined_cover_fixtures import verify as verify_combined
    await step(verify_combined(controllers,node,root,sys.argv[1]))
    from typed_meter_fixtures import verify as verify_typed_meters
    await step(verify_typed_meters(controllers,node,root,sys.argv[1]))
    from dc_meter_fixtures import verify as verify_dc_meters
    await step(verify_dc_meters(controllers,node,root,sys.argv[1]))
    from climate_fixtures import verify as verify_climate
    await step(verify_climate(controllers,node,root,sys.argv[1]))
    await step(reports())
    kinds = [s["kind"] for s in config.get("sources", [])]
    if all(k in kinds for k in ("humidity", "illuminance", "pressure", "flow")):
        await step(measurements())
    if "contact" in kinds:
        await step(detectors())
    from protocol_services import verify as verify_services
    await step(verify_services(controllers,node,sys.argv[1],root))
    from tuya_fixtures import verify as verify_tuya
    await step(verify_tuya(controllers,node,root,sys.argv[1]))
    from tuya_sensor_fixtures import verify as verify_tuya_sensors
    await step(verify_tuya_sensors(controllers,node,root,sys.argv[1]))
    from configuration_fixtures import verify as verify_configuration
    await step(verify_configuration(controllers,node,root,sys.argv[1]))
    from tuya_cover_fixtures import verify as verify_tuya_covers
    await step(verify_tuya_covers(controllers,node,root,sys.argv[1]))
    from mode_fixtures import verify as verify_modes
    await step(verify_modes(controllers,node,root,sys.argv[1]))
    from radar_fixtures import verify as verify_radar
    await step(verify_radar(controllers,node,root,sys.argv[1]))
    eps = {s["matter_endpoint"]: s["kind"] for s in config.get("sources", [])}
    if eps.get(20) == "dimmable_light":
        from dimming_fixtures import verify as verify_dimming
        from identify_fixture import verify as verify_identify
        await step(verify_dimming(controllers, node, root))
        from lighting_fixtures import verify as verify_lighting
        await step(verify_lighting(controllers,node,sys.argv[1],root))
        await step(verify_identify(controllers, node, root))
        from observation_order import verify as verify_order
        await step(verify_order(controllers, node, root))
    if 21 in eps:
        from cover_fixtures import verify as verify_cover
        await step(verify_cover(controllers, node, root))
    if any(isinstance(k, dict) and "air" in k for k in kinds):
        from air_fixtures import verify as verify_air
        await step(verify_air(controllers, node, root))
    if any(isinstance(k,dict) and "ac_active_power" in k for k in kinds):
        from meter_fixtures import verify as verify_meter
        await step(verify_meter(controllers,node,root))
    if 50 in eps:
        from environment_fixtures import verify as verify_environment
        await step(verify_environment(controllers, node, root))
    if any(s.get("battery") for s in config.get("sources", [])):
        from battery_fixtures import verify as verify_battery
        await step(verify_battery(controllers,node,root))
    if 62 in eps:
        from thermostat_fixtures import verify as verify_thermostat
        await step(verify_thermostat(controllers,node,root,sys.argv[1]))
    if 60 in eps:
        from fan_fixtures import verify as verify_fan
        await step(verify_fan(controllers,node,root,sys.argv[1]))
    if 20 in eps:
        from group_fixtures import verify as verify_groups
        await step(verify_groups(controllers, node, sys.argv[1], root))
        from scene_fixtures import verify as verify_scenes
        await step(verify_scenes(controllers, node, sys.argv[1], root))
    if 45 in eps:
        from multigang_fixture import verify as verify_gangs
        await step(verify_gangs(controllers, node, root))
        from runtime_surface import verify as verify_surface
        await step(verify_surface(controllers, node, root, sys.argv[1]))
        from matter_surface import verify as verify_golden
        instance = config["instance_id"]
        await step(verify_golden(controllers, node, root, pathlib.Path("/suite/golden/zigbee-fixture-surface.json"),
                                 sys.argv[1], (instance, instance[:28])))
    if 520 in eps:
        from motion_fixtures import verify as verify_motion
        await step(verify_motion(controllers, node, root, sys.argv[1]))
    from load_fixtures import verify as verify_load
    await step(verify_load(controllers,node,root,sys.argv[1]))
    from membership_fixtures import verify as verify_membership
    await step(verify_membership(controllers,node,root,sys.argv[1]))
    from capture_ha_inputs import capture
    await step(capture(controllers[0],node,root,sys.argv[1]))
    assert not failures, f"failed: {', '.join(failures)}"
    finish_startup(root)
    print("PASS", sys.argv[1], "two fabrics, stable identity, wrong sender, repeat, expiry, recovery, subscriptions", flush=True)

try:
    asyncio.run(run())
finally:
    manager.Shutdown()
    stack.Shutdown()
