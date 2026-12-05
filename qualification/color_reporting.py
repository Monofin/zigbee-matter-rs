"""Colour subscriptions follow readiness rules while reads remain immediate."""
import asyncio
import time


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    color = C.ColorControl
    coordinate = color.Attributes.CurrentX
    timer = color.Attributes.RemainingTime
    endpoint = 170
    subscriptions = []
    records = [[], []]
    loop = asyncio.get_running_loop()

    def physical(x, remaining):
        frame = bytes([0x18, 0x51, 10, 3, 0, 0x21]) + x.to_bytes(2, "little")
        frame += bytes([2, 0, 0x21]) + remaining.to_bytes(2, "little")
        (root / "reports").write_text(f"zcl 25 768 {frame.hex()}\n")

    async def read(controller):
        return (await controller.ReadAttribute(node, [(endpoint, coordinate)]))[endpoint][color][coordinate]

    physical(10000, 50)
    async with asyncio.timeout(4):
        while any([await read(c) != 10000 for c in controllers]):
            await asyncio.sleep(.025)
    # Start after the preceding coordinate's reporting slot has elapsed.
    await asyncio.sleep(1.05)
    try:
        for index, controller in enumerate(controllers):
            sub = await controller.ReadAttribute(node, [(endpoint, coordinate)], reportInterval=(0, 2))
            sub.SetAttributeUpdateCallback(lambda path, tx, i=index:
                loop.call_soon_threadsafe(records[i].append, (time.monotonic(), tx.GetAttribute(path))))
            subscriptions.append(sub)
        for x, remaining in [(11000, 49), (12000, 48), (13000, 47), (14000, 46)]:
            physical(x, remaining)
            async with asyncio.timeout(2):
                while await read(controllers[0]) != x:
                    await asyncio.sleep(.01)
            await asyncio.sleep(.1)
        # Reads saw every update, but no burst of coordinate notifications.
        for seen in records:
            distinct = [value for _, value in seen if isinstance(value, int) and value != 10000]
            assert len(distinct) <= 1, seen
        physical(15000, 0)
        async with asyncio.timeout(3):
            while any(not any(value == 15000 for _, value in seen) for seen in records):
                await asyncio.sleep(.025)
        print(f"PASS {phase} colour readiness: immediate reads, coalesced bursts and final transition notification on both fabrics", flush=True)
    finally:
        for subscription in subscriptions:
            subscription.Shutdown()
