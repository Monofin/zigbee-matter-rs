"""Standard settings, discovered and controlled without a vendor cluster schema."""
import asyncio
import json
from tuya_fixtures import record

# The same physical values have a standard view and the retained development API.
CASES = [
    (91, 140, "temperature_unit", "Display temperature unit", ["celsius", "fahrenheit"], 9, 2),
    (90, 141, "power_on_behavior", "Power-on behaviour", ["off", "on", "previous"], 14, 2),
    (90, 142, "child_lock", "Child lock", ["UNLOCK", "LOCK"], 101, 1),
    (93, 144, "power_on_behavior", "Power-on behaviour", ["off", "on", "previous"], 14, 2),
    (96, 146, "power_on_behavior", "Power-on behaviour", ["off", "on", "previous"], 14, 2),
]
CASES += [(short, ep, "backlight_mode", "Indicator light", ["OFF", "ON"], 16, 1)
          for short, ep in [(90,143), (93,145), (96,147)]]

def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for short, ep, prop, *_ in CASES:
        ieee = f"{0x1122334455660000+short:016x}"
        original = next(s for s in config["sources"] if s["ieee"] == ieee)
        config["sources"].append(dict(ieee=ieee, endpoint=1, matter_endpoint=ep,
            kind="mode_select",
            interview=original["interview"], tuya=dict(property=prop)))
    path.write_text(json.dumps(config))

async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Attribute import ValueDecodeFailure
    from chip.clusters.Types import NullValue
    from chip.interaction_model import InteractionModelError
    from configuration_cluster import Configuration, ATTRS, SetField
    M = C.ModeSelect
    ledger = root / "unicast.jsonl"
    def writes():
        return [r for r in map(json.loads, ledger.read_text().splitlines())
                if r["cluster"] == 0xef00 and bytes.fromhex(r["zcl"])[2] == 0]
    def send(short, dp, ty, value):
        body = bytes([0x19,0x75,2,0,1]) + record(dp,ty,value)
        (root/"reports").write_text(f"zcl {short} 61184 {body.hex()}\n")
    async def read(ctrl, ep, cluster, attr):
        return (await ctrl.ReadAttribute(node, [(ep, attr)]))[ep][cluster][attr]
    async def both(ep, cluster, attr, expected):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while await read(ctrl,ep,cluster,attr) != expected:
                    await asyncio.sleep(.025)
    for short, ep, prop, description, labels, dp, ty in CASES:
        for ctrl in controllers:
            supported = await read(ctrl,ep,M,M.Attributes.SupportedModes)
            assert [(m.mode,m.label) for m in supported] == list(enumerate(labels))
            assert all(m.semanticTags == [] for m in supported)
            assert await read(ctrl,ep,M,M.Attributes.Description) == description
            attrs = await read(ctrl,ep,M,M.Attributes.AttributeList)
            assert set(attrs) - {0xfffa} == {0,1,2,3,0xfff8,0xfff9,0xfffb,0xfffc,0xfffd},attrs
        send(short,dp,4 if ty == 2 else ty,0)
        await both(ep,M,M.Attributes.CurrentMode,0)
        for value in range(len(labels)):
            before = len(writes())
            await controllers[value%2].SendCommand(node,ep,M.Commands.ChangeToMode(newMode=value))
            changed = writes()[before:]
            assert len(changed) == 1,changed
            assert bytes.fromhex(changed[0]["zcl"])[5:] == record(dp,ty,value)
            await both(ep,M,M.Attributes.CurrentMode,value)
        before = len(writes())
        try:
            await controllers[0].SendCommand(node,ep,M.Commands.ChangeToMode(newMode=len(labels)))
        except InteractionModelError:
            pass
        else:
            raise AssertionError("invalid mode accepted")
        assert len(writes()) == before
    # Configuration reports are event-driven. Ordinary physical-peer traffic
    # keeps all its projections reachable without rewriting the setting's age.
    freshness = json.loads((root/"state"/"bench.json").read_text())["freshness_seconds"]
    battery_before = await read(controllers[0],110,C.PowerSource,C.PowerSource.Attributes.BatPercentRemaining)
    until = asyncio.get_running_loop().time() + freshness + .5
    while asyncio.get_running_loop().time() < until:
        send(90,22,2,1200)
        send(91,5,2,21)
        await asyncio.sleep(.5)
    await both(141,M,M.Attributes.CurrentMode,2)
    await both(142,M,M.Attributes.CurrentMode,1)
    for ep in (140,141,142):
        await both(ep,C.BridgedDeviceBasicInformation,C.BridgedDeviceBasicInformation.Attributes.Reachable,True)
    # Sibling temperature traffic neither renews nor retires the battery reading.
    await both(110,C.PowerSource,C.PowerSource.Attributes.BatPercentRemaining,battery_before)
    # Both interfaces address one physical indicator. A possibly-applied write
    # cannot leave a retained setting claiming the old value in the other view.
    for standard in (True, False):
        send(90,16,1,1)
        await both(143,M,M.Attributes.CurrentMode,1)
        await both(120,Configuration,ATTRS[10],1)
        before = len(writes())
        (root/"tuya-drop-all").touch()
        try:
            try:
                if standard:
                    await controllers[0].SendCommand(node,143,M.Commands.ChangeToMode(newMode=0))
                else:
                    await controllers[1].SendCommand(node,120,SetField(10,0))
            except (InteractionModelError,TimeoutError):
                pass
            else:
                raise AssertionError("unconfirmed indicator write succeeded")
            assert len(writes()) == before+1
            for ctrl in controllers:
                assert isinstance(await read(ctrl,143,M,M.Attributes.CurrentMode),ValueDecodeFailure)
                assert await read(ctrl,120,Configuration,ATTRS[10]) == NullValue
        finally:
            (root/"tuya-drop-all").unlink(missing_ok=True)
        send(90,16,1,0)
        await both(143,M,M.Attributes.CurrentMode,0)
        await both(120,Configuration,ATTRS[10],0)
    # A cached equal value cannot confirm a new request whose report was lost.
    await controllers[0].SendCommand(node,140,M.Commands.ChangeToMode(newMode=1))
    before = len(writes())
    (root/"tuya-drop").touch()
    try:
        await controllers[0].SendCommand(node,140,M.Commands.ChangeToMode(newMode=1))
    except InteractionModelError:
        pass
    else:
        raise AssertionError("stale cached mode confirmed a write")
    assert len(writes()) == before+1
    assert isinstance(await read(controllers[1],140,M,M.Attributes.CurrentMode),ValueDecodeFailure)
    await controllers[1].SendCommand(node,140,M.Commands.ChangeToMode(newMode=0))
    await both(140,M,M.Attributes.CurrentMode,0)
    print("PASS standard Mode Select choices and backlight controls: both fabrics, bounds, fresh confirmation, cross-interface uncertainty and lost reply", flush=True)
