"""Membership changes retire every projection before another application report."""
import asyncio
from tuya_fixtures import record

async def verify(controllers,node,root,phase):
    from chip.clusters import Objects as C
    from chip.clusters.Attribute import ValueDecodeFailure
    from chip.clusters.Types import NullValue
    mode = C.ModeSelect
    cover = C.WindowCovering
    basic = C.BridgedDeviceBasicInformation
    def send(short,*records):
        body = bytes([0x19,0x7a,2,0,1])+b"".join(records)
        (root/"reports").write_text(f"zcl {short} 61184 {body.hex()}\n")
    def member(short,status,decision):
        (root/"reports").write_text(f"member {short} {status} {decision}\n")
    async def read(ctrl,ep,cls,attr):
        return (await ctrl.ReadAttribute(node,[(ep,attr)]))[ep][cls][attr]
    async def both(ep,cls,attr,expected):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while True:
                    value = await read(ctrl,ep,cls,attr)
                    if (isinstance(value,ValueDecodeFailure) if expected is ValueDecodeFailure else value == expected):
                        break
                    await asyncio.sleep(.025)
    send(90,record(101,1,1),record(22,2,1000))
    await both(142,mode,mode.Attributes.CurrentMode,1)
    # A denied admission does not erase an existing physical membership.
    member(90,1,2)
    send(90,record(22,2,1100))
    await both(102,C.ElectricalPowerMeasurement,C.ElectricalPowerMeasurement.Attributes.ActivePower,110000)
    await both(142,mode,mode.Attributes.CurrentMode,1)
    member(90,0,3)  # Secured rejoin at exactly the previous short address.
    await both(142,mode,mode.Attributes.CurrentMode,ValueDecodeFailure)
    for ep in (100,101,102,103,120,141,142,143):
        await both(ep,basic,basic.Attributes.Reachable,False)
    # A sibling report restores physical liveness, not the old lock setting.
    send(90,record(22,2,1200))
    await both(142,basic,basic.Attributes.Reachable,True)
    await both(142,mode,mode.Attributes.CurrentMode,ValueDecodeFailure)
    send(90,record(101,1,0))
    await both(142,mode,mode.Attributes.CurrentMode,0)
    send(94,record(3,2,20))
    await both(160,cover,cover.Attributes.OperationalStatus,0)
    member(94,2,3)  # No subsequent application report is needed to clear state.
    # The last position is kept (a cover does not move because it left); motion is not.
    await both(160,cover,cover.Attributes.OperationalStatus,ValueDecodeFailure)
    await both(160,cover,cover.Attributes.CurrentPositionLiftPercent100ths,8000)
    await both(160,basic,basic.Attributes.Reachable,False)
    member(94,0,3)
    send(94,record(2,2,80))
    await both(160,cover,cover.Attributes.TargetPositionLiftPercent100ths,2000)
    await both(160,cover,cover.Attributes.OperationalStatus,ValueDecodeFailure)
    send(94,record(3,2,80))
    await both(160,cover,cover.Attributes.CurrentPositionLiftPercent100ths,2000)
    await both(160,cover,cover.Attributes.OperationalStatus,0)
    print(f"PASS {phase} membership: denied admission preserved, same-address rejoin and quiet leave retire all projections but cover positions, sibling liveness cannot revive settings or cover origin",flush=True)
