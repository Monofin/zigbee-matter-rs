"""A synthetic physical lamp owns its timers and global scene across host restart."""
import math
import time


def state(peers, short, ep):
    lamps = getattr(peers, "lighting", None)
    if lamps is None:
        peers.lighting = lamps = {}
    return lamps.setdefault((short, ep), dict(last=time.monotonic(), active=False, effect=None, scene=None))


def get(peers, short, ep, attr, default):
    value = peers.values.get((short, ep, 6, attr))
    return int.from_bytes(value[1], "little") if value else default


def put(peers, short, ep, attr, value):
    ty, size = (0x21, 2) if attr in (0x4001, 0x4002) else ((0x30, 1) if attr == 0x4003 else (0x10, 1))
    peers.values[short, ep, 6, attr] = ty, value.to_bytes(size, "little")


def advance(peers, short, ep):
    clock = state(peers, short, ep)
    now = time.monotonic()
    if clock["effect"] is not None and now >= clock["effect"]:
        put(peers, short, ep, 0, 0)
        clock["effect"] = None
    ticks = int((now-clock["last"])*10)
    if ticks <= 0:
        return
    clock["last"] += ticks/10
    if not clock["active"]:
        return
    on_time = get(peers, short, ep, 0x4001, 0)
    wait = get(peers, short, ep, 0x4002, 0)
    if on_time == 65535 or wait == 65535:
        return
    if get(peers, short, ep, 0, 1):
        consumed = min(on_time, ticks)
        on_time -= consumed
        ticks -= consumed
        put(peers, short, ep, 0x4001, on_time)
        if on_time == 0:
            put(peers, short, ep, 0, 0)
    if not get(peers, short, ep, 0, 1):
        wait = max(0, wait-ticks)
        put(peers, short, ep, 0x4002, wait)
    clock["active"] = bool(on_time or wait)


def attribute(peers, short, ep, attr):
    advance(peers, short, ep)
    default = 1 if attr in (0, 0x4000) else (255 if attr == 0x4003 else 0)
    value = get(peers, short, ep, attr, default)
    ty, size = (0x21, 2) if attr in (0x4001, 0x4002) else ((0x30, 1) if attr == 0x4003 else (0x10, 1))
    return ty, value.to_bytes(size, "little")


def command(peers, short, ep, cmd, body):
    advance(peers, short, ep)
    clock = state(peers, short, ep)
    on = get(peers, short, ep, 0, 1)
    if cmd in (0, 1, 2):
        desired = cmd if cmd < 2 else 1-on
        put(peers, short, ep, 0, desired)
        if desired:
            put(peers, short, ep, 0x4000, 1)
            if get(peers, short, ep, 0x4001, 0) == 0:
                put(peers, short, ep, 0x4002, 0)
        else:
            put(peers, short, ep, 0x4001, 0)
    elif cmd == 0x40:
        if get(peers, short, ep, 0x4000, 1):
            clock["scene"] = {key: val for key, val in peers.values.items()
                              if key[:2] == (short, ep) and key[2:] in ((6, 0), (8, 0), (0x300, 7))}
            put(peers, short, ep, 0x4000, 0)
        delay = {(0, 0): .8, (0, 1): 0, (0, 2): 12.8, (1, 0): 1.5}[tuple(body)]
        clock["effect"] = time.monotonic()+delay
        advance(peers, short, ep)
    elif cmd == 0x41:
        if not get(peers, short, ep, 0x4000, 1):
            peers.values.update(clock["scene"] or {})
            put(peers, short, ep, 0, 1)
            put(peers, short, ep, 0x4000, 1)
            if get(peers, short, ep, 0x4001, 0) == 0:
                put(peers, short, ep, 0x4002, 0)
    elif cmd == 0x42:
        control, on_time, wait = body[0], int.from_bytes(body[1:3], "little"), int.from_bytes(body[3:5], "little")
        if control & 1 and not on:
            return
        if not on and get(peers, short, ep, 0x4002, 0) > 0:
            put(peers, short, ep, 0x4002, min(get(peers, short, ep, 0x4002, 0), wait))
        else:
            put(peers, short, ep, 0x4001, max(get(peers, short, ep, 0x4001, 0), on_time))
            put(peers, short, ep, 0x4002, wait)
            put(peers, short, ep, 0, 1)
        clock["active"] = True
        clock["last"] = time.monotonic()
    else:
        raise ValueError(f"unexpected lighting command {cmd:#x}")

async def verify(controllers,node,phase,root):
    import asyncio
    import json
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import InteractionModelError, Status
    power, level = C.OnOff, C.LevelControl
    ep=20
    a,b=controllers
    async def read(ctrl,cluster,attr):
        result=await ctrl.ReadAttribute(node,[(ep,attr)])
        return result[ep][cluster][attr]
    async def both(cluster,attr,want):
        async with asyncio.timeout(5):
            while True:
                actual=[await read(ctrl,cluster,attr) for ctrl in controllers]
                if all(value==want for value in actual):return
                await asyncio.sleep(.025)
    async def write(ctrl,cluster,attr,value):
        result=await ctrl.WriteAttribute(node,[(ep,attr(value))])
        assert all(row.Status==Status.Success for row in result),result
        await both(cluster,attr,value)

    for ctrl in controllers:
        assert await read(ctrl,power,power.Attributes.FeatureMap)==1
        assert set(await read(ctrl,power,power.Attributes.AcceptedCommandList))=={0,1,2,0x40,0x41,0x42}
        assert {0,0x4000,0x4001,0x4002,0x4003}.issubset(set(await read(ctrl,power,power.Attributes.AttributeList)))
        assert 0x4000 in await read(ctrl,level,level.Attributes.AttributeList)
    if phase=="restore":
        await both(power,power.Attributes.StartUpOnOff,2)
        await both(level,level.Attributes.StartUpCurrentLevel,77)
    for ctrl in controllers:
        for value in (0,1,2,NullValue):
            await write(ctrl,power,power.Attributes.StartUpOnOff,value)
        for value in (0,99,NullValue):
            await write(ctrl,level,level.Attributes.StartUpCurrentLevel,value)
    # Refusing a fresh configuration read must not return an old confirmed value.
    from chip.clusters.Attribute import ValueDecodeFailure
    missing=root/"refuse-read"
    missing.write_text("20 6 16387")
    try:
        result=await read(a,power,power.Attributes.StartUpOnOff)
        assert isinstance(result,ValueDecodeFailure),result
        assert not missing.exists(),"physical startup read was not attempted"
    finally:
        missing.unlink(missing_ok=True)
    await both(power,power.Attributes.StartUpOnOff,NullValue)
    # Separate reads can straddle completion. Exercise the identical race for
    # level and colour temperature, and require both fabrics to see the target.
    async def terminal_readback(endpoint,cluster,command,current,remaining,start,target):
        await a.SendCommand(node,endpoint,command(start,0,1,1))
        finish=root/"finish-between-reads"
        finish.write_text(f"{endpoint} {cluster.id}")
        try:
            await a.SendCommand(node,endpoint,command(target,50,1,1))
            assert not finish.exists(),"fade race seam was not exercised"
            async with asyncio.timeout(5):
                while True:
                    values=[(await ctrl.ReadAttribute(node,[(endpoint,current),(endpoint,remaining)]))[endpoint][cluster]
                            for ctrl in controllers]
                    if all(row[current]==target and row[remaining]==0 for row in values):break
                    await asyncio.sleep(.025)
        finally:
            finish.unlink(missing_ok=True)
    await terminal_readback(20,level,level.Commands.MoveToLevelWithOnOff,
                            level.Attributes.CurrentLevel,level.Attributes.RemainingTime,30,170)
    color=C.ColorControl
    await terminal_readback(23,color,color.Commands.MoveToColorTemperature,
                            color.Attributes.ColorTemperatureMireds,color.Attributes.RemainingTime,200,300)
    # Both standard option bits are passed to the physical level server.
    await write(a,level,level.Attributes.Options,3)
    await write(a,level,level.Attributes.Options,0)
    await a.SendCommand(node,ep,level.Commands.MoveToLevelWithOnOff(80,0,0,0))
    await both(level,level.Attributes.CurrentLevel,80)
    await a.SendCommand(node,ep,power.Commands.OffWithEffect(0,1))
    await both(power,power.Attributes.OnOff,False)
    await both(power,power.Attributes.GlobalSceneControl,False)
    # Change a level while off: recall must restore the bulb's captured value.
    await b.SendCommand(node,ep,level.Commands.MoveToLevel(53,0,1,1))
    await a.SendCommand(node,ep,power.Commands.OnWithRecallGlobalScene())
    await both(power,power.Attributes.OnOff,True)
    await both(power,power.Attributes.GlobalSceneControl,True)
    await both(level,level.Attributes.CurrentLevel,80)

    await a.SendCommand(node,ep,power.Commands.Off())
    await write(a,power,power.Attributes.OnTime,0)
    await write(a,power,power.Attributes.OffWaitTime,0)
    await b.SendCommand(node,ep,power.Commands.OnWithTimedOff(1,15,10))
    await both(power,power.Attributes.OnOff,False)
    await both(power,power.Attributes.OnTime,0)
    before=len((root/"unicast.jsonl").read_text().splitlines())
    await b.SendCommand(node,ep,power.Commands.OnWithTimedOff(0,15,10))
    await both(power,power.Attributes.OnOff,True)
    timer=await read(a,power,power.Attributes.OnTime)
    assert 0<timer<=15,timer
    await both(power,power.Attributes.OnOff,False)
    await both(power,power.Attributes.OffWaitTime,0)
    sent=[json.loads(line) for line in (root/"unicast.jsonl").read_text().splitlines()[before:]]
    commands=[bytes.fromhex(row["zcl"])[2] for row in sent if row["short"]==ep and row["cluster"]==6 and bytes.fromhex(row["zcl"])[0]&3==1]
    assert commands==[0x42],commands
    # Reserved command duration rejected before radio transmission.
    before=len((root/"unicast.jsonl").read_text().splitlines())
    try:
        await a.SendCommand(node,ep,power.Commands.OnWithTimedOff(0,65535,0))
    except InteractionModelError as error:
        assert error.status==Status.ConstraintError,error
    else:raise AssertionError("reserved timed duration accepted")
    assert len((root/"unicast.jsonl").read_text().splitlines())==before
    await write(a,power,power.Attributes.StartUpOnOff,2)
    await write(a,level,level.Attributes.StartUpCurrentLevel,77)
    # Configuration readback is a receipt, not a new report. A subscription
    # must not recursively refresh itself whenever measurement freshness expires.
    def startup_reads():
        rows=[json.loads(line) for line in (root/"unicast.jsonl").read_text().splitlines()]
        return sum(row["short"]==ep and row["cluster"]==6 and
                   bytes.fromhex(row["zcl"])[2:]==bytes([0,3,64]) for row in rows)
    subscription=await a.ReadAttribute(node,[(ep,power.Attributes.StartUpOnOff)],reportInterval=(0,60))
    try:
        await asyncio.sleep(5)
        settled=startup_reads()
        assert settled>0,"startup read evidence is missing"
        await asyncio.sleep(5)
        assert startup_reads()==settled,"configuration subscription caused periodic physical reads"
    finally:
        subscription.Shutdown()
    print("PASS complete physical Lighting: two-fabric startup settings, global scene, effect, timed-off without host OFF, reserved constraints and persisted restart readback",flush=True)
