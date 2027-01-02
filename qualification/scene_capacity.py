"""A full scene allocation on one endpoint must not consume another's quota."""

async def verify(controllers, node, phase):
    from chip.clusters import Objects as C
    scenes = C.ScenesManagement
    controller = controllers[0]
    full_endpoint, independent_endpoint = 170, 171
    avp, efs = scenes.Structs.AttributeValuePairStruct, scenes.Structs.ExtensionFieldSetStruct

    async def members(endpoint):
        return await controller.SendCommand(node, endpoint, scenes.Commands.GetSceneMembership(0))

    before = await members(independent_endpoint)
    source = await members(full_endpoint)
    initial = set(source.sceneList)
    for endpoint, held in ((independent_endpoint, before), (full_endpoint, source)):
        table = scenes.Attributes.SceneTableSize
        size = (await controller.ReadAttribute(node, [(endpoint, table)]))[endpoint][scenes][table]
        assert size == 128, size
        # One fabric may use less than half of the table (App 1.4.6).
        assert held.capacity + len(held.sceneList) == 63, held
    created = []
    try:
        for identifier in range(40, 255):
            if identifier in initial:
                continue
            current = await members(full_endpoint)
            if current.capacity == 0:
                break
            result = await controller.SendCommand(node, full_endpoint, scenes.Commands.AddScene(
                0, identifier, 0, "", [efs(6, [avp(attributeID=0, valueUnsigned8=1)])]))
            assert result.status == 0, result
            created.append(identifier)
        assert (await members(full_endpoint)).capacity == 0
        after = await members(independent_endpoint)
        assert after.capacity == before.capacity, (before, after)
        assert created
        # Replacing a record requires no new slot, including CopyScene.
        result = await controller.SendCommand(node, full_endpoint, scenes.Commands.CopyScene(
            0, 0, 14, 0, created[0]))
        assert result.status == 0, result
        copied = await controller.SendCommand(node, full_endpoint, scenes.Commands.ViewScene(0, created[0]))
        assert any(row.clusterID == 0x300 for row in copied.extensionFieldSetStructs)
        # This independently supported endpoint still accepts a new scene.
        result = await controller.SendCommand(node, independent_endpoint, scenes.Commands.AddScene(
            0, 40, 0, "", [efs(6, [avp(attributeID=0, valueUnsigned8=1)])]))
        assert result.status == 0, result
        await controller.SendCommand(node, independent_endpoint, scenes.Commands.RemoveScene(0, 40))
    finally:
        for identifier in created:
            await controller.SendCommand(node, full_endpoint, scenes.Commands.RemoveScene(0, identifier))
    restored = await members(full_endpoint)
    assert set(restored.sceneList) == initial
    print(f"PASS {phase} independent per-endpoint scene capacity and overwrite at full allocation", flush=True)
