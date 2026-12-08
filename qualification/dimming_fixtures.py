"""Qualify one interviewed dimmable light from independent Matter controllers."""

import asyncio
import json

EP = 20


def lighting_evidence():
    rows=[]
    for cluster,attr,ty,value,size in [(6,0,0x10,1,1),(6,0x4000,0x10,1,1),
            (6,0x4001,0x21,0,2),(6,0x4002,0x21,0,2),(6,0x4003,0x30,255,1),(8,0x4000,0x20,255,1)]:
        rows.append(dict(event="attribute",sequence=4,endpoint=1,cluster=cluster,attribute=attr,
                         result="value",data_type=ty,bytes=list(value.to_bytes(size,"little"))))
        if attr>=0x4000 and not (cluster==6 and attr==0x4000):
            rows.append(dict(event="attribute_access",endpoint=1,cluster=cluster,attribute=attr,data_type=ty,access=3))
    rows.extend([dict(event="commands_received",endpoint=1,cluster=3,commands=[0,64]),
                 dict(event="commands_received",endpoint=1,cluster=6,commands=[0,1,2,64,65,66]),
                 dict(event="commands_received",endpoint=1,cluster=8,commands=list(range(8)))])
    return rows


def install(state):
    ieee = f"{0x1122334455660000 + EP:016x}"
    name = "dimmable-light.jsonl"
    rows = [
        dict(event="target", ieee=ieee, short=EP, identity_source="announcement"),
        dict(event="active_endpoints", sequence=1, endpoints=[1]),
        dict(
            event="simple_descriptor",
            sequence=2,
            endpoint=1,
            descriptor=dict(
                profile=260, device=0x101, version=0, servers=[3, 6, 8], clients=[]
            ),
        ),
        dict(event="finished"),
    ]
    rows[-1:-1] = lighting_evidence()
    (state / name).write_text(
        "".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in rows)
    )
    path = state / "bench.json"
    conf = json.loads(path.read_text())
    conf["sources"].append(
        dict(
            ieee=ieee,
            endpoint=1,
            matter_endpoint=EP,
            interview=name,
            kind="dimmable_light",
            identify="light_output",
        )
    )
    ct = 23
    ct_ieee = f"{0x1122334455660000+ct:016x}"
    ct_name = "ct-light.jsonl"
    ct_rows = [
        dict(event="target", ieee=ct_ieee, short=ct, identity_source="announcement"),
        dict(event="active_endpoints", sequence=1, endpoints=[1]),
        dict(
            event="simple_descriptor",
            sequence=2,
            endpoint=1,
            descriptor=dict(
                profile=260,
                device=0x10C,
                version=0,
                servers=[3, 6, 8, 0x300],
                clients=[],
            ),
        ),
    ]
    for attr, type_id, val in [
        (0x400A, 0x19, 16),
        (0x400B, 0x21, 153),
        (0x400C, 0x21, 500),
        (0x400D, 0x21, 153),
        (0x4010, 0x21, 0xFFFF),
    ]:
        ct_rows.append(
            dict(
                event="attribute",
                sequence=3,
                endpoint=1,
                cluster=0x300,
                attribute=attr,
                result="value",
                data_type=type_id,
                bytes=list(val.to_bytes(2, "little")),
            )
        )
    ct_rows.extend(lighting_evidence())
    ct_rows.append(dict(event="finished"))
    (state / ct_name).write_text(
        "".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in ct_rows)
    )
    conf["sources"].append(
        dict(
            ieee=ct_ieee,
            endpoint=1,
            matter_endpoint=ct,
            interview=ct_name,
            kind={"color_temperature_light": {"min_mireds": 153, "max_mireds": 500}},
            identify="light_output",
        )
    )
    path.write_text(json.dumps(conf))


async def verify(controllers, node, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import Status

    cluster = C.LevelControl
    level = cluster.Attributes.CurrentLevel
    switch = C.OnOff.Attributes.OnOff
    a, b = controllers
    ledger_start = len((root / "unicast.jsonl").read_text().splitlines())

    async def read(ctrl, cls, attr):
        r = await ctrl.ReadAttribute(node, [(EP, attr)])
        return r[EP][cls][attr]

    async def both(cls, attr, want):
        async with asyncio.timeout(3):
            while True:
                actual = [await read(ctrl, cls, attr) for ctrl in controllers]
                if all(v == want for v in actual):
                    return
                await asyncio.sleep(0.04)

    for ctrl in controllers:
        desc = await read(ctrl, C.Descriptor, C.Descriptor.Attributes.DeviceTypeList)
        assert desc[0].deviceType == 0x101, desc
        assert set(
            await read(ctrl, cluster, cluster.Attributes.AcceptedCommandList)
        ) == set(range(8))
        assert await read(ctrl, cluster, cluster.Attributes.FeatureMap) == 3

    sub = await b.ReadAttribute(node, [(EP, level)], reportInterval=(0, 2))
    events = asyncio.Queue()
    loop = asyncio.get_running_loop()

    def observe(path, transaction):
        loop.call_soon_threadsafe(events.put_nowait, transaction.GetAttribute(path))

    sub.SetAttributeUpdateCallback(observe)
    try:
        await a.SendCommand(
            node,
            EP,
            cluster.Commands.MoveToLevelWithOnOff(
                level=96, transitionTime=0, optionsMask=0, optionsOverride=0
            ),
        )
        await both(cluster, level, 96)
        await both(C.OnOff, switch, True)
        async with asyncio.timeout(4):
            while await events.get() != 96:
                pass

        await b.SendCommand(
            node,
            EP,
            cluster.Commands.Step(
                stepMode=0,
                stepSize=12,
                transitionTime=0,
                optionsMask=0,
                optionsOverride=0,
            ),
        )
        await both(cluster, level, 108)
        await a.SendCommand(
            node, EP, cluster.Commands.Stop(optionsMask=0, optionsOverride=0)
        )
        await both(cluster, level, 108)

        # The command returns while this fade is still in progress. The fixture sends no report.
        # Both fabrics must see the final level after the bridge reads it from the lamp.
        await a.SendCommand(
            node,
            EP,
            cluster.Commands.MoveToLevel(
                level=148, transitionTime=8, optionsMask=0, optionsOverride=0
            ),
        )
        await both(cluster, level, 148)

        await a.SendCommand(
            node,
            EP,
            cluster.Commands.Move(
                moveMode=0, rate=200, optionsMask=0, optionsOverride=0
            ),
        )
        await both(cluster, level, 254)
        await b.SendCommand(
            node,
            EP,
            cluster.Commands.StepWithOnOff(
                stepMode=1,
                stepSize=10,
                transitionTime=0,
                optionsMask=0,
                optionsOverride=0,
            ),
        )
        await both(cluster, level, 244)
        await a.SendCommand(
            node,
            EP,
            cluster.Commands.MoveWithOnOff(
                moveMode=1, rate=200, optionsMask=0, optionsOverride=0
            ),
        )
        await both(cluster, level, 1)
        await b.SendCommand(
            node, EP, cluster.Commands.StopWithOnOff(optionsMask=0, optionsOverride=0)
        )
        await both(cluster, level, 1)

        for value in (84, NullValue):
            status = await b.WriteAttribute(
                node, [(EP, cluster.Attributes.OnLevel(value))]
            )
            assert status[0].Status == Status.Success, status
            await both(cluster, cluster.Attributes.OnLevel, value)
        for value in (1, 0):
            status = await a.WriteAttribute(
                node, [(EP, cluster.Attributes.Options(value))]
            )
            assert status[0].Status == Status.Success, status
            await both(cluster, cluster.Attributes.Options, value)

        # One report contains two attributes. Other sources must never overwrite this light.
        for short, body in [
            (EP, "18030a0000204d0100211700"),
            (EP + 100, "18040a00002042"),
        ]:
            (root / "reports").write_text(f"zcl {short} 8 {body}\n")
            await asyncio.sleep(0.08)
        await both(cluster, level, 77)
        # Remaining time is sampled on the sending lamp in tenths of a second.
        for ctrl in controllers:
            remaining = await read(ctrl, cluster, cluster.Attributes.RemainingTime)
            assert 0 < remaining <= 23, remaining
        (root / "reports").write_text(f"zcl {EP} 8 18120a010021ffff\n")
        await asyncio.sleep(0.22)
        await both(cluster, cluster.Attributes.RemainingTime, 65535)
        (root / "reports").write_text(f"zcl {EP} 8 18100a000020ff\n")
        await both(cluster, level, NullValue)
        (root / "reports").write_text(f"zcl {EP} 8 18110a00002060\n")
        await both(cluster, level, 96)
    finally:
        sub.Shutdown()
    # Read response traffic is separate; each named mutation above was sent exactly once.
    frames = [json.loads(s) for s in (root / "unicast.jsonl").read_text().splitlines()][
        ledger_start:
    ]

    def mutations(rows):
        result = []
        for frame in rows:
            zcl = bytes.fromhex(frame["zcl"])
            kind = zcl[0] & 3
            if kind == 0 and zcl[2] == 0:  # only a foundation Read Attributes
                continue
            operation = zcl[2] if kind == 1 else ("foundation", zcl[2:].hex())
            result.append((frame["short"], frame["endpoint"], frame["cluster"], operation))
        return result

    expected = [(EP,1,8,cmd) for cmd in (4,2,3,0,1,6,5,7)]
    expected.extend((EP,1,8,("foundation",payload)) for payload in (
        "0211002054","02110020ff","020f001801","020f001800",
    ))
    assert mutations(frames) == expected, mutations(frames)
    from chip.interaction_model import InteractionModelError

    async def answered(cmd):
        # A controller's command is answered once the radio has sent it: a later
        # refusal or lost reply is not reported to it, and the state shown stays
        # what the device reads back.
        await a.SendCommand(node, EP, cmd, interactionTimeoutMs=15000)

    # Start ON: an unchanged matching read is insufficient evidence that ON was accepted.
    await b.SendCommand(node, EP, C.OnOff.Commands.On())
    await both(C.OnOff, switch, True)
    start = len((root / "unicast.jsonl").read_text().splitlines())
    (root / "reports").write_text(f"refuse {EP} 6 1\n")
    await answered(C.OnOff.Commands.On())
    await both(C.OnOff, switch, True)
    # Establish a different baseline in both clusters, then lose the ACK after the peer acted.
    await b.SendCommand(node, EP, C.OnOff.Commands.Off())
    await both(C.OnOff, switch, False)
    (root / "reports").write_text(f"drop_reply {EP} 8 4\n")
    await answered(
        cluster.Commands.MoveToLevelWithOnOff(
            level=173, transitionTime=0, optionsMask=0, optionsOverride=0
        )
    )
    # The bridge gives up on the lost reply at the command's 8 s deadline and then
    # reads the device back; wait for that read before checking the state.
    def level_read_back():
        frames = [
            bytes.fromhex(f["zcl"])
            for f in map(json.loads, (root / "unicast.jsonl").read_text().splitlines()[start:])
            if f["short"] == EP and f["cluster"] == 8
        ]
        sent = next(i for i, z in enumerate(frames) if z[0] & 3 == 1 and z[2] == 4)
        return any(z[0] & 3 == 0 and z[2] == 0 for z in frames[sent + 1 :])

    async with asyncio.timeout(12):
        while not level_read_back():
            await asyncio.sleep(0.1)
    await both(cluster, level, 173)
    await both(C.OnOff, switch, True)
    traffic = [
        json.loads(row)
        for row in (root / "unicast.jsonl").read_text().splitlines()[start:]
    ]
    assert mutations(traffic) == [
        (EP, 1, 6, 1),
        (EP, 1, 6, 0),
        (EP, 1, 8, 4),
    ], mutations(traffic)
    lost_at = next(
        i
        for i, f in enumerate(traffic)
        if bytes.fromhex(f["zcl"])[0] & 3 == 1 and f["cluster"] == 8
    )
    recovered = {
        (f["short"], f["endpoint"], f["cluster"])
        for f in traffic[lost_at + 1 :]
        if bytes.fromhex(f["zcl"])[0] & 3 == 0
        and bytes.fromhex(f["zcl"])[2:] == bytes([0, 0, 0])
    }
    assert {(EP, 1, 6), (EP, 1, 8)} <= recovered, recovered
    print(
        "PASS rejected On while already On and applied level command with lost reply are answered on send, both fabrics recover level 173 and On from readback, exactly one physical send",
        flush=True,
    )
    await color(controllers, node, root)
    print(
        "PASS dimmable light on two fabrics: descriptor, eight distinct invocations each sent once, level and on/off readback, step/stop, nullable OnLevel and Options writes, subscription and source isolation",
        flush=True,
    )


async def color(controllers, node, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import Status

    cl = C.ColorControl
    ep = 23

    async def assert_both(attr, expected):
        async with asyncio.timeout(4):
            while True:
                readings = [
                    (await ctrl.ReadAttribute(node, [(ep, attr)]))[ep][cl][attr]
                    for ctrl in controllers
                ]
                if all(v == expected for v in readings):
                    return
                await asyncio.sleep(0.07)

    await assert_both(cl.Attributes.FeatureMap, 16)
    await assert_both(cl.Attributes.ColorTempPhysicalMinMireds, 153)
    await assert_both(cl.Attributes.ColorTempPhysicalMaxMireds, 500)
    await assert_both(cl.Attributes.ColorMode, 2)
    command = cl.Commands
    a, b = controllers
    await a.SendCommand(
        node,
        ep,
        command.MoveToColorTemperature(
            colorTemperatureMireds=330,
            transitionTime=0,
            optionsMask=0,
            optionsOverride=0,
        ),
    )
    await assert_both(cl.Attributes.ColorTemperatureMireds, 330)
    await b.SendCommand(
        node,
        ep,
        command.StepColorTemperature(
            stepMode=3,
            stepSize=50,
            transitionTime=0,
            colorTemperatureMinimumMireds=0,
            colorTemperatureMaximumMireds=0,
            optionsMask=0,
            optionsOverride=0,
        ),
    )
    await assert_both(cl.Attributes.ColorTemperatureMireds, 280)
    await a.SendCommand(
        node, ep, command.StopMoveStep(optionsMask=0, optionsOverride=0)
    )
    await a.SendCommand(
        node,
        ep,
        command.MoveColorTemperature(
            moveMode=1,
            rate=200,
            colorTemperatureMinimumMireds=0,
            colorTemperatureMaximumMireds=340,
            optionsMask=0,
            optionsOverride=0,
        ),
    )
    await assert_both(cl.Attributes.ColorTemperatureMireds, 340)
    await b.SendCommand(
        node,
        ep,
        command.MoveToColorTemperature(
            colorTemperatureMireds=40,
            transitionTime=2,
            optionsMask=0,
            optionsOverride=0,
        ),
    )
    await assert_both(cl.Attributes.ColorTemperatureMireds, 153)
    for val in (1, 0):
        result = await a.WriteAttribute(node, [(ep, cl.Attributes.Options(val))])
        assert result[0].Status == Status.Success, result
        await assert_both(cl.Attributes.Options, val)
    for val in (300, NullValue):
        result = await b.WriteAttribute(
            node, [(ep, cl.Attributes.StartUpColorTemperatureMireds(val))]
        )
        assert result[0].Status == Status.Success, result
        await assert_both(cl.Attributes.StartUpColorTemperatureMireds, val)
    from chip.interaction_model import InteractionModelError

    # Answered on send: a negative Zigbee acknowledgment is not reported to the
    # controller, and the refused temperature is never shown as state.
    (root / "reports").write_text(f"refuse {ep} 768 10\n")
    for mireds in (333, 153):
        # Commands to one device run in turn: the second is sent only after the
        # refused one has finished with the device.
        await b.SendCommand(
            node,
            ep,
            command.MoveToColorTemperature(
                colorTemperatureMireds=mireds,
                transitionTime=0,
                optionsMask=0,
                optionsOverride=0,
            ),
        )
    await assert_both(cl.Attributes.ColorTemperatureMireds, 153)
    from chip.clusters.Attribute import ValueDecodeFailure

    (root / "reports").write_text(f"zcl {ep} 768 18100a070021ffff\n")
    async with asyncio.timeout(2):
        while True:
            readings = [
                (
                    await c.ReadAttribute(
                        node, [(ep, cl.Attributes.ColorTemperatureMireds)]
                    )
                )[ep][cl][cl.Attributes.ColorTemperatureMireds]
                for c in controllers
            ]
            if all(isinstance(v, ValueDecodeFailure) for v in readings):
                break
            await asyncio.sleep(0.05)
    (root / "reports").write_text(f"zcl {ep} 768 18110a0700211901\n")
    await assert_both(cl.Attributes.ColorTemperatureMireds, 281)
    print(
        "PASS CT-only light on both fabrics: capabilities, physical mired limits, movement, step, stop, startup setting and null",
        flush=True,
    )
