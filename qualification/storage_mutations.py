"""Verify rejected group/scene edits against both fabrics after a real process exit."""
import asyncio


async def verify(controllers, node, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue

    a, b = controllers
    groups, scenes, keys = C.Groups, C.ScenesManagement, C.GroupKeyManagement
    ep, group, original, new = 20, 0x105, 193, 194
    if phase == "prepare":
        for index, ctrl in enumerate(controllers):
            fabric = (await ctrl.ReadAttribute(node, [(0, C.OperationalCredentials.Attributes.CurrentFabricIndex)]))[0][C.OperationalCredentials][C.OperationalCredentials.Attributes.CurrentFabricIndex]
            await ctrl.SendCommand(node, 0, keys.Commands.KeySetWrite(keys.Structs.GroupKeySetStruct(
                groupKeySetID=group, groupKeySecurityPolicy=0, epochKey0=bytes([index+1])*16,
                epochStartTime0=1, epochKey1=NullValue, epochStartTime1=NullValue,
                epochKey2=NullValue, epochStartTime2=NullValue)))
            mapping = (await ctrl.ReadAttribute(node, [(0, keys.Attributes.GroupKeyMap)]))[0][keys][keys.Attributes.GroupKeyMap]
            mapping = [row for row in mapping if row.groupId != group]
            mapping.append(keys.Structs.GroupKeyMapStruct(groupId=group, groupKeySetID=group, fabricIndex=fabric))
            result = await ctrl.WriteAttribute(node, [(0, keys.Attributes.GroupKeyMap(mapping))])
            assert int(result[0].Status) == 0
            result = await ctrl.SendCommand(node, ep, groups.Commands.AddGroup(group, f"original-{index}"))
            assert result.status == 0
            field = scenes.Structs.ExtensionFieldSetStruct(6, [scenes.Structs.AttributeValuePairStruct(attributeID=0, valueUnsigned8=index)])
            result = await ctrl.SendCommand(node, ep, scenes.Commands.AddScene(0, original, 0, "", [field]))
            assert result.status == 0
    elif phase != "check":
        commands = {
            "rename": groups.Commands.AddGroup(group, "must-not-stick"),
            "remove-group": groups.Commands.RemoveGroup(group),
            "clear-groups": groups.Commands.RemoveAllGroups(),
            "remove-scene": scenes.Commands.RemoveScene(0, original),
            "clear-scenes": scenes.Commands.RemoveAllScenes(0),
            "copy": scenes.Commands.CopyScene(0, 0, original, 0, new),
            "store": scenes.Commands.StoreScene(0, new),
        }
        # StoreScene requires known physical power and level. Exercise the same
        # read path before asking it to persist while the directory is read-only.
        if phase == "store":
            await a.SendCommand(node, ep, C.LevelControl.Commands.MoveToLevelWithOnOff(
                level=120, transitionTime=0, optionsMask=0, optionsOverride=0))
        try:
            async with asyncio.timeout(8):
                response = await a.SendCommand(node, ep, commands[phase])
        except Exception:
            return  # The harness separately requires a storage error and nonzero process exit.
        assert response is not None and getattr(response, "status", 0) != 0, (phase, response)
        return

    for index, ctrl in enumerate((a, b)):
        entry = await ctrl.SendCommand(node, ep, groups.Commands.ViewGroup(group))
        assert entry.status == 0 and entry.groupName == f"original-{index}", entry
        scene = await ctrl.SendCommand(node, ep, scenes.Commands.ViewScene(0, original))
        assert scene.status == 0 and scene.extensionFieldSetStructs[0].attributeValueList[0].valueUnsigned8 == index, scene
        missing = await ctrl.SendCommand(node, ep, scenes.Commands.ViewScene(0, new))
        assert missing.status == 0x8b, missing
    print("PASS both fabrics retained their original group and scene; rejected scene absent", flush=True)
