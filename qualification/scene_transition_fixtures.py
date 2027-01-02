"""Observe a scene's validity through actual Matter subscriptions."""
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
    async def settled(want):
        async with asyncio.timeout(6):
            while await state()!=(want,0):await asyncio.sleep(.04)
    command=scenes.Commands.AddScene(0,12,1600,"",[efs(8,[avp(attributeID=0,valueUnsigned8=180)])])
    assert (await a.SendCommand(node,20,command)).status==0
    await set_level(a,60)
    await settled(60)
    # The recalled scene is the fabric's own from the moment the light took it
    # (App 1.4.9.6), and the fade that follows does not end it.
    await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
    async with asyncio.timeout(2):
        while not 0<(await state())[1]<=16:await asyncio.sleep(.02)
    row=await info(a)
    assert row.currentScene==12 and row.sceneValid,row
    await settled(180)
    assert (await info(a)).sceneValid
    # A direct control from another fabric ends the scene, and a level that
    # happens to equal the scene's does not revive it.
    q=asyncio.Queue();loop=asyncio.get_running_loop()
    sub=await a.ReadAttribute(node,[(20,scenes.Attributes.FabricSceneInfo)],reportInterval=(0,2))
    sub.SetAttributeUpdateCallback(lambda path,tx:loop.call_soon_threadsafe(q.put_nowait,tx.GetAttribute(path)))
    try:
        await set_level(a,60)
        await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
        await set_level(b,30)
        async with asyncio.timeout(4):
            while True:
                rows=await q.get()
                if rows and rows[0].currentScene==12 and not rows[0].sceneValid and not (await info(a)).sceneValid:break
    finally:sub.Shutdown()
    await set_level(b,180)
    await settled(180)
    assert not (await info(a)).sceneValid
    # Removing and recreating equal bytes is a new scene generation.
    await set_level(a,60)
    await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
    await a.SendCommand(node,20,scenes.Commands.RemoveScene(0,12))
    await a.SendCommand(node,20,command)
    await settled(180)
    assert not (await info(a)).sceneValid
    # A newer scene on the other fabric wins; the earlier fabric stays invalid.
    await set_level(a,40)
    await a.SendCommand(node,20,scenes.Commands.RecallScene(0,12))
    await b.SendCommand(node,20,scenes.Commands.RecallScene(0,1,200))
    await settled(130)
    row=await info(b)
    assert row.currentScene==1 and row.sceneValid,row
    assert not (await info(a)).sceneValid
    await a.SendCommand(node,20,scenes.Commands.RemoveScene(0,12))
    print("PASS scene transitions: valid from the recall through its fade; direct control, equal-record replacement and cross-fabric recall end it; subscription",flush=True)
