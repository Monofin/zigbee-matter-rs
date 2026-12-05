"""Bounded physical dimming check. Restore the confirmed level and power after the trial."""
import asyncio


async def verify(controllers,node,ep):
    from chip.clusters import Objects as C

    level=C.LevelControl
    power=C.OnOff
    async def state(controller):
        reading=await controller.ReadAttribute(node,[(ep,level.Attributes.CurrentLevel),(ep,power.Attributes.OnOff)])
        return reading[ep][level][level.Attributes.CurrentLevel], reading[ep][power][power.Attributes.OnOff]

    async def both(expected):
        async with asyncio.timeout(8):
            while True:
                if all(s==expected for s in [await state(c) for c in controllers]):
                    return
                await asyncio.sleep(.15)

    async with asyncio.timeout(30):
        while True:
            original=await state(controllers[0])
            if isinstance(original[0],int) and not isinstance(original[0],bool) and 1<=original[0]<=254 and type(original[1]) is bool:
                break
            await asyncio.sleep(.25)
    await both(original)
    print("BASELINE lamp level and power", *original, flush=True)
    def move(value):
        return level.Commands.MoveToLevelWithOnOff(level=value, transitionTime=0, optionsMask=0, optionsOverride=0)
    value=128 if original[0]!=128 else 160
    try:
        await controllers[0].SendCommand(node,ep,move(value))
        await both((value,True))
        await controllers[1].SendCommand(node,ep,power.Commands.On())
        await both((value, True))
        print("PASS physical idempotent On with correlated device acceptance",flush=True)
        print("PASS physical dimming command and verified level on both fabrics",value,flush=True)
    finally:
        await controllers[1].SendCommand(node,ep,move(original[0]))
        if not original[1]:
            await controllers[1].SendCommand(node,ep,power.Commands.Off())
        await both(original)
        print("PASS original lamp level and power restored",flush=True)
