"""Exercise persisted scenes through two independent Matter fabrics."""
async def verify(controllers, node, phase, root):
    from chip.clusters import Objects as C
    from chip.interaction_model import InteractionModelError, Status
    scenes, level, power, color = C.ScenesManagement, C.LevelControl, C.OnOff, C.ColorControl
    a, b = controllers

    async def info(ctrl, ep):
        attr = scenes.Attributes.FabricSceneInfo
        result = await ctrl.ReadAttribute(node, [(ep, attr)])
        rows = result[ep][scenes][attr]
        return rows[0] if rows else None

    async def read(ctrl, ep, cluster, attr):
        result = await ctrl.ReadAttribute(node, [(ep, attr)])
        return result[ep][cluster][attr]

    async def set_level(ctrl, ep, value):
        await ctrl.SendCommand(node, ep, level.Commands.MoveToLevelWithOnOff(
            level=value, transitionTime=0, optionsMask=0, optionsOverride=0))
        # The projection acknowledgement is part of RecallScene. Ordinary
        # direct invokes retain their independent asynchronous reporting path.
        import asyncio
        async with asyncio.timeout(3):
            while await read(ctrl, ep, level, level.Attributes.CurrentLevel) != value:
                await asyncio.sleep(0.02)

    if phase == "restore":
        for ctrl, want in [(a, 80), (b, 130)]:
            scene = await ctrl.SendCommand(node, 20, scenes.Commands.ViewScene(0, 1))
            assert scene.status == 0, scene
            captured = {efs.clusterID: efs.attributeValueList for efs in scene.extensionFieldSetStructs}
            assert captured[8][0].valueUnsigned8 == want, scene
            assert len(captured[8]) == 2 and captured[8][1].attributeID == 4
            assert captured[8][1].valueUnsigned16 == 0, scene
        print("PASS Scenes retain independent fabric records across process restart", flush=True)
    else:
        for ctrl, value in [(a, 80), (b, 130)]:
            await set_level(ctrl, 20, value)
            scene = await ctrl.SendCommand(node, 20, scenes.Commands.StoreScene(0, 1))
            assert scene.status == 0, scene
            assert (await info(ctrl, 20)).sceneValid
            stored = await ctrl.SendCommand(node, 20, scenes.Commands.ViewScene(0, 1))
            fields = next(efs.attributeValueList for efs in stored.extensionFieldSetStructs if efs.clusterID == 8)
            assert [(field.attributeID, field.valueUnsigned16) for field in fields[1:]] == [(4, 0)], fields
        # Same scene identifiers mean different physical state on each fabric.
        for ctrl, other, want in [(a, b, 80), (b, a, 130)]:
            await ctrl.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
            assert await read(other, 20, level, level.Attributes.CurrentLevel) == want
            assert (await info(ctrl, 20)).sceneValid
            assert not (await info(other, 20)).sceneValid

    if phase == "restore":
        # An old persisted record may predate current validation. Its first
        # field is valid OFF, its later level has the wrong type. Reject the whole
        # recall before sending even that valid first radio command.
        stored = await a.SendCommand(node, 20, scenes.Commands.ViewScene(0, 9))
        assert stored.status == 0, stored
        assert stored.extensionFieldSetStructs[0].clusterID == 6
        assert stored.extensionFieldSetStructs[0].attributeValueList[0].valueUnsigned8 == 0
        assert stored.extensionFieldSetStructs[1].clusterID == 8
        assert stored.extensionFieldSetStructs[1].attributeValueList[0].valueUnsigned16 == 74
        before = (root / "unicast.jsonl").read_text()
        try:
            await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 9))
        except InteractionModelError as error:
            assert error.status == Status.ConstraintError, error
        else:
            raise AssertionError("malformed restored scene was accepted")
        assert (root / "unicast.jsonl").read_text() == before
        print("PASS malformed later restored scene field rejects recall with zero radio writes", flush=True)

    # Distinct endpoints on one fabric must not overwrite CurrentScene.
    await set_level(a, 23, 99)
    await a.SendCommand(node, 23, color.Commands.MoveToColorTemperature(
        colorTemperatureMireds=250, transitionTime=0, optionsMask=1, optionsOverride=1))
    import asyncio
    async with asyncio.timeout(3):
        while await read(a, 23, color, color.Attributes.ColorTemperatureMireds) != 250:
            await asyncio.sleep(0.02)
    scene = await a.SendCommand(node, 23, scenes.Commands.StoreScene(0, 2))
    assert scene.status == 0, scene
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    assert (await info(a, 20)).currentScene == 1 and (await info(a, 20)).sceneValid
    assert (await info(a, 23)).currentScene == 2 and (await info(a, 23)).sceneValid
    await set_level(a, 23, 45)
    await a.SendCommand(node, 23, color.Commands.MoveToColorTemperature(
        colorTemperatureMireds=300, transitionTime=0, optionsMask=1, optionsOverride=1))
    await a.SendCommand(node, 23, scenes.Commands.RecallScene(0, 2))
    assert await read(b, 23, level, level.Attributes.CurrentLevel) == 99
    assert await read(b, 23, color, color.Attributes.ColorTemperatureMireds) == 250
    assert (await info(a, 23)).sceneValid
    assert (await info(a, 20)).currentScene == 1 and (await info(a, 20)).sceneValid
    # SceneInfo changes must carry a new data version: another fabric's
    # physical level command invalidates this scene and reaches subscribers.
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    loop = asyncio.get_running_loop()
    updates = asyncio.Queue()
    subscription = await a.ReadAttribute(node, [(20, scenes.Attributes.FabricSceneInfo)],
                                         reportInterval=(0, 2))
    def updated(path, transaction):
        loop.call_soon_threadsafe(updates.put_nowait, transaction.GetAttribute(path))
    subscription.SetAttributeUpdateCallback(updated)
    try:
        await set_level(b, 20, 81)
        async with asyncio.timeout(4):
            while True:
                rows = await updates.get()
                if rows and rows[0].currentScene == 1 and not rows[0].sceneValid:
                    break
    finally:
        subscription.Shutdown()
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    print("PASS physical scene invalidation reaches SceneInfo subscription with changed data version", flush=True)

    # A scene that already matches cached state still needs command-specific
    # physical confirmation. A successful command ACK plus unsupported readback
    # must not validate it or trigger a retry.
    import json
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    avp = scenes.Structs.AttributeValuePairStruct
    efs = scenes.Structs.ExtensionFieldSetStruct
    # Null scene brightness is ignored by Level Control 1.6.6.1. It must
    # neither dim to the minimum nor make the independent OFF field fail.
    for null_level in (0, 255):
        await set_level(a, 20, 80)
        response = await a.SendCommand(node, 20, scenes.Commands.AddScene(0, 12, 0, "",
            [efs(6, [avp(attributeID=0, valueUnsigned8=0)]),
             efs(8, [avp(attributeID=0, valueUnsigned8=null_level),
                     avp(attributeID=4, valueUnsigned16=12345)])]))
        assert response.status == 0, response
        stored = await a.SendCommand(node, 20, scenes.Commands.ViewScene(0, 12))
        assert stored.extensionFieldSetStructs[1].attributeValueList[0].valueUnsigned8 == null_level
        ledger_start = len((root / "unicast.jsonl").read_text().splitlines())
        await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 12))
        assert not await read(b, 20, power, power.Attributes.OnOff)
        assert await read(b, 20, level, level.Attributes.CurrentLevel) == 80
        assert (await info(a, 20)).sceneValid
        sent = [json.loads(line) for line in (root / "unicast.jsonl").read_text().splitlines()[ledger_start:]]
        assert not [row for row in sent if row["cluster"] == 8 and bytes.fromhex(row["zcl"])[0] & 3 == 1], sent
    await a.SendCommand(node, 20, scenes.Commands.RemoveScene(0, 12))
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    print("PASS null scene brightness and unsupported frequency are ignored; independent power applies without a level mutation", flush=True)

    current_level = await read(a, 20, level, level.Attributes.CurrentLevel)
    response = await a.SendCommand(node, 20, scenes.Commands.AddScene(0, 8, 0, "",
        [efs(8, [avp(attributeID=0, valueUnsigned8=current_level)])]))
    assert response.status == 0, response
    missing = root / "refuse-read"
    missing.write_text("20 8 0")
    ledger_start = len((root / "unicast.jsonl").read_text().splitlines())
    try:
        try:
            await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 8))
        except InteractionModelError as error:
            assert error.status == Status.Failure, error
        else:
            raise AssertionError("cached equal state validated a scene without new readback")
        state = await info(a, 20)
        assert not state.sceneValid and state.currentScene != 8, state
        assert not missing.exists(), "read refusal must actually be exercised"
        sent = [json.loads(line) for line in (root / "unicast.jsonl").read_text().splitlines()[ledger_start:]]
        writes = [row for row in sent if row["cluster"] == 8 and bytes.fromhex(row["zcl"])[0] & 3 == 1]
        assert len(writes) == 1, writes
    finally:
        missing.unlink(missing_ok=True)
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    print("PASS scene ACK with absent readback cannot validate cached equal state; no resend", flush=True)

    # Unknown level cannot be captured as a real scene value, but a power-only
    # scene must not depend on this unrelated unknown attribute.
    from chip.clusters.Types import NullValue
    (root / "reports").write_text("zcl 20 8 18ee0a000020ff\n")
    async with asyncio.timeout(3):
        while await read(a, 20, level, level.Attributes.CurrentLevel) != NullValue:
            await asyncio.sleep(0.02)
    try:
        await a.SendCommand(node, 20, scenes.Commands.StoreScene(0, 11))
    except InteractionModelError as error:
        assert error.status == Status.Failure, error
    else:
        raise AssertionError("StoreScene captured unknown level as a physical value")
    absent = await a.SendCommand(node, 20, scenes.Commands.ViewScene(0, 11))
    assert absent.status == 0x8b, absent
    response = await a.SendCommand(node, 20, scenes.Commands.AddScene(0, 10, 0, "",
        [efs(6, [avp(attributeID=0, valueUnsigned8=0)])]))
    assert response.status == 0, response
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 10))
    assert not await read(b, 20, power, power.Attributes.OnOff)
    assert (await info(a, 20)).sceneValid
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    print("PASS StoreScene refuses unknown level; power-only recall remains independent", flush=True)

    # Removing/re-adding a group must not resurrect its scenes, and must leave
    # the other fabric's identically numbered group and scene intact.
    group = 0x105
    for index, ctrl in enumerate(controllers):
        response = await ctrl.SendCommand(node, 20, C.Groups.Commands.AddGroup(group, f"fabric-{index}"))
        assert response.status == 0, response
        response = await ctrl.SendCommand(node, 20, scenes.Commands.StoreScene(group, 7))
        assert response.status == 0, response
    for remove in [C.Groups.Commands.RemoveGroup(group), C.Groups.Commands.RemoveAllGroups()]:
        await a.SendCommand(node, 20, remove)
        response = await a.SendCommand(node, 20, C.Groups.Commands.AddGroup(group, "fabric-0"))
        assert response.status == 0, response
        absent = await a.SendCommand(node, 20, scenes.Commands.ViewScene(group, 7))
        assert absent.status == 0x8b, absent
        peer = await b.SendCommand(node, 20, scenes.Commands.ViewScene(group, 7))
        assert peer.status == 0, peer
        if isinstance(remove, C.Groups.Commands.RemoveGroup):
            response = await a.SendCommand(node, 20, scenes.Commands.StoreScene(group, 7))
            assert response.status == 0, response
    print("PASS removing and re-adding a group cannot resurrect scenes; other fabric preserved", flush=True)

    print("PASS Scenes store/recall physical OnOff, level and CT; endpoint and fabric isolation; projection-confirmed validity", flush=True)

    from scene_transition_fixtures import verify as verify_transitions
    await verify_transitions(controllers,node,root)

    if phase == "commission":
        # Seed a valid persisted scene, then alter only its stored level after
        # the last scene mutation in this phase. The next process loads it as
        # if it came from an older implementation lacking value validation.
        avp = scenes.Structs.AttributeValuePairStruct
        efs = scenes.Structs.ExtensionFieldSetStruct
        response = await a.SendCommand(node, 20, scenes.Commands.AddScene(
            0, 9, 0, "", [efs(6, [avp(attributeID=0, valueUnsigned8=0)]),
                          efs(8, [avp(attributeID=0, valueUnsigned8=74)])]))
        assert response.status == 0, response
        from chip.tlv import TLVReader, TLVWriter, uint
        partitions = []
        for candidate in (root / "state" / "fabrics").glob("k_*"):
            if int(candidate.name[2:], 16) < 0x2100:
                continue
            partition = TLVReader(candidate.read_bytes()).get()["Any"]
            if partition[0] == 20:
                partitions.append((candidate, partition))
        assert len(partitions) == 1, partitions
        path, state = partitions[0]
        record = next(row for row in state[1][0] if row[1] == 20 and row[3] == 9)
        fields = TLVReader(bytes([0x16]) + record[5]).get()["Any"]
        assert fields[0][0] == 6 and fields[1][0] == 8
        del fields[1][1][0][1]
        fields[1][1][0][3] = uint(74)
        writer = TLVWriter()
        writer.put(None, fields)
        record[5] = bytes(writer.encoding)[1:]
        writer = TLVWriter()
        writer.put(None, state)
        path.write_bytes(writer.encoding)
