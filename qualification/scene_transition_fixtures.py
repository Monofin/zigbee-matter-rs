"""Observe scene completion and cancellation through actual Matter subscriptions."""
import asyncio

async def verify(controllers,node,root):
    from chip.clusters import Objects as C
    a,b=controllers
    scenes=C.ScenesManagement; level=C.LevelControl
    avp=scenes.Structs.AttributeValuePairStruct
    efs=scenes.Structs.ExtensionFieldSetStruct
    async def info(ctrl):
        attr=scenes.Attributes.FabricSceneInfo
        rows=(await ctrl.ReadAttribute(node,[(20,attr)]))[20][scenes][attr]
        return rows[0] if rows else None
    async def state():
        values=(await b.ReadAttribute(node,[(20,level)]))[20][level]
        return values[level.Attributes.CurrentLevel],values[level.Attributes.RemainingTime]
    async def set_level(ctrl,value):
        await ctrl.SendCommand(node,20,level.Commands.MoveToLevel(level=value,transitionTime=0,optionsMask=1,optionsOverride=1))
    async def finished(ctrl,scene,want):
        async with asyncio.timeout(6):
            while True:
                row=await info(ctrl)
                if row and row.currentScene==scene and row.sceneValid:
                    assert await state()==(want,0)
                    return
                await asyncio.sleep(.04)
    command=scenes.Commands.AddScene(0,12,1600,"",[efs(8,[avp(attributeID=0,valueUnsigned8=180)])])
    assert (await a.SendCommand(node,20,command)).status==0
    await set_level(a,60)
    q=asyncio.Queue();loop=asyncio.get_running_loop()
    sub=await a.ReadAttribute(node,[(20,scenes.Attributes.FabricSceneInfo)],reportInterval=(0,2))
    sub.SetAttributeUpdateCallback(lambda path,tx:loop.call_soon_threadsafe(q.put_nowait,tx.GetAttribute(path)))
    try:
        await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
        assert not (await info(a)).sceneValid,"fade accepted, but not finished"
        assert (await state())[1]>0
        await finished(a,12,180)
        async with asyncio.timeout(4):
            while True:
                rows=await q.get()
                if rows and rows[0].currentScene==12 and rows[0].sceneValid:break
    finally:sub.Shutdown()
    # A direct control from another fabric supersedes the pending scene. Later
    # coincidence with the old target must not revive it.
    await set_level(a,60)
    await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
    await set_level(b,30)
    assert not (await info(a)).sceneValid
    await set_level(b,180)
    await asyncio.sleep(.15)
    assert not (await info(a)).sceneValid
    # Unknown physical remaining time cancels pending validity. A later target
    # report must not turn an uncertain old recall into a valid scene.
    await set_level(a,60)
    await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
    (root / "reports").write_text("zcl 20 8 18120a010021ffff\n")
    async with asyncio.timeout(1):
        while (await state())[1] != 65535: await asyncio.sleep(.02)
    async with asyncio.timeout(6):
        while await state() != (180,0): await asyncio.sleep(.04)
    assert not (await info(a)).sceneValid
    # Removing and recreating equal bytes is a new scene generation.
    await set_level(a,60)
    await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
    await a.SendCommand(node,20,scenes.Commands.RemoveScene(0,12))
    await a.SendCommand(node,20,command)
    async with asyncio.timeout(6):
        while await state()!=(180,0):await asyncio.sleep(.04)
    assert not (await info(a)).sceneValid
    # A newer scene on the other fabric wins; the earlier fabric stays invalid.
    await set_level(a,40)
    await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
    await b.SendCommand(node,20,scenes.Commands.RecallScene(0,1,200))
    await finished(b,1,130)
    assert not (await info(a)).sceneValid
    await a.SendCommand(node,20,scenes.Commands.RemoveScene(0,12))
    print("PASS scene transitions: valid only at confirmed target and RemainingTime zero; subscription completion; unknown remaining time, direct control, equal-record replacement and cross-fabric recall cancel pending validity",flush=True)
