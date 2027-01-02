"""Exercise Identify through Matter and trace each physical command on the serial peer."""
import asyncio
import json


async def verify(controllers, node, root, ep=20):
    from chip.clusters import Objects as C
    from chip.interaction_model import Status, InteractionModelError

    cluster = C.Identify
    time_attr = cluster.Attributes.IdentifyTime
    for controller in controllers:
        attrs = await controller.ReadAttribute(node, [(ep, C.Descriptor.Attributes.ServerList),
                                                      (ep, cluster.Attributes.IdentifyType)])
        assert cluster.id in attrs[ep][C.Descriptor][C.Descriptor.Attributes.ServerList]
        assert attrs[ep][cluster][cluster.Attributes.IdentifyType] == 1

    async def expect(seconds):
        for controller in controllers:
            async with asyncio.timeout(3):
                while True:
                    r = await controller.ReadAttribute(node, [(ep, time_attr)])
                    if r[ep][cluster][time_attr] == seconds:
                        break
                    await asyncio.sleep(.05)

    sub = await controllers[1].ReadAttribute(node, [(ep, time_attr)], reportInterval=(0, 1))
    queue = asyncio.Queue()
    loop = asyncio.get_running_loop()
    sub.SetAttributeUpdateCallback(lambda path, tx: loop.call_soon_threadsafe(queue.put_nowait, tx.GetAttribute(path)))
    try:
        await controllers[0].SendCommand(node, ep, cluster.Commands.Identify(identifyTime=3))
        await expect(3)
        # The countdown is not reported, only its start and end (App 1.2.5.1).
        async with asyncio.timeout(3):
            while await queue.get() != 3:
                pass
        response = await controllers[1].WriteAttribute(node, [(ep, time_attr(0))])
        assert all(item.Status == Status.Success for item in response)
        await expect(0)
    finally:
        sub.Shutdown()

    # A ZCL failure is visible to the initiating fabric, even if the endpoint is reachable.
    (root / "reports").write_text(f"refuse {ep} 3 0\n")
    try:
        await controllers[0].SendCommand(node, ep, cluster.Commands.Identify(identifyTime=19))
    except InteractionModelError as error:
        assert error.status == Status.Failure
    else:
        raise AssertionError("Matter reported success for a rejected Identify")
    await expect(0)
    # A trigger effect has its own command and must not start an IdentifyTime
    # countdown or schedule a later host-owned light mutation.
    for effect in (0,1,2,11,254,255):
        await controllers[effect % 2].SendCommand(node, ep,
            cluster.Commands.TriggerEffect(effectIdentifier=effect,effectVariant=0))
        await expect(0)
    frames = [json.loads(line) for line in (root / "unicast.jsonl").read_text().splitlines()]
    effects = [zcl[3:] for f in frames if f["short"]==ep and f["cluster"]==3
               and (zcl:=bytes.fromhex(f["zcl"]))[0]&3==1 and zcl[2]==0x40]
    assert effects[-6:] == [bytes([effect,0]) for effect in (0,1,2,11,254,255)]
    times = [int.from_bytes(zcl[3:], "little") for f in frames if f["short"]==ep and f["cluster"]==3
             and (zcl:=bytes.fromhex(f["zcl"]))[0]&3==1 and zcl[2]==0]
    assert times[-3:] == [3, 0, 19], times[-5:]
    print("PASS Identify invoke, remote readback, countdown subscription and IdentifyTime write from second fabric",flush=True)
