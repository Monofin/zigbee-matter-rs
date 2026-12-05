"""Matter group membership is fabric-scoped and survives bridge restarts."""
async def verify(controllers, node, phase, root):
    from chip.clusters import Objects as C
    groups = C.Groups
    keys = C.GroupKeyManagement
    from chip.clusters.Types import NullValue
    creds = C.OperationalCredentials
    ep, group = 20, 0x105
    for index, ctrl in enumerate(controllers):
        result = await ctrl.ReadAttribute(node, [(0, creds.Attributes.CurrentFabricIndex)])
        fabric = result[0][creds][creds.Attributes.CurrentFabricIndex]
        if phase == "commission":
            key = keys.Structs.GroupKeySetStruct(
                groupKeySetID=0x105, groupKeySecurityPolicy=0,
                epochKey0=bytes([index + 1]) * 16, epochStartTime0=1,
                epochKey1=NullValue, epochStartTime1=NullValue,
                epochKey2=NullValue, epochStartTime2=NullValue,
            )
            await ctrl.SendCommand(node, 0, keys.Commands.KeySetWrite(key))
        response = await ctrl.SendCommand(node, ep, groups.Commands.ViewGroup(group))
        if phase == "restore":
            assert response.status == 0 and response.groupName == f"fabric-{index}", response
        else:
            assert response.status == 0x8b, response
            result = await ctrl.WriteAttribute(node, [(0, keys.Attributes.GroupKeyMap([
                keys.Structs.GroupKeyMapStruct(groupId=group, groupKeySetID=0x105, fabricIndex=fabric)
            ]))])
            assert all(int(r.Status) == 0 for r in result), result
            # A non-identifying endpoint must not acquire membership.
            await ctrl.SendCommand(node, ep, groups.Commands.AddGroupIfIdentifying(group, f"fabric-{index}"))
            response = await ctrl.SendCommand(node, ep, groups.Commands.ViewGroup(group))
            assert response.status == 0x8b, response
            await ctrl.SendCommand(node, ep, C.Identify.Commands.Identify(3))
            await ctrl.SendCommand(node, ep, groups.Commands.AddGroupIfIdentifying(group, f"fabric-{index}"))
            response = await ctrl.SendCommand(node, ep, groups.Commands.ViewGroup(group))
            assert response.status == 0 and response.groupName == f"fabric-{index}", response
            await ctrl.SendCommand(node, ep, C.Identify.Commands.Identify(0))
    for index, ctrl in enumerate(controllers):
        response = await ctrl.SendCommand(node, ep, groups.Commands.ViewGroup(group))
        assert response.status == 0 and response.groupName == f"fabric-{index}", response
        membership = await ctrl.SendCommand(node, ep, groups.Commands.GetGroupMembership([]))
        assert membership.groupList == [group], membership
    # Fail before any file replacement. A rejected mutation must restore both
    # membership and the previously committed group name in memory.
    from chip.interaction_model import InteractionModelError
    fabric_dir = root / "state" / "fabrics"
    fabric_dir.chmod(0o500)
    try:
        for command in (groups.Commands.AddGroup(group, "must-not-stick"),
                        groups.Commands.RemoveGroup(group),
                        groups.Commands.RemoveAllGroups()):
            try:
                await controllers[0].SendCommand(node, ep, command)
            except InteractionModelError:
                pass
            else:
                raise AssertionError("group mutation reported success after persistence failure")
            unchanged = await controllers[0].SendCommand(node, ep, groups.Commands.ViewGroup(group))
            assert unchanged.status == 0 and unchanged.groupName == "fabric-0", unchanged
    finally:
        fabric_dir.chmod(0o700)
    print("PASS Groups persistence failures return errors and restore prior in-memory membership", flush=True)
    if phase == "restore":
        response = await controllers[0].SendCommand(node, ep, groups.Commands.RemoveGroup(group))
        assert response.status == 0, response
        response = await controllers[1].SendCommand(node, ep, groups.Commands.ViewGroup(group))
        assert response.status == 0 and response.groupName == "fabric-1", response
    print("PASS Matter Groups fabric isolation, physical Identify coupling, persistence and scoped removal", flush=True)

    from group_multicast_fixtures import verify as verify_multicast
    await verify_multicast(controllers, node, phase, root)
