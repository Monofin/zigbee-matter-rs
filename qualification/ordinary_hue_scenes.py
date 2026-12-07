"""Exact ordinary-hue scenes using two real Matter controller fabrics.

The serial peer intentionally does not equate ordinary hue with enhanced hue.
The wire scene stays revision-9 compliant; its private supplement never leaks.
"""
import asyncio
import json


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.interaction_model import InteractionModelError
    from chip.clusters.Types import NullValue

    endpoint = 170
    scenes, color, level = C.ScenesManagement, C.ColorControl, C.LevelControl
    avp, efs = scenes.Structs.AttributeValuePairStruct, scenes.Structs.ExtensionFieldSetStruct
    targets = [(44, 88), (213, 144)]
    options = dict(optionsMask=1, optionsOverride=1)

    async def read(controller, cluster, attribute):
        return (await controller.ReadAttribute(node, [(endpoint, attribute)]))[endpoint][cluster][attribute]

    async def move(controller, hue, saturation):
        await controller.SendCommand(node, endpoint, color.Commands.MoveToHueAndSaturation(
            hue=hue, saturation=saturation, transitionTime=0, **options))

    async def confirm(hue, saturation):
        for controller in controllers:
            async with asyncio.timeout(4):
                while True:
                    attrs = [color.Attributes.CurrentHue, color.Attributes.CurrentSaturation,
                             color.Attributes.EnhancedColorMode, color.Attributes.RemainingTime]
                    values = (await controller.ReadAttribute(node, [(endpoint, attr) for attr in attrs]))[endpoint][color]
                    if [values[attr] for attr in attrs] == [hue, saturation, 0, 0]:
                        break
                    await asyncio.sleep(.025)

    def colour_writes():
        return [bytes.fromhex(row["zcl"]) for row in
                map(json.loads, (root / "unicast.jsonl").read_text().splitlines())
                if row["short"] == 25 and row["cluster"] == 0x300
                and bytes.fromhex(row["zcl"])[0] & 3 == 1]

    for controller, (hue, saturation) in zip(controllers, targets, strict=True):
        if phase != "restore":
            await controller.SendCommand(node, endpoint, level.Commands.MoveToLevelWithOnOff(
                level=120, transitionTime=0, **options))
            await move(controller, hue, saturation)
            result = await controller.SendCommand(node, endpoint, scenes.Commands.StoreScene(0, 14))
            assert result.status == 0, result
        result = await controller.SendCommand(node, endpoint, scenes.Commands.ViewScene(0, 14))
        assert result.status == 0, result
        fields = next(row for row in result.extensionFieldSetStructs if row.clusterID == 0x300)
        values = {item.attributeID: item for item in fields.attributeValueList}
        assert set(values) == {3, 4, 0x4000, 1, 0x4002, 0x4003, 0x4004, 7, 0x4001}
        assert values[0x4001].valueUnsigned8 == 0
        assert values[1].valueUnsigned8 == saturation
        await move(controllers[1], 101, 30)
        before = len(colour_writes())
        await controller.SendCommand(node, endpoint, scenes.Commands.RecallScene(0, 14))
        sent = colour_writes()[before:]
        assert len(sent) == 1 and sent[0][2:5] == bytes([6, hue, saturation]), sent
        await confirm(hue, saturation)
        info = await read(controller, scenes, scenes.Attributes.FabricSceneInfo)
        assert info and info[0].currentScene == 14 and info[0].sceneValid, info

    # Copy retains exact captured hue. AddScene replacement must clear it and
    # honour the last cluster and last attribute without dispatching the first.
    controller = controllers[0]
    result = await controller.SendCommand(node, endpoint, scenes.Commands.CopyScene(0, 0, 14, 0, 15))
    assert result.status == 0, result
    await move(controllers[1], 101, 30)
    await controller.SendCommand(node, endpoint, scenes.Commands.RecallScene(0, 15))
    await confirm(*targets[0])
    result = await controller.SendCommand(node, endpoint, scenes.Commands.AddScene(0, 15, 0, "", [
        efs(8, [avp(attributeID=0, valueUnsigned8=55)]),
        efs(8, [avp(attributeID=0, valueUnsigned8=66), avp(attributeID=0, valueUnsigned8=77)]),
    ]))
    assert result.status == 0, result
    result = await controller.SendCommand(node, endpoint, scenes.Commands.ViewScene(0, 15))
    assert len(result.extensionFieldSetStructs) == 1
    fields = result.extensionFieldSetStructs[0].attributeValueList
    assert len(fields) == 1 and fields[0].valueUnsigned8 == 77
    before = len(colour_writes())
    await controller.SendCommand(node, endpoint, scenes.Commands.RecallScene(0, 15))
    assert len(colour_writes()) == before, "AddScene retained hidden colour capture"
    assert await read(controller, level, level.Attributes.CurrentLevel) == 77

    # A nonzero group may use scene zero. It remains scoped to that fabric.
    group = 0x321
    keys = C.GroupKeyManagement
    original = (await controller.ReadAttribute(node, [(0, keys.Attributes.GroupKeyMap)]))[0][keys][keys.Attributes.GroupKeyMap]
    fabric = (await controller.ReadAttribute(node, [(0, C.OperationalCredentials.Attributes.CurrentFabricIndex)]))[0][C.OperationalCredentials][C.OperationalCredentials.Attributes.CurrentFabricIndex]
    await controller.SendCommand(node, 0, keys.Commands.KeySetWrite(keys.Structs.GroupKeySetStruct(
        groupKeySetID=group, groupKeySecurityPolicy=0, epochKey0=bytes([0x32])*16, epochStartTime0=1,
        epochKey1=NullValue, epochStartTime1=NullValue, epochKey2=NullValue, epochStartTime2=NullValue)))
    mapped = await controller.WriteAttribute(node, [(0, keys.Attributes.GroupKeyMap([
        *[row for row in original if row.groupId != group],
        keys.Structs.GroupKeyMapStruct(groupId=group, groupKeySetID=group, fabricIndex=fabric)]))])
    assert all(int(row.Status) == 0 for row in mapped), mapped
    added = await controller.SendCommand(node, endpoint, C.Groups.Commands.AddGroup(group, ""))
    assert added.status == 0, added
    stored = await controller.SendCommand(node, endpoint, scenes.Commands.StoreScene(group, 0))
    assert stored.status == 0, stored
    await move(controllers[1], 101, 30)
    await controller.SendCommand(node, endpoint, scenes.Commands.RecallScene(group, 0))
    await confirm(*targets[0])
    absent = await controllers[1].SendCommand(node, endpoint, scenes.Commands.ViewScene(group, 0))
    assert absent.status != 0, absent
    await controller.SendCommand(node, endpoint, C.Groups.Commands.RemoveGroup(group))
    restored = await controller.WriteAttribute(node, [(0, keys.Attributes.GroupKeyMap(original))])
    assert all(int(row.Status) == 0 for row in restored), restored
    await controller.SendCommand(node, 0, keys.Commands.KeySetRemove(group))
    await controller.SendCommand(node, endpoint, scenes.Commands.RemoveScene(0, 15))

    # A radio ACK without confirmation does not produce SceneValid or a retry.
    fault = root / "colour-missing-state"
    fault.touch()
    before = len(colour_writes())
    try:
        try:
            await controller.SendCommand(node, endpoint, scenes.Commands.RecallScene(0, 14))
        except InteractionModelError:
            pass
        else:
            raise AssertionError("ordinary hue scene accepted without physical readback")
        assert len(colour_writes()) == before + 1
        info = await read(controller, scenes, scenes.Attributes.FabricSceneInfo)
        assert not info[0].sceneValid, info
        try:
            await controller.SendCommand(node, endpoint, scenes.Commands.StoreScene(0, 16))
        except InteractionModelError:
            pass
        else:
            raise AssertionError("unknown ordinary hue was captured")
    finally:
        fault.unlink(missing_ok=True)
    absent = await controller.SendCommand(node, endpoint, scenes.Commands.ViewScene(0, 16))
    assert absent.status != 0, absent
    await move(controller, *targets[0])
    print(f"PASS {phase} ordinary HS scenes: exact fabric-local capture/copy/restore, standard wire EFS, duplicate and scene-zero semantics, missing readback", flush=True)
