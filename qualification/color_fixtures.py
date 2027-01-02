"""Independent Matter clients exercise interviewed full-colour and dimmable outlets."""
import asyncio
import json

COLOR = 170
OUTLET = 171


def install(state):
    from dimming_fixtures import lighting_evidence
    config_path = state / "bench.json"
    config = json.loads(config_path.read_text())
    for short, endpoint, device, servers, kind in [
        (25, COLOR, 0x10d, [3, 6, 8, 0x300], {"extended_color_light": {"hue_saturation": True, "enhanced_hue": True, "xy": True, "temperature": {"min_mireds": 153, "max_mireds": 500}, "startup_temperature": True}}),
        (26, OUTLET, 0x010b, [3, 6, 8], "dimmable_outlet"),
    ]:
        ieee = f"{0x1122334455660000 + short:016x}"
        rows = [dict(event="target", ieee=ieee, short=short, identity_source="announcement"),
                dict(event="active_endpoints", sequence=1, endpoints=[1]),
                dict(event="simple_descriptor", sequence=2, endpoint=1,
                     descriptor=dict(profile=260, device=device, version=0, servers=servers, clients=[]))]
        if short == 25:
            for attr, ty, value in [(0x400a, 0x19, 0x1f), (0x400b, 0x21, 153), (0x400c, 0x21, 500), (0x400d, 0x21, 153), (0x4010, 0x21, 65535)]:
                rows.append(dict(event="attribute", sequence=3, endpoint=1, cluster=0x300,
                                 attribute=attr, result="value", data_type=ty, bytes=list(value.to_bytes(2, "little"))))
        rows.extend(lighting_evidence())
        rows.append(dict(event="commands_received", endpoint=1, cluster=3, commands=[0,0x40]))
        rows.append(dict(event="finished"))
        name = f"standard-colour-{short}.jsonl"
        (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **row)) + "\n" for row in rows))
        config["sources"].append(dict(ieee=ieee, endpoint=1, matter_endpoint=endpoint, interview=name, kind=kind, identify="light_output"))
    config_path.write_text(json.dumps(config))


def attribute(peers, short, ep, attr):
    race = peers.directory / "colour-mode-race"
    if attr == 2 and race.exists():
        race.unlink()
        for field, ty, value, width in [(8,0x30,1,1),(0x4001,0x30,1,1),(3,0x21,12345,2),(4,0x21,23456,2)]:
            peers.values[short,ep,0x300,field] = ty,value.to_bytes(width,"little")
    if (peers.directory / "colour-missing-state").exists() and attr in (0, 1, 3, 4, 7, 8, 0x4000, 0x4001):
        return None
    return physical_attribute(peers, short, ep, attr)


def physical_attribute(peers, short, ep, attr):
    """Device state remains available internally even when radio reads fail."""
    defaults = {0: (0x20, 32, 1), 1: (0x20, 140, 1), 2: (0x21, 0, 2),
                3: (0x21, 25000, 2), 4: (0x21, 26000, 2), 7: (0x21, 250, 2),
                0x4000: (0x21, 8192, 2), 8: (0x30, 1, 1), 15: (0x18, 0, 1), 0x4001: (0x30, 1, 1), 0x400d: (0x21, 153, 2), 0x4010: (0x21, 65535, 2)}
    if attr not in defaults:
        return None
    ty, value, size = defaults[attr]
    return peers.values.get((short, ep, 0x300, attr), (ty, value.to_bytes(size, "little")))


def command(peers, short, ep, cmd, body):
    def get(attr):
        return int.from_bytes(physical_attribute(peers, short, ep, attr)[1], "little")
    def put(attr, value):
        ty, width = (0x20, 1) if attr in (0, 1) else ((0x30, 1) if attr in (8, 0x4001) else (0x21, 2))
        peers.values[short, ep, 0x300, attr] = ty, value.to_bytes(width, "little")
    def word(offset, signed=False):
        return int.from_bytes(body[offset:offset+2], "little", signed=signed)
    if cmd <= 6:
        put(8, 0); put(0x4001, 0)
        if cmd == 0: put(0, body[0])
        elif cmd == 3: put(1, body[0])
        elif cmd == 6: put(0, body[0]); put(1, body[1])
        elif cmd in (2, 5):
            attr = 0 if cmd == 2 else 1
            value = get(attr) + body[1] * (1 if body[0] == 1 else -1)
            put(attr, value % 255 if attr == 0 else max(0, min(254, value)))
        put(2, 65535 if cmd in (1, 4) and body[0] else 0)
        # CurrentHue is calculated from EnhancedCurrentHue (App 3.2.7.12).
        if cmd in (0, 2, 6): put(0x4000, round(get(0) * 65535 / 254))
    elif cmd in (0x40,0x41,0x42,0x43):
        put(8,0); put(0x4001,3)
        if cmd in (0x40,0x43): put(0x4000,word(0))
        elif cmd==0x42: put(0x4000,(get(0x4000)+(1 if body[0]==1 else -1)*word(1))%65536)
        if cmd==0x43:put(1,body[2])
        put(0,min(254,get(0x4000)>>8)) # This deterministic peer's gamut mapping.
        put(2,65535 if cmd==0x41 and body[0] else 0)
    elif cmd in (7, 8, 9):
        put(8, 1); put(0x4001, 1)
        if cmd == 7: put(3, word(0)); put(4, word(2))
        elif cmd == 9:
            put(3, max(0, min(0xfeff, get(3) + word(0, True))))
            put(4, max(0, min(0xfeff, get(4) + word(2, True))))
        put(2, 65535 if cmd == 8 else 0)
    elif cmd == 10:
        put(7, word(0)); put(8, 2); put(0x4001, 2); put(2, 0)
    elif cmd == 0x47:
        put(2, 0)
    elif cmd in (0x4b, 0x4c):
        put(8, 2); put(0x4001, 2)
        if cmd == 0x4c: put(7, max(word(5), min(word(7), get(7) + word(1) * (1 if body[0] == 1 else -1))))
        put(2, 65535 if cmd == 0x4b and body[0] else 0)
    else:
        return 0x81
    return 0


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.interaction_model import InteractionModelError
    CC, LC = C.ColorControl, C.LevelControl
    async def read(ctrl, ep, cluster, attr):
        return (await ctrl.ReadAttribute(node, [(ep, attr)]))[ep][cluster][attr]
    async def both(ep, cluster, attr, expected):
        for ctrl in controllers:
            async with asyncio.timeout(4):
                while await read(ctrl, ep, cluster, attr) != expected:
                    await asyncio.sleep(.025)
    def writes():
        return [r for r in map(json.loads, (root / "unicast.jsonl").read_text().splitlines())
                if r["short"] == 25 and r["cluster"] == 0x300 and bytes.fromhex(r["zcl"])[0] & 3 == 1]
    for ctrl in controllers:
        assert await read(ctrl, COLOR, CC, CC.Attributes.FeatureMap) == 27
        assert await read(ctrl, COLOR, CC, CC.Attributes.ColorCapabilities) == 27
        assert 0x400d in await read(ctrl,COLOR,CC,CC.Attributes.AttributeList)
        commands = await read(ctrl, COLOR, CC, CC.Attributes.AcceptedCommandList)
        assert set(commands) == {*range(11),0x40,0x41,0x42,0x43, 0x47, 0x4b, 0x4c}, commands
        assert await read(ctrl, OUTLET, LC, LC.Attributes.FeatureMap) == 3
        attrs = await read(ctrl, OUTLET, LC, LC.Attributes.AttributeList)
        assert 0x4000 in attrs
        assert await read(ctrl, OUTLET, C.OnOff, C.OnOff.Attributes.FeatureMap) == 1
        assert set(await read(ctrl, OUTLET, C.OnOff, C.OnOff.Attributes.AcceptedCommandList)) == {0,1,2,0x40,0x41,0x42}
    options = dict(optionsMask=0, optionsOverride=0)
    # Every command declared by HS/XY is sent through a Matter controller and
    # checked independently against the serial wire command and real readback.
    cases = [
        (CC.Commands.MoveToHue(hue=64, direction=0, transitionTime=0, **options), 0, [(CC.Attributes.CurrentHue, 64), (CC.Attributes.ColorMode, 0)]),
        (CC.Commands.MoveHue(moveMode=1, rate=3, **options), 1, []),
        (CC.Commands.StepHue(stepMode=1, stepSize=5, transitionTime=0, **options), 2, [(CC.Attributes.CurrentHue, 69)]),
        (CC.Commands.MoveToSaturation(saturation=100, transitionTime=0, **options), 3, [(CC.Attributes.CurrentSaturation, 100)]),
        (CC.Commands.MoveSaturation(moveMode=3, rate=2, **options), 4, []),
        (CC.Commands.StepSaturation(stepMode=3, stepSize=5, transitionTime=0, **options), 5, [(CC.Attributes.CurrentSaturation, 95)]),
        (CC.Commands.MoveToHueAndSaturation(hue=90, saturation=180, transitionTime=0, **options), 6, [(CC.Attributes.CurrentHue, 90), (CC.Attributes.CurrentSaturation, 180)]),
        (CC.Commands.MoveToColor(colorX=30000, colorY=20000, transitionTime=0, **options), 7, [(CC.Attributes.CurrentX, 30000), (CC.Attributes.CurrentY, 20000), (CC.Attributes.ColorMode, 1)]),
        (CC.Commands.MoveColor(rateX=-100, rateY=200, **options), 8, []),
        (CC.Commands.StepColor(stepX=-1000, stepY=500, transitionTime=0, **options), 9, [(CC.Attributes.CurrentX, 29000), (CC.Attributes.CurrentY, 20500)]),
        (CC.Commands.StopMoveStep(**options), 0x47, []),
        (CC.Commands.EnhancedMoveToHue(enhancedHue=11264, direction=0, transitionTime=0, **options), 0x40, [(CC.Attributes.EnhancedCurrentHue,11264),(CC.Attributes.EnhancedColorMode,3),(CC.Attributes.ColorMode,0)]),
        (CC.Commands.EnhancedMoveHue(moveMode=1,rate=256,**options),0x41,[]),
        (CC.Commands.EnhancedStepHue(stepMode=1,stepSize=1024,transitionTime=0,**options),0x42,[(CC.Attributes.EnhancedCurrentHue,12288)]),
        (CC.Commands.EnhancedMoveToHueAndSaturation(enhancedHue=16384,saturation=110,transitionTime=0,**options),0x43,[(CC.Attributes.EnhancedCurrentHue,16384),(CC.Attributes.CurrentSaturation,110)]),
        (CC.Commands.MoveToColorTemperature(colorTemperatureMireds=300, transitionTime=0, **options), 10, [(CC.Attributes.ColorTemperatureMireds, 300), (CC.Attributes.ColorMode, 2)]),
    ]
    for index, (cmd, wire_id, checks) in enumerate(cases):
        before = len(writes())
        await controllers[index % 2].SendCommand(node, COLOR, cmd)
        sent = writes()[before:]
        assert len(sent) == 1 and bytes.fromhex(sent[0]["zcl"])[2] == wire_id, sent
        for attr, value in checks:
            await both(COLOR, CC, attr, value)
    # CurrentHue is not a scenable attribute in revision9: reject its explicit
    # use with the command-level scene status before interpreting its value.
    scenes = C.ScenesManagement
    bad = await controllers[0].SendCommand(node, COLOR, scenes.Commands.AddScene(0,9,0,"",[
        scenes.Structs.ExtensionFieldSetStruct(0x300,[scenes.Structs.AttributeValuePairStruct(attributeID=0,valueUnsigned8=44)])]))
    assert bad.status == 0x85, bad
    # The same scene identifier belongs to each fabric independently and
    # survives bridge restart with its original colour mode and complete tuple.
    scenes = C.ScenesManagement
    scene_targets = [(controllers[0], 3, 11264, 88), (controllers[1], 1, 20000, 22000)]
    if phase != "restore":
        for ctrl, mode, first, second in scene_targets:
            await ctrl.SendCommand(node, COLOR, LC.Commands.MoveToLevelWithOnOff(level=120, transitionTime=0, **options))
            cmd = (CC.Commands.EnhancedMoveToHueAndSaturation(enhancedHue=first, saturation=second, transitionTime=0, **options) if mode == 3
                   else CC.Commands.MoveToColor(colorX=first, colorY=second, transitionTime=0, **options))
            await ctrl.SendCommand(node, COLOR, cmd)
            # A scene stores what the lamp reports, which follows the answer.
            await both(COLOR, LC, LC.Attributes.CurrentLevel, 120)
            await both(COLOR, CC, CC.Attributes.EnhancedColorMode, mode)
            await both(COLOR, CC, CC.Attributes.EnhancedCurrentHue if mode == 3 else CC.Attributes.CurrentX, first)
            await both(COLOR, CC, CC.Attributes.CurrentSaturation if mode == 3 else CC.Attributes.CurrentY, second)
            result = await ctrl.SendCommand(node, COLOR, scenes.Commands.StoreScene(groupID=0, sceneID=7))
            assert result.status == 0, result
    for ctrl, mode, first, second in scene_targets:
        stored = await ctrl.SendCommand(node, COLOR, scenes.Commands.ViewScene(groupID=0, sceneID=7))
        assert stored.status == 0, stored
        colour = next(row for row in stored.extensionFieldSetStructs if row.clusterID == 0x300)
        fields = {v.attributeID: v for v in colour.attributeValueList}
        assert fields[0x4001].valueUnsigned8 == mode
        assert set(fields) == {3,4,0x4000,1,0x4002,0x4003,0x4004,7,0x4001}
        assert fields[0x4002].valueUnsigned8 == 0 and fields[0x4004].valueUnsigned16 == 0
        await ctrl.SendCommand(node, COLOR, scenes.Commands.RecallScene(groupID=0, sceneID=7))
        await both(COLOR, CC, CC.Attributes.EnhancedColorMode, mode)
        await both(COLOR, CC, CC.Attributes.EnhancedCurrentHue if mode == 3 else CC.Attributes.CurrentX, first)
        await both(COLOR, CC, CC.Attributes.CurrentSaturation if mode == 3 else CC.Attributes.CurrentY, second)
    # A mode change between the first mode read and the zero timer cannot
    # combine earlier mode evidence with later coordinates into a false scene.
    # The recall is answered once it is sent; the color is what the lamp says.
    (root / "colour-mode-race").touch()
    before = len(writes())
    await controllers[0].SendCommand(node, COLOR, scenes.Commands.RecallScene(groupID=0, sceneID=7))
    assert len(writes()) == before + 1
    await both(COLOR, CC, CC.Attributes.EnhancedColorMode, 1)
    # Missing physical readback may acknowledge the command but cannot confirm
    # the scene's color or publish its requested target as observed state.
    (root / "colour-missing-state").touch()
    before = len(writes())
    try:
        await controllers[0].SendCommand(node, COLOR, scenes.Commands.RecallScene(groupID=0, sceneID=7))
        assert len(writes()) == before + 1
        for ctrl in controllers:
            assert await read(ctrl, COLOR, CC, CC.Attributes.EnhancedColorMode) == 1
    finally:
        (root / "colour-missing-state").unlink()
    colour_reads = [bytes.fromhex(r["zcl"]) for r in map(json.loads, (root/"unicast.jsonl").read_text().splitlines())
                    if r["short"] == 25 and r["cluster"] == 0x300 and bytes.fromhex(r["zcl"])[0] & 3 == 0 and bytes.fromhex(r["zcl"])[2] == 0]
    assert colour_reads and all(1 <= (len(frame)-3)//2 <= 6 for frame in colour_reads)
    assert any((len(frame)-3)//2 == 6 for frame in colour_reads), "colour reads did not use bounded batches"
    # Invalid hue and coordinate fail before transmission.
    for cmd in [CC.Commands.MoveToHue(hue=255, direction=0, transitionTime=0, **options), CC.Commands.MoveToColor(colorX=65535, colorY=1, transitionTime=0, **options)]:
        before = len(writes())
        try:
            await controllers[0].SendCommand(node, COLOR, cmd)
        except InteractionModelError:
            pass
        else:
            raise AssertionError("invalid colour command succeeded")
        assert len(writes()) == before
    # Report-only changes reach both fabrics. An invalid wire sentinel is no
    # reading, so the last one stands.
    (root / "reports").write_text("zcl 25 768 18100a0000204d01002096080030000300211027040021204e\n")
    await both(COLOR, CC, CC.Attributes.CurrentHue, 77)
    await both(COLOR, CC, CC.Attributes.CurrentX, 10000)
    (root / "reports").write_text("zcl 25 768 18110a000020ff030021ffff\n")
    (root / "reports").write_text("zcl 25 768 18120a040021834e\n")
    await both(COLOR, CC, CC.Attributes.CurrentY, 0x4e83)  # the sentinels are handled
    await both(COLOR, CC, CC.Attributes.CurrentHue, 77)
    await both(COLOR, CC, CC.Attributes.CurrentX, 10000)
    # A real coupling-limit report overrides the initial value.
    (root / "reports").write_text("zcl 25 768 18130a0d4021b400\n")
    await both(COLOR,CC,CC.Attributes.CoupleColorTempToLevelMinMireds,180)
    # An invalid one is no reading, as above.
    (root / "reports").write_text("zcl 25 768 18140a0d4021ffff\n")
    (root / "reports").write_text("zcl 25 768 18140a030021204e\n")
    await both(COLOR,CC,CC.Attributes.CurrentX,20000)
    await both(COLOR,CC,CC.Attributes.CoupleColorTempToLevelMinMireds,180)
    (root / "reports").write_text("zcl 25 768 18150a0d4021c800\n")
    await both(COLOR,CC,CC.Attributes.CoupleColorTempToLevelMinMireds,200)
    # A controller's command is answered once the radio has sent it, so a later
    # refusal is not reported to it; the command is still not retried, and the
    # state stays what the device reports rather than the requested colour.
    (root / "reports").write_text("refuse 25 768 6\n")
    before = len(writes())
    saturation = await read(controllers[0], COLOR, CC, CC.Attributes.CurrentSaturation)
    await controllers[1].SendCommand(node, COLOR, CC.Commands.MoveToHueAndSaturation(hue=150, saturation=150, transitionTime=0, **options))
    # Commands to one device run in turn: this one is sent only after the refused
    # command has finished with the device.
    await controllers[1].SendCommand(node, COLOR, CC.Commands.MoveToSaturation(saturation=saturation, transitionTime=0, **options))
    # Both read-backs are in: the hue shown is the device's, never the refused 150.
    for ctrl in controllers:
        assert await read(ctrl, COLOR, CC, CC.Attributes.CurrentHue) != 150
    assert len(writes()) == before + 2
    # Dimmable Plug-in Unit requires Lighting features, with level1 as minimum.
    # A zero target turns output off while the physical stored level clamps to1.
    for ctrl, level in [(controllers[0], 120), (controllers[1], 0)]:
        await ctrl.SendCommand(node, OUTLET, LC.Commands.MoveToLevelWithOnOff(level=level, transitionTime=0, **options))
        await both(OUTLET, LC, LC.Attributes.CurrentLevel, max(1, level))
        await both(OUTLET, C.OnOff, C.OnOff.Attributes.OnOff, level != 0)
    await controllers[0].WriteAttribute(node, [(OUTLET, LC.Attributes.OnLevel(99))])
    await both(OUTLET, LC, LC.Attributes.OnLevel, 99)
    status = await controllers[0].WriteAttribute(node, [(OUTLET, LC.Attributes.OnLevel(0))])
    from chip.interaction_model import Status
    assert all(row.Status == Status.ConstraintError for row in status), status
    await controllers[0].WriteAttribute(node, [(OUTLET, LC.Attributes.StartUpCurrentLevel(77))])
    await both(OUTLET, LC, LC.Attributes.StartUpCurrentLevel, 77)
    await controllers[1].SendCommand(node, OUTLET, C.OnOff.Commands.OffWithEffect(0, 1))
    await both(OUTLET, C.OnOff, C.OnOff.Attributes.OnOff, False)
    await controllers[0].SendCommand(node, OUTLET, C.OnOff.Commands.OnWithRecallGlobalScene())
    await both(OUTLET, C.OnOff, C.OnOff.Attributes.OnOff, True)
    print(f"PASS {phase} full colour: HS/XY/CT standard commands/reports, two fabrics, unknown/refusal and dimmable plug Lighting services", flush=True)
