"""Reviewed Tuya peers, checked through native Matter controls and subscriptions."""
import asyncio
import json
from protocol_services import interview


def install(state):
    path=state/"bench.json"
    config=json.loads(path.read_text())
    power=dict(minimum=-10000000,maximum=10000000,fixed_max=1000)
    energy=dict(minimum=0,maximum=1000000000000,fixed_max=1000)
    soil=dict(minimum=0,maximum=100,fixed_max=5)
    for short,maker,ports in [
        (90,"_TZE284_lq0ffndf",[(100,"state_left","outlet"),(101,"state_right","outlet"),(102,"power",{"ac_active_power":power}),(103,"energy",{"cumulative_imported_energy":energy})]),
        (91,"_TZE284_oitavov2",[(110,"temperature","temperature"),(111,"soil_moisture",{"soil_moisture":soil})]),
        (92,"_TZE204_qasjif9e",[(112,"presence",{"occupancy":"radar"}),(113,"illuminance","illuminance")]),
        (93,"_TZE200_gbagoilo",[(114,"state","outlet"),(115,"power",{"ac_active_power":power})]),
    ]:
        name=interview(state,short,maker)
        for ep,prop,kind in ports:
            config["sources"].append(dict(ieee=f"{0x1122334455660000+short:016x}",endpoint=1,matter_endpoint=ep,kind=kind,interview=name,tuya=dict(property=prop)))
    path.write_text(json.dumps(config))


def record(dp,kind,value):
    data=bytes([value]) if kind in (1,4) else int(value).to_bytes(4,"big",signed=value<0)
    return bytes([dp,kind])+len(data).to_bytes(2,"big")+data


# Independently specified physical defaults. Read-all includes configuration,
# not just relay state; otherwise startup cannot qualify Mode Select recovery.
MAINS_DATA = {
    90: {1:(1,0), 2:(1,1), 14:(4,2), 16:(1,1), 20:(2,12345),
         21:(2,123), 22:(2,456), 23:(2,2301), 101:(1,0)},
    93: {1:(1,0), 7:(2,60), 14:(4,2), 16:(1,1), 21:(2,123), 22:(2,456), 23:(2,2301)},
    96: {1:(1,1), 7:(2,30), 14:(4,0), 16:(1,0), 21:(2,50), 22:(2,123), 23:(2,2299)},
    # Curtain motors answer the startup read-all with their resting position.
    94: {3:(2,0)},
    95: {3:(2,0)},
}


def accept(peers,short,ep,seq,body,cmd):
    from fixture_radio import incoming
    if cmd==3:
        assert body==b"",body
        assert short in MAINS_DATA, f"unsupported sleepy/sensor read-all: {short}"
        changed = peers.directory / "tuya-query-overrides.json"
        if changed.exists():
            for peer, fields in json.loads(changed.read_text()).items():
                for dp, value in fields.items():
                    peers.values[int(peer), int(dp)] = value
            changed.unlink()
        lost = peers.directory / "tuya-drop-startup-query"
        if lost.exists() and int(lost.read_text()) == short:
            lost.unlink()
            return []
        if (peers.directory/"tuya-drop-all").exists():return []
        values={dp:(kind,peers.values.get((short,dp),default)) for dp,(kind,default) in MAINS_DATA[short].items()}
        with (peers.directory / "tuya-query-responses.jsonl").open("a") as log:
            print(json.dumps(dict(short=short, values=values)), file=log)
        return [incoming(short,ep,0xef00,bytes([0x19,seq,2,0,1])+b"".join(record(dp,kind,value) for dp,(kind,value) in values.items()))]
    assert short in range(90,97) and len(body)>=7,body
    dp,kind=body[2:4]; size=int.from_bytes(body[4:6],"big")
    assert len(body)==6+size and kind in (1,2,4),body
    value=int.from_bytes(body[6:],"big")
    rejected=peers.directory/"tuya-reject"
    if rejected.exists():
        rejected.unlink()
        return [incoming(short,ep,0xef00,bytes([0x18,seq,11,0,1]))]
    peers.values[short,dp]=value
    drop=peers.directory/"tuya-drop"
    if drop.exists():drop.unlink();return []
    if (peers.directory/"tuya-drop-all").exists():return []
    if short in (94,95) and dp==2:
        # The synthetic motor can explicitly finish immediately or report only
        # its target. DP2 is never treated as arrival by the production bridge.
        reported_dp=2 if (peers.directory/"tuya-cover-target-only").exists() else 3
        report=incoming(short,ep,0xef00,bytes([0x19,seq,2])+body[:2]+record(reported_dp,2,value))
        lost_ack=peers.directory/"tuya-cover-drop-ack"
        if lost_ack.exists():
            lost_ack.unlink()
            return [report]
        return [incoming(short,ep,0xef00,bytes([0x18,seq,11,0,0])),report]
    if short in (94,95) and dp in (1,5):
        return [incoming(short,ep,0xef00,bytes([0x18,seq,11,0,0]))]
    return [incoming(short,ep,0xef00,bytes([0x19,seq,2])+body)]



async def verify(controllers,node,root,phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import InteractionModelError
    ledger=root/"unicast.jsonl"
    def writes():
        return [r for r in (json.loads(l) for l in ledger.read_text().splitlines())
                if r["cluster"]==0xef00 and bytes.fromhex(r["zcl"])[2]==0]
    def send(short,*records,command=2):
        zcl=bytes([0x19,0x51,command,0,1])+b"".join(records)
        (root/"reports").write_text(f"zcl {short} 61184 {zcl.hex()}\n")
    async def read(ctrl,ep,cls,attr):
        return (await ctrl.ReadAttribute(node,[(ep,attr)]))[ep][cls][attr]
    async def both(ep,cls,attr,value):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while (await read(ctrl,ep,cls,attr))!=value:await asyncio.sleep(.025)
    # Read state comes only from reports; these are independent properties even
    # when several share one radio endpoint and the same Tuya report.
    send(90,record(1,1,0),record(2,1,1),record(22,2,1234),record(20,2,12345))
    await both(100,C.OnOff,C.OnOff.Attributes.OnOff,False)
    await both(101,C.OnOff,C.OnOff.Attributes.OnOff,True)
    await both(102,C.ElectricalPowerMeasurement,C.ElectricalPowerMeasurement.Attributes.ActivePower,123400)
    for ctrl in controllers:
        energy=await read(ctrl,103,C.ElectricalEnergyMeasurement,C.ElectricalEnergyMeasurement.Attributes.CumulativeEnergyImported)
        assert energy.energy==12345000,energy
    send(91,record(3,2,45),record(5,2,-6),command=5)
    await both(110,C.TemperatureMeasurement,C.TemperatureMeasurement.Attributes.MeasuredValue,-600)
    await both(111,C.SoilMeasurement,C.SoilMeasurement.Attributes.SoilMoistureMeasuredValue,45)
    send(92,record(1,4,1),record(12,2,100))
    await both(112,C.OccupancySensing,C.OccupancySensing.Attributes.Occupancy,1)
    await both(112,C.OccupancySensing,C.OccupancySensing.Attributes.FeatureMap,32)
    await both(113,C.IlluminanceMeasurement,C.IlluminanceMeasurement.Attributes.MeasuredValue,20001)
    send(93,record(1,1,1),record(22,2,-125))
    await both(115,C.ElectricalPowerMeasurement,C.ElectricalPowerMeasurement.Attributes.ActivePower,-12500)
    for ctrl,ep,command,value,dp in [(controllers[0],100,C.OnOff.Commands.On(),True,1),(controllers[1],101,C.OnOff.Commands.Off(),False,2),(controllers[0],114,C.OnOff.Commands.Off(),False,1)]:
        before=len(writes())
        await ctrl.SendCommand(node,ep,command)
        await both(ep,C.OnOff,C.OnOff.Attributes.OnOff,value)
        new=writes()[before:];assert len(new)==1,new
        assert bytes.fromhex(new[0]["zcl"])[5:]==record(dp,1,int(value))
    # Toggle needs a fresh post-request report; an old cache cannot choose its target.
    before=len(writes())
    await controllers[0].SendCommand(node,100,C.OnOff.Commands.Toggle())
    assert len(writes())==before+1
    assert bytes.fromhex(writes()[-1]["zcl"])[5:]==record(1,1,0)
    # A lost write report is recovered by one read-all, never another write.
    (root/"tuya-drop").touch()
    before=len(writes())
    await controllers[1].SendCommand(node,101,C.OnOff.Commands.On())
    assert len(writes())==before+1
    await both(101,C.OnOff,C.OnOff.Attributes.OnOff,True)
    # If both the report and readback vanish, old equal state is not confirmation.
    (root/"tuya-drop-all").touch()
    before=len(writes())
    try:await controllers[1].SendCommand(node,101,C.OnOff.Commands.On())
    except (InteractionModelError,TimeoutError):pass
    else:raise AssertionError("unconfirmed Tuya write succeeded")
    assert len(writes())==before+1
    (root/"tuya-drop-all").unlink()
    send(90,record(2,1,1))
    await both(101,C.OnOff,C.OnOff.Attributes.OnOff,True)
    # A malformed multi-DP report cannot partially update the first valid field.
    send(91,record(5,2,-7))
    await both(110,C.TemperatureMeasurement,C.TemperatureMeasurement.Attributes.MeasuredValue,-700)
    send(91,record(5,2,28),bytes([3,2,0,4,1]))
    # Following same-peer report fences processing without a blind quiet wait.
    send(91,record(3,2,46))
    await both(111,C.SoilMeasurement,C.SoilMeasurement.Attributes.SoilMoistureMeasuredValue,46)
    assert await read(controllers[0],110,C.TemperatureMeasurement,C.TemperatureMeasurement.Attributes.MeasuredValue)==-700
    # Each physical property keeps its own last report, even on one Tuya MCU:
    # a sibling DP's report neither renews nor retires it.
    queue=asyncio.Queue();loop=asyncio.get_running_loop()
    attr=C.SoilMeasurement.Attributes.SoilMoistureMeasuredValue
    sub=await controllers[1].ReadAttribute(node,[(111,attr)],reportInterval=(0,2))
    sub.SetAttributeUpdateCallback(lambda path,tx:loop.call_soon_threadsafe(queue.put_nowait,tx.GetAttribute(path)))
    try:
        send(91,record(3,2,49))
        async with asyncio.timeout(3):
            while await queue.get()!=49:pass
        await asyncio.sleep(3)
        send(91,record(5,2,12))
        await both(110,C.TemperatureMeasurement,C.TemperatureMeasurement.Attributes.MeasuredValue,1200)
        await asyncio.sleep(1.5)  # Past the old four-second freshness of DP3.
        while not queue.empty():assert queue.get_nowait()==49
        assert await read(controllers[0],111,C.SoilMeasurement,attr)==49
    finally:sub.Shutdown()
    print(f"PASS {phase} Tuya: independent relays, ON/OFF/Toggle once, missing report failure and recovery, soil/temperature/radar/lux/power/energy, malformed-frame atomicity",flush=True)
