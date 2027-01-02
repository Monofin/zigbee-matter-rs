"""Read and rename a bridged endpoint through two independent Matter fabrics."""
async def verify(controllers, node, phase):
    import asyncio
    from chip.clusters import Objects as C
    from chip.interaction_model import Status

    cluster = C.BridgedDeviceBasicInformation
    label = cluster.Attributes.NodeLabel
    identity = cluster.Attributes.UniqueID
    async def read(ctrl, ep, attribute):
        result = await ctrl.ReadAttribute(node, [(ep, attribute)])
        return result[ep][cluster][attribute]

    original_id = await read(controllers[0], 2, identity)
    expected = "Bench temperature" if phase == "commission" else "Workshop °C"
    for ctrl in controllers:
        assert await read(ctrl, 2, label) == expected
        assert (got := await read(ctrl, 520, label)) == "Bench movement", got
    subscription = await controllers[1].ReadAttribute(node, [(2, label)], reportInterval=(0, 2))
    received = asyncio.Queue()
    loop = asyncio.get_running_loop()
    def changed(path, transaction):
        loop.call_soon_threadsafe(received.put_nowait, transaction.GetAttribute(path))
    subscription.SetAttributeUpdateCallback(changed)
    try:
        # Matter character-string length is a byte limit, also for a multibyte name.
        for text in ("", "é" * 16, "Workshop °C"):
            result = await controllers[0].WriteAttribute(node, [(2, label(text))])
            assert result[0].Status == Status.Success, result
            async with asyncio.timeout(8):
                while await received.get() != text:
                    pass
            assert await read(controllers[1], 2, label) == text
            assert await read(controllers[1], 2, identity) == original_id
        result = await controllers[0].WriteAttribute(node, [(2, label("é" * 17))])
        assert result[0].Status in (Status.ConstraintError, Status.InvalidDataType), result
        assert await read(controllers[1], 2, label) == "Workshop °C"
    finally:
        subscription.Shutdown()
    print(f"PASS {phase} endpoint names: cross-fabric reads, subscriptions, UTF-8 bounds, stable identity and explicit empty names", flush=True)
