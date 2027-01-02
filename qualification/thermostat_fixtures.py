"""A standard heat-only thermostat, with independent physical setpoint and bounds."""
import asyncio
import json

EP = 62
DEFAULTS = {0:(0x29,2150),3:(0x29,500),4:(0x29,3000),0x12:(0x29,2000),
            0x15:(0x29,700),0x16:(0x29,2800),0x1b:(0x30,2),0x1c:(0x30,0)}

def install(state):
    path=state/"bench.json"
    config=json.loads(path.read_text())
    ieee=f"{0x1122334455660000+EP:016x}"
    records=[dict(event="target",ieee=ieee,short=EP,identity_source="announcement"),
        dict(event="active_endpoints",sequence=1,endpoints=[1]),
        dict(event="simple_descriptor",sequence=2,endpoint=1,descriptor=dict(profile=0x104,
            device=0x301,version=0,servers=[0,3,0x201],clients=[]))]
    for attr,(ty,value) in DEFAULTS.items():
        records.append(dict(event="attribute",sequence=3,endpoint=1,cluster=0x201,attribute=attr,
            result="value",data_type=ty,bytes=list(value.to_bytes(2 if ty==0x29 else 1,"little",signed=ty==0x29))))
    records.append(dict(event="finished"))
    name="thermostat.jsonl"
    (state/name).write_text("".join(json.dumps(dict(unix_ms=0,**r))+"\n" for r in records))
    config["sources"].append(dict(ieee=ieee,endpoint=1,matter_endpoint=EP,kind={"heat_thermostat":dict(minimum=500,maximum=3000)},interview=name,identify="visible_indicator"))
    path.write_text(json.dumps(config))

def radio_value(attr):
    ty,value=DEFAULTS[attr]
    return ty,value.to_bytes(2 if ty==0x29 else 1,"little",signed=ty==0x29)

def read_value(peers,key):
    attr=key[3]
    value=peers.values.get(key,radio_value(attr))
    race=peers.directory/"thermostat-knob.json"
    if attr==0x1c and race.exists():
        # A knob/schedule change after the setpoint read but before mutation.
        new=json.loads(race.read_text())
        race.unlink()
        peers.values[key[:3]+(0x12,)]=(0x29,new.to_bytes(2,"little",signed=True))
    return value

def raise_lower(peers,short,ep,body):
    assert len(body)==2 and body[0] in (0,2)
    def get(attr):return int.from_bytes(peers.attribute(short,ep,0x201,attr)[1],"little",signed=True)
    target=max(get(0x15),min(get(0x16),get(0x12)+int.from_bytes(body[1:],"little",signed=True)*10))
    peers.values[short,ep,0x201,0x12]=(0x29,target.to_bytes(2,"little",signed=True))

async def verify(controllers,node,root,phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import Status,InteractionModelError
    th=C.Thermostat; a=th.Attributes
    async def read(ctrl):
        return (await ctrl.ReadAttribute(node,[(EP,th)]))[EP][th]
    async def wait(attr,value):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while (await read(ctrl))[attr]!=value:
                    await asyncio.sleep(.05)
    def report(attr,value):
        ty,_=DEFAULTS[attr]
        body=bytes.fromhex("18110a")+attr.to_bytes(2,"little")+bytes([ty])+value.to_bytes(2 if ty==0x29 else 1,"little",signed=ty==0x29)
        (root/"reports").write_text(f"zcl {EP} 513 {body.hex()}\n")
    # Renew the observations after the preceding suite's intentional expiry tests.
    for attr,(_,value) in DEFAULTS.items():
        if attr in (0,0x12,0x15,0x16,0x1c):
            if phase=="restore" and attr==0x12:value=700
            report(attr,value)
            await asyncio.sleep(.05)
    for ctrl in controllers:
        data=await read(ctrl)
        assert data[a.FeatureMap]==1
        assert int(data[a.ControlSequenceOfOperation])==2
        assert data[a.AcceptedCommandList]==[0]
        assert data[a.LocalTemperature]==2150
        assert data[a.AbsMinHeatSetpointLimit]==500 and data[a.AbsMaxHeatSetpointLimit]==3000
    def mutations():
        return sum(r["short"]==EP and r["cluster"]==513 and (bytes.fromhex(r["zcl"])[0]&3==1 or bytes.fromhex(r["zcl"])[2]==2)
            for r in (json.loads(l) for l in (root/"unicast.jsonl").read_text().splitlines()))
    async def settled(before):
        # The node answers a write when it takes it. The device has it once it
        # was sent and the mode, the last attribute of the read-back, read.
        async with asyncio.timeout(5):
            while True:
                rows=[r["zcl"] for r in map(json.loads,(root/"unicast.jsonl").read_text().splitlines()) if (r["short"],r["cluster"])==(EP,513)]
                if mutations()>before and rows[-1].endswith("1b001c00"):return
                await asyncio.sleep(.05)
    for attr,value in [(a.SystemMode,4),(a.OccupiedHeatingSetpoint,2200),(a.SystemMode,0)]:
        before=mutations()
        result=await controllers[0].WriteAttribute(node,[(EP,attr(value))])
        assert result[0].Status==Status.Success,result
        await settled(before)
        await wait(attr,value)
        assert mutations()==before+1
    for mode,amount,expected in [(0,1,2210),(2,127,2800),(0,-128,1520),(0,-128,700)]:
        before=mutations()
        await controllers[1].SendCommand(node,EP,th.Commands.SetpointRaiseLower(mode=mode,amount=amount))
        await wait(a.OccupiedHeatingSetpoint,expected)
        assert mutations()==before+1
    before=mutations()
    await controllers[0].WriteAttribute(node,[(EP,a.OccupiedHeatingSetpoint(2000))])
    await settled(before)
    (root/"thermostat-knob.json").write_text("2200")
    before=mutations()
    await controllers[1].SendCommand(node,EP,th.Commands.SetpointRaiseLower(mode=0,amount=1))
    await wait(a.OccupiedHeatingSetpoint,2210)
    assert mutations()==before+1
    # Restore the final setpoint used by the restart assertions.
    before=mutations()
    await controllers[0].WriteAttribute(node,[(EP,a.OccupiedHeatingSetpoint(700))])
    await settled(before)
    before=mutations()
    for attr,value in [(a.SystemMode,3),(a.OccupiedHeatingSetpoint,2900)]:
        result=await controllers[0].WriteAttribute(node,[(EP,attr(value))])
        assert result[0].Status==Status.ConstraintError,result
    # Matter requires capability declarations to ignore writes successfully.
    result=await controllers[0].WriteAttribute(node,[(EP,a.ControlSequenceOfOperation(4))])
    assert result[0].Status==Status.Success,result
    for controller in controllers:
        data=(await controller.ReadAttribute(node,[(EP,a.ControlSequenceOfOperation)]))[EP][th]
        assert int(data[a.ControlSequenceOfOperation])==2
    try:
        await controllers[1].SendCommand(node,EP,th.Commands.SetpointRaiseLower(mode=1,amount=1))
        raise AssertionError("Cooling command accepted without COOL")
    except InteractionModelError as e:
        assert e.status==Status.InvalidCommand,e
    assert mutations()==before
    report(0,-32768)
    await wait(a.LocalTemperature,NullValue)
    report(0,2150)
    await wait(a.LocalTemperature,2150)
    print("PASS heating-only thermostat on two fabrics: confirmed mode/setpoint, native relative command survives interleaved knob change, one send, cooling rejection, explicit unknown and recovery",flush=True)
