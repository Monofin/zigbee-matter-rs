"""Exercise persisted scenes through two independent Matter fabrics."""
import asyncio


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

    # A command is answered once the radio has sent it; what it did follows
    # with the light's own report.
    async def until(ctrl, ep, cluster, attr, want):
        async with asyncio.timeout(5):
            while await read(ctrl, ep, cluster, attr) != want:
                await asyncio.sleep(.02)

    async def set_level(ctrl, ep, value):
        await ctrl.SendCommand(node, ep, level.Commands.MoveToLevelWithOnOff(
            level=value, transitionTime=0, optionsMask=0, optionsOverride=0))
        await until(ctrl, ep, level, level.Attributes.CurrentLevel, value)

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
            await until(other, 20, level, level.Attributes.CurrentLevel, want)
            assert (await info(ctrl, 20)).sceneValid
            assert not (await info(other, 20)).sceneValid

    # Distinct endpoints on one fabric must not overwrite CurrentScene.
    await set_level(a, 23, 99)
    await a.SendCommand(node, 23, color.Commands.MoveToColorTemperature(
        colorTemperatureMireds=250, transitionTime=0, optionsMask=1, optionsOverride=1))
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
    await until(b, 23, level, level.Attributes.CurrentLevel, 99)
    await until(b, 23, color, color.Attributes.ColorTemperatureMireds, 250)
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

    import json
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    avp = scenes.Structs.AttributeValuePairStruct
    efs = scenes.Structs.ExtensionFieldSetStruct
    # Null scene brightness is ignored (App 1.6.6.1). It must
    # neither dim to the minimum nor make the independent OFF field fail.
    await set_level(a, 20, 80)
    response = await a.SendCommand(node, 20, scenes.Commands.AddScene(0, 12, 0, "",
        [efs(6, [avp(attributeID=0, valueUnsigned8=0)]),
         efs(8, [avp(attributeID=0, valueUnsigned8=255),
                 avp(attributeID=4, valueUnsigned16=12345)])]))
    assert response.status == 0, response
    stored = await a.SendCommand(node, 20, scenes.Commands.ViewScene(0, 12))
    assert stored.extensionFieldSetStructs[1].attributeValueList[0].valueUnsigned8 == 255
    ledger_start = len((root / "unicast.jsonl").read_text().splitlines())
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 12))
    await until(b, 20, power, power.Attributes.OnOff, False)
    shown = await read(b, 20, level, level.Attributes.CurrentLevel)
    assert shown == 80, shown
    assert (await info(a, 20)).sceneValid
    sent = [json.loads(line) for line in (root / "unicast.jsonl").read_text().splitlines()[ledger_start:]]
    assert not [row for row in sent if row["cluster"] == 8 and bytes.fromhex(row["zcl"])[0] & 3 == 1], sent
    await a.SendCommand(node, 20, scenes.Commands.RemoveScene(0, 12))
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    print("PASS null scene brightness and unsupported frequency are ignored; independent power applies without a level mutation", flush=True)

    current_level = 80
    await until(a, 20, level, level.Attributes.CurrentLevel, current_level)
    response = await a.SendCommand(node, 20, scenes.Commands.AddScene(0, 8, 0, "",
        [efs(8, [avp(attributeID=0, valueUnsigned8=current_level)])]))
    assert response.status == 0, response
    missing = root / "refuse-read"
    missing.write_text("20 8 0")
    ledger_start = len((root / "unicast.jsonl").read_text().splitlines())
    try:
        # The light takes the scene and then refuses to say what it did: the
        # recall is not sent again.
        await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 8))
        async with asyncio.timeout(3):
            while missing.exists():
                await asyncio.sleep(.02)
        await set_level(a, 20, current_level)
        sent = [json.loads(line) for line in (root / "unicast.jsonl").read_text().splitlines()[ledger_start:]]
        writes = [row for row in sent if row["cluster"] == 8 and bytes.fromhex(row["zcl"])[0] & 3 == 1]
        assert len(writes) == 2, writes  # the recall, and the level after it
    finally:
        missing.unlink(missing_ok=True)
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    print("PASS a recall whose read-back is refused is not sent again", flush=True)

    # An unknown level is captured as null, which a recall ignores, and not as
    # a real value. A power-only scene does not depend on it.
    from chip.clusters.Types import NullValue
    await set_level(a, 20, 79)  # and the recall before it is over
    (root / "reports").write_text("zcl 20 8 18ee0a000020ff\n")
    async with asyncio.timeout(3):
        while await read(a, 20, level, level.Attributes.CurrentLevel) != NullValue:
            await asyncio.sleep(0.02)
    stored = await a.SendCommand(node, 20, scenes.Commands.StoreScene(0, 11))
    assert stored.status == 0, stored
    stored = await a.SendCommand(node, 20, scenes.Commands.ViewScene(0, 11))
    levels = {v.attributeID: v.valueUnsigned8 for efs in stored.extensionFieldSetStructs
              if efs.clusterID == 8 for v in efs.attributeValueList}
    assert levels[0] == 255, stored  # null, not the level from before
    await a.SendCommand(node, 20, scenes.Commands.RemoveScene(0, 11))
    response = await a.SendCommand(node, 20, scenes.Commands.AddScene(0, 10, 0, "",
        [efs(6, [avp(attributeID=0, valueUnsigned8=0)])]))
    assert response.status == 0, response
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 10))
    await until(b, 20, power, power.Attributes.OnOff, False)
    assert (await info(a, 20)).sceneValid
    await a.SendCommand(node, 20, scenes.Commands.RecallScene(0, 1))
    print("PASS StoreScene keeps an unknown level as null; power-only recall remains independent", flush=True)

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

    print("PASS Scenes store/recall physical OnOff, level and CT; endpoint and fabric isolation", flush=True)

    from scene_transition_fixtures import verify as verify_transitions
    await verify_transitions(controllers,node,root)
