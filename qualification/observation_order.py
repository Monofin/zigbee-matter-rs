"""Exercise the ordering of a ZCL report and a multi-attribute Matter command readback."""
import asyncio


async def verify(controllers, node, root):
    from chip.clusters import Objects as C

    endpoint = 20
    trigger = root / "interleave-level-read"
    for attr, report_value, command_value, expected in [
        (0, 37, 91, 91),    # Report before this attribute's own read response.
        (1, 137, 92, 137),  # Report after CurrentLevel, before RemainingTime.
    ]:
        trigger.write_text(f"{attr} {report_value}")
        await controllers[0].SendCommand(
            node,
            endpoint,
            C.LevelControl.Commands.MoveToLevel(
                level=command_value, transitionTime=0, optionsMask=0, optionsOverride=0
            ),
        )
        # The command is answered once sent; its read-back follows.
        try:
            async with asyncio.timeout(2):
                while trigger.exists():
                    await asyncio.sleep(0.025)
        except TimeoutError:
            raise AssertionError("serial fixture did not inject the interleaved report")
        level = C.LevelControl.Attributes.CurrentLevel
        preset = C.LevelControl.Attributes.OnLevel
        for controller in controllers:
            async with asyncio.timeout(2):
                while True:
                    result = await controller.ReadAttribute(node, [(endpoint, level), (endpoint, preset)])
                    values = result[endpoint][C.LevelControl]
                    if (values[level], values[preset]) == (expected, 121):
                        break
                    await asyncio.sleep(0.025)
    print("PASS interleaved report before/after CurrentLevel read, independent OnLevel retained, both Matter fabrics", flush=True)
