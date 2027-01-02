"""Native Matter climate controls over independently modelled standard Zigbee peers.

The peer owns setpoints and modes; assertions cross the serial boundary and read
back on both fabrics. No HA/MQTT handler or copied bridge validation is involved.
"""
import asyncio
import json

THERMOSTAT_SHORT = 27
FAN_SHORT = 28
THERMOSTATS = {190: 1, 191: 2, 192: 3}
FANS = {193: 1, 194: 2, 195: 3}
HEAT = {3: (0x29, 500), 4: (0x29, 3000), 0x12: (0x29, 2000),
        0x14: (0x29, 1600), 0x15: (0x29, 700), 0x16: (0x29, 2800), 8: (0x20, 40)}
COOL = {5: (0x29, 1600), 6: (0x29, 3500), 0x11: (0x29, 2400),
        0x13: (0x29, 2800), 0x17: (0x29, 1800), 0x18: (0x29, 3300), 7: (0x20, 10)}
COMMON = {0: (0x29, 2150), 2: (0x18, 1), 0x10: (0x28, -5),
          0x1c: (0x30, 0), 0x1e: (0x30, 0), 0x29: (0x19, 0)}
DEFAULTS = {
    1: dict(COMMON | COOL | {0x1b: (0x30, 0)}),
    2: dict(COMMON | HEAT | COOL | {0x1b: (0x30, 4), 0x19: (0x28, 20)}),
    3: dict(COMMON | HEAT | {0x1b: (0x30, 2)}),
}
WRITABLE = set(range(0x10, 0x1a)) | {0x1c}

def encode(ty, value):
    return value.to_bytes(2 if ty in (0x21, 0x29, 0x19) else 1, "little", signed=ty in (0x28, 0x29))

def install(state):
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for short, endpoints, cluster in [(27, THERMOSTATS, 0x201), (28, FANS, 0x202)]:
        ieee = f"{0x1122334455660000 + short:016x}"
        entries = [dict(event="target", ieee=ieee, short=short, identity_source="announcement"),
                   dict(event="active_endpoints", sequence=1, endpoints=list(endpoints.values()))]
        for matter_ep, ep in endpoints.items():
            entries.append(dict(event="simple_descriptor", sequence=2, endpoint=ep,
                descriptor=dict(profile=0x104, device=0x301 if cluster==0x201 else 0x302,
                                version=0, servers=[0,3,cluster], clients=[])))
            values = DEFAULTS[ep] if cluster==0x201 else {0:(0x30,0),1:(0x30,ep+1)}
            for attr, (ty, value) in values.items():
                entries.append(dict(event="attribute", sequence=3, endpoint=ep, cluster=cluster,
                    attribute=attr, result="value", data_type=ty, bytes=list(encode(ty,value))))
            if cluster == 0x201:
                kind = {"thermostat":dict(control_sequence=values[0x1b][1],
                    heating=dict(minimum=500,maximum=3000) if ep in (2,3) else None,
                    cooling=dict(minimum=1600,maximum=3500) if ep in (1,2) else None,
                    occupancy=True, auto_mode=ep==2, calibration=dict(minimum=-25,maximum=25), running_mode=ep==2,
                    running_state=True, heating_demand=ep in (2,3),cooling_demand=ep in (1,2))}
            else:
                kind = {"fan": ["low_medium_high_auto", "low_high_auto", "on_auto"][ep-1]}
            config["sources"].append(dict(ieee=ieee,endpoint=ep,matter_endpoint=matter_ep,
                kind=kind,interview=f"climate-{short}.jsonl",identify="visible_indicator"))
        entries.append(dict(event="finished"))
        (state/f"climate-{short}.jsonl").write_text("".join(json.dumps(dict(unix_ms=0,**r))+"\n" for r in entries))
    path.write_text(json.dumps(config))

def attribute(peers, short, ep, cluster, attr):
    if short == 27 and cluster == 0x201:
        default = DEFAULTS.get(ep, {}).get(attr)
    elif short == 28 and cluster == 0x202:
        default = (0x30, 0 if attr == 0 else ep+1) if attr in (0,1) else None
    else:
        return None
    if default is None:
        return None
    ty, value = default
    return peers.values.get((short,ep,cluster,attr), (ty,encode(ty,value)))

def observe(peers, short, ep, cluster, body):
    """A physical climate change updates readback state as well as its report.

    This explicit fixture event is separate from raw zcl injection, which other
    tests use for intentionally delayed or conflicting radio observations.
    """
    assert (short,cluster) in ((27,0x201),(28,0x202))
    assert len(body)>=3 and body[0]&0xef==8 and body[2]==0x0a
    offset=3;updates=[]
    while offset<len(body):
        assert len(body)-offset>=3
        attr=int.from_bytes(body[offset:offset+2],"little");ty=body[offset+2];offset+=3
        expected=attribute(peers,short,ep,cluster,attr)
        assert expected is not None and expected[0]==ty
        width=2 if ty in (0x21,0x29,0x19) else 1
        assert len(body)-offset>=width
        updates.append(((short,ep,cluster,attr),(ty,body[offset:offset+width])));offset+=width
    peers.values.update(updates)

def write(peers, short, ep, cluster, attr, ty, raw):
    """Return the peer's foundation write status, with bounded fault injection."""
    marker = peers.directory / "climate-next-write"
    action = marker.read_text().strip() if marker.exists() else ""
    if marker.exists(): marker.unlink()
    if action == "refuse": return 0x87
    expected = attribute(peers,short,ep,cluster,attr)
    if expected is None or expected[0] != ty or (cluster==0x201 and attr not in WRITABLE) or (cluster==0x202 and attr!=0):
        return 0x86
    if cluster == 0x201:
        candidate = {a: int.from_bytes(attribute(peers,short,ep,cluster,a)[1],"little",signed=t in (0x28,0x29))
                     for a,(t,_) in DEFAULTS[ep].items()}
        candidate[attr] = int.from_bytes(raw,"little",signed=ty in (0x28,0x29))
        # This peer refuses unsafe intermediate states. It does not implement
        # Matter's coupling policy: the bridge must order its physical writes.
        for point,lo,hi in [(0x12,0x15,0x16),(0x14,0x15,0x16),(0x11,0x17,0x18),(0x13,0x17,0x18)]:
            if point in candidate and not candidate[lo] <= candidate[point] <= candidate[hi]:return 0x87
        if 0x19 in candidate:
            for heat,cool in [(3,5),(4,6),(0x15,0x17),(0x16,0x18),(0x12,0x11),(0x14,0x13)]:
                if candidate[heat]+candidate[0x19]*10>candidate[cool]:return 0x87
    if action != "ignore": peers.values[short,ep,cluster,attr] = (ty,raw)
    if action == "refuse-second": marker.write_text("refuse")
    if action == "readback-refuse":
        (peers.directory/"refuse-read").write_text(f"{short} {cluster} {attr}")
    return 0

def raise_lower(peers, short, ep, body):
    assert short == 27 and len(body)==2 and body[0] in (0,1,2)
    amount = int.from_bytes(body[1:],"little",signed=True)*10
    values = DEFAULTS[ep]
    def get(attr): return int.from_bytes(attribute(peers,27,ep,0x201,attr)[1],"little",signed=True)
    next_values={}
    for attr,lo,hi,mode in [(0x12,0x15,0x16,0),(0x11,0x17,0x18,1)]:
        if attr in values and body[0] in (mode,2):
            next_values[attr] = max(get(lo),min(get(hi),get(attr)+amount))
    if 0x19 in values:
        heat=next_values.get(0x12,get(0x12));cool=next_values.get(0x11,get(0x11));band=get(0x19)*10
        if cool-heat<band:
            if body[0]==0:next_values[0x11]=heat+band
            elif body[0]==1:next_values[0x12]=cool-band
            elif amount>0:next_values[0x12]=cool-band
            else:next_values[0x11]=heat+band
    for attr,value in next_values.items():peers.values[27,ep,0x201,attr]=(0x29,encode(0x29,value))

async def verify(controllers,node,root,phase):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    from chip.interaction_model import Status
    th=C.Thermostat; ta=th.Attributes; fan=C.FanControl; fa=fan.Attributes
    async def read(ctrl,ep,cluster,attr):
        return (await ctrl.ReadAttribute(node,[(ep,attr)]))[ep][cluster][attr]
    async def both(ep,cluster,attr,wanted):
        for ctrl in controllers:
            try:
                async with asyncio.timeout(5):
                    while (value:=await read(ctrl,ep,cluster,attr)) != wanted: await asyncio.sleep(.05)
            except TimeoutError:
                raise AssertionError((ep,attr.__name__,value,wanted)) from None
    def mutations(short):
        rows=(json.loads(line) for line in (root/"unicast.jsonl").read_text().splitlines())
        return [r for r in rows if r["short"]==short and
                ((bytes.fromhex(r["zcl"])[0]&3)==1 or bytes.fromhex(r["zcl"])[2]==2)]
    async def sent(short,before,count):
        # The node answers a write when it takes it; the device gets it next.
        async with asyncio.timeout(5):
            while len(mutations(short))<before+count: await asyncio.sleep(.05)
    async def report(mep,attr,value):
        ep=THERMOSTATS[mep]; ty=DEFAULTS[ep][attr][0]
        body=bytes.fromhex("18420a")+attr.to_bytes(2,"little")+bytes([ty])+encode(ty,value)
        (root/"reports").write_text(f"climate-report 27 {ep} 513 {body.hex()}\n")
        await asyncio.sleep(.05)
    # Renew source reports so each test is independent of earlier expiry suites.
    for mep,ep in THERMOSTATS.items():
        for attr,(ty,value) in DEFAULTS[ep].items(): await report(mep,attr,value)
    for mep,ep in FANS.items():
        (root/"reports").write_text(f"climate-report 28 {ep} 514 18420a00003000\n")
        await asyncio.sleep(.05)
    for ctrl in controllers:
        for ep,features in [(190,6),(191,39),(192,5)]:
            assert await read(ctrl,ep,th,ta.FeatureMap)==features
            attrs=await read(ctrl,ep,th,ta.AttributeList)
            assert (0x11 in attrs)==(ep!=192) and (0x12 in attrs)==(ep!=190)
            assert (0x19 in attrs)==(ep==191)
            assert {2,0x10,0x29}<=set(attrs)
            assert (0x1e in attrs)==(ep==191)
        for ep,seq in [(193,2),(194,3),(195,4)]:
            assert await read(ctrl,ep,fan,fa.FeatureMap)==2
            assert await read(ctrl,ep,fan,fa.FanModeSequence)==seq
            assert set(await read(ctrl,ep,fan,fa.AttributeList))=={0,1,2,3,0xfff8,0xfff9,0xfffb,0xfffc,0xfffd}
    queues=[];subs=[];loop=asyncio.get_running_loop()
    try:
        for ctrl in controllers:
            q=asyncio.Queue()
            sub=await ctrl.ReadAttribute(node,[(191,ta.OccupiedCoolingSetpoint),(191,ta.ThermostatRunningState),(193,fa.FanMode)],reportInterval=(0,2))
            sub.SetAttributeUpdateCallback(lambda p,t,q=q:loop.call_soon_threadsafe(q.put_nowait,(p.AttributeType,t.GetAttribute(p))))
            queues.append(q);subs.append(sub)
        actions=[(190,ta.SystemMode,3),(190,ta.OccupiedCoolingSetpoint,2350),
                 (190,ta.UnoccupiedCoolingSetpoint,2850),(190,ta.MinCoolSetpointLimit,1850),
                 (190,ta.MaxCoolSetpointLimit,3250),(191,ta.SystemMode,1),
                 (191,ta.OccupiedHeatingSetpoint,2050),(191,ta.OccupiedCoolingSetpoint,2500),
                 (191,ta.UnoccupiedHeatingSetpoint,1700),(191,ta.UnoccupiedCoolingSetpoint,2850),
                 (191,ta.MinHeatSetpointLimit,800),(191,ta.MaxHeatSetpointLimit,2750),
                 (191,ta.LocalTemperatureCalibration,-10),
                 (192,ta.SystemMode,4),(192,ta.OccupiedHeatingSetpoint,2100)]
        previous_ep=None
        for index,(ep,attr,value) in enumerate(actions):
            if ep!=previous_ep:
                for wire_attr,(_,wire_value) in DEFAULTS[THERMOSTATS[ep]].items():await report(ep,wire_attr,wire_value)
                previous_ep=ep
            before=len(mutations(27));ctrl=controllers[index%2]
            result=await ctrl.WriteAttribute(node,[(ep,attr(value))])
            assert result[0].Status==Status.Success,(ep,attr,result)
            await both(ep,th,attr,value)
            assert len(mutations(27))==before+1
        # Physical controller state is projected independently of desired mode.
        # The PI demands are not served: deprecated, and the running state says it.
        for attr,value,cls in [(0x29,2,ta.ThermostatRunningState),(0x1e,3,ta.ThermostatRunningMode),
                               (2,0,ta.Occupancy)]:
            await report(191,attr,value);await both(191,th,cls,value)
        for q in queues:
            seen=set()
            async with asyncio.timeout(5):
                while len(seen)<2:
                    attr,value=await q.get()
                    if attr==ta.OccupiedCoolingSetpoint and value==2500:seen.add("setpoint")
                    if attr==ta.ThermostatRunningState and value==2:seen.add("running")
        current={0x1c:1,0x12:2050,0x11:2500,0x14:1700,0x13:2850,0x15:800,0x16:2750,0x10:-10}
        for attr,(_,value) in DEFAULTS[2].items():await report(191,attr,current.get(attr,value))
        before=len(mutations(27))
        for ep,attr,value in [(190,ta.SystemMode,4),(192,ta.SystemMode,3),
                              (191,ta.OccupiedHeatingSetpoint,2800),(191,ta.MinHeatSetpointLimit,2200)]:
            result=await controllers[1].WriteAttribute(node,[(ep,attr(value))])
            assert result[0].Status==Status.ConstraintError,(ep,attr,result)
        assert len(mutations(27))==before
        for mode,amount,heat,cool in [(0,1,2060,2500),(1,-1,2060,2490),(2,1,2070,2500)]:
            before=len(mutations(27))
            await controllers[1].SendCommand(node,191,th.Commands.SetpointRaiseLower(mode=mode,amount=amount))
            await both(191,th,ta.OccupiedHeatingSetpoint,heat);await both(191,th,ta.OccupiedCoolingSetpoint,cool)
            frames=mutations(27)[before:];assert len(frames)==1 and bytes.fromhex(frames[0]["zcl"])[3:]==bytes([mode,amount&255])
        # Matter capability writes are mandated successful no-ops.
        before=len(mutations(27))
        for attr,value,current in [(ta.ControlSequenceOfOperation,0,4),(ta.MinSetpointDeadBand,9,20)]:
            result=await controllers[1].WriteAttribute(node,[(191,attr(value))])
            assert result[0].Status==Status.Success,result
            await both(191,th,attr,current)
        assert len(mutations(27))==before
        # The bridge keeps each transaction number of a device's cluster for the
        # 16 s a late reply may take (LATE_REPLY_WINDOW). This peer, answering at
        # once, would go through all 256 of them in less.
        await asyncio.sleep(16)
        # Required coupling is exercised through real Matter writes. The serial
        # peer refuses an unsafe intermediate state instead of fixing it for us.
        cases=[({},ta.OccupiedHeatingSetpoint,2300,[(0x11,2500),(0x12,2300)]),
               ({},ta.OccupiedCoolingSetpoint,2100,[(0x12,1900),(0x11,2100)]),
               ({},ta.UnoccupiedHeatingSetpoint,2700,[(0x13,2900),(0x14,2700)]),
               ({0x14:1900},ta.UnoccupiedCoolingSetpoint,2000,[(0x14,1800),(0x13,2000)]),
               ({0x12:1000,0x14:1100},ta.MinHeatSetpointLimit,1500,[(0x12,1500),(0x14,1500),(0x15,1500)]),
               ({},ta.MaxHeatSetpointLimit,1800,[(0x12,1800),(0x16,1800)]),
               ({},ta.MinCoolSetpointLimit,2600,[(0x11,2600),(0x17,2600)]),
               ({0x13:3200},ta.MaxCoolSetpointLimit,3100,[(0x13,3100),(0x18,3100)]),
               ({},ta.LocalTemperatureCalibration,127,[(0x10,25)]),
               ({},ta.LocalTemperatureCalibration,-127,[(0x10,-25)])]
        by_id={a.attribute_id:a for a in vars(ta).values() if isinstance(a,type) and hasattr(a,"attribute_id")}
        for overrides,attr,value,expected in cases:
            for wire_attr,(_,wire_value) in DEFAULTS[2].items():await report(191,wire_attr,overrides.get(wire_attr,wire_value))
            before=len(mutations(27))
            result=await controllers[0].WriteAttribute(node,[(191,attr(value))])
            assert result[0].Status==Status.Success,(attr,value,result)
            await sent(27,before,len(expected))
            frames=[bytes.fromhex(r["zcl"]) for r in mutations(27)[before:]]
            actual=[(int.from_bytes(b[3:5],"little"),int.from_bytes(b[6:],"little",signed=b[5] in (0x28,0x29))) for b in frames]
            assert actual==expected,(actual,expected)
            for wire_attr,wire_value in expected:await both(191,th,by_id[wire_attr],wire_value)
        # A second-step refusal does not turn a partially applied operation into
        # a clean refusal or replay either write; stale coupled values disappear.
        for wire_attr,(_,wire_value) in DEFAULTS[2].items():await report(191,wire_attr,wire_value)
        before=len(mutations(27))
        await controllers[1].SendCommand(node,191,th.Commands.SetpointRaiseLower(mode=0,amount=127))
        await both(191,th,ta.OccupiedHeatingSetpoint,2800);await both(191,th,ta.OccupiedCoolingSetpoint,3000)
        assert len(mutations(27))==before+1
        for wire_attr,(_,wire_value) in DEFAULTS[2].items():await report(191,wire_attr,wire_value)
        before=len(mutations(27));(root/"climate-next-write").write_text("refuse-second")
        result=await controllers[0].WriteAttribute(node,[(191,ta.OccupiedHeatingSetpoint(2300))])
        assert result[0].Status==Status.Success,result
        await sent(27,before,2)
        assert len(mutations(27))==before+2
        # The bridge does not retry or guess: it forgets the coupled values and
        # may re-read the peer. Neither view may show the pre-write value of the
        # moved setpoint; each is unknown or the partially applied physical
        # state (first step written, refused second step not).
        first=bytes.fromhex(mutations(27)[before]["zcl"])
        moved=int.from_bytes(first[3:5],"little");moved_to=int.from_bytes(first[6:8],"little",signed=True)
        await asyncio.sleep(.5)
        for attr,physical in [(by_id[moved],moved_to),(ta.OccupiedHeatingSetpoint,DEFAULTS[2][0x12][1])]:
            for ctrl in controllers:
                value=await read(ctrl,191,th,attr)
                assert value==physical,(attr,value,physical)
        for wire_attr,(_,wire_value) in DEFAULTS[2].items():await report(191,wire_attr,wire_value)
        for action in ("refuse","ignore","readback-refuse"):
            for attr,(_,value) in DEFAULTS[1].items():await report(190,attr,value)
            before=len(mutations(27));(root/"climate-next-write").write_text(action)
            result=await controllers[0].WriteAttribute(node,[(190,ta.OccupiedCoolingSetpoint(2300))])
            assert result[0].Status==Status.Success,(action,result)
            await sent(27,before,1)
            # What the device holds: applied, but its read-back refused, or not.
            await both(190,th,ta.OccupiedCoolingSetpoint,2300 if action=="readback-refuse" else DEFAULTS[1][0x11][1])
            assert len(mutations(27))==before+1
            # Recover from the physical value after the uncertain mutation; no retry.
            for attr,(_,value) in DEFAULTS[1].items():await report(190,attr,value)
            result=await controllers[1].WriteAttribute(node,[(190,ta.OccupiedCoolingSetpoint(2350))])
            assert result[0].Status==Status.Success,result
            await sent(27,before,2)
        await report(191,0,-32768);await both(191,th,ta.LocalTemperature,NullValue)
        await report(191,0,2150);await both(191,th,ta.LocalTemperature,2150)
        for ep in FANS:
            before=len(mutations(28))
            result=await controllers[0].WriteAttribute(node,[(ep,fa.FanMode(5))])
            assert result[0].Status==Status.Success,result
            await both(ep,fan,fa.FanMode,5);await both(ep,fan,fa.PercentSetting,NullValue)
            await both(ep,fan,fa.PercentCurrent,0)  # the speed it chose is not known
            result=await controllers[1].WriteAttribute(node,[(ep,fa.PercentSetting(NullValue))])
            assert result[0].Status==Status.Success and len(mutations(28))==before+1
            result=await controllers[1].WriteAttribute(node,[(ep,fa.PercentSetting(100))])
            assert result[0].Status==Status.Success,result
            await both(ep,fan,fa.FanMode,3);await both(ep,fan,fa.PercentCurrent,100)
            last=mutations(28)[-1];assert bytes.fromhex(last["zcl"])[-1]==(4 if ep==195 else 3)
        for q in queues:
            async with asyncio.timeout(5):
                while True:
                    attr,value=await q.get()
                    if attr==fa.FanMode and value==5:break
        before=len(mutations(28))
        for ep,mode in [(194,2),(195,1),(195,2)]:
            result=await controllers[0].WriteAttribute(node,[(ep,fa.FanMode(mode))])
            assert result[0].Status==Status.ConstraintError
        assert len(mutations(28))==before
        for action in ("refuse","ignore","readback-refuse"):
            before=len(mutations(28));(root/"climate-next-write").write_text(action)
            result=await controllers[0].WriteAttribute(node,[(193,fa.FanMode(1))])
            assert result[0].Status==Status.Success,(action,result)
            await sent(28,before,1)
            await both(193,fan,fa.FanMode,1 if action=="readback-refuse" else 3)
            assert len(mutations(28))==before+1
            result=await controllers[1].WriteAttribute(node,[(193,fa.FanMode(3))])
            assert result[0].Status==Status.Success,result
            await both(193,fan,fa.FanMode,3)
        # A data-version filtered reader must see unsolicited reports.
        from chip.clusters.Attribute import DataVersion
        await report(191,0,2160);await both(191,th,ta.LocalTemperature,2160)
        versions=[]
        for ctrl in controllers:
            versions.append((await ctrl.ReadAttribute(node,[(191,th)]))[191][th][DataVersion])
        await report(191,0,2170);await both(191,th,ta.LocalTemperature,2170)
        fresh_versions=[]
        for ctrl,old in zip(controllers,versions):
            result=(await ctrl.ReadAttribute(node,[(191,th)],dataVersionFilters=[(191,th,old)]))[191][th]
            assert result[ta.LocalTemperature]==2170 and result[DataVersion]!=old
            fresh_versions.append(result[DataVersion])
        (root/"reports").write_text("climate-report 28 1 514 187d0a00003001\n")
        await both(193,fan,fa.FanMode,1)
        fan_versions=[(await ctrl.ReadAttribute(node,[(193,fan)]))[193][fan][DataVersion] for ctrl in controllers]
        freshness=json.loads((root/"state"/"bench.json").read_text())["freshness_seconds"]
        await asyncio.sleep(freshness+.5)
        # Silence is not a network event: the last physical values stay, and a
        # data-version filtered reader sees no spurious change.
        for ctrl,old,fan_old in zip(controllers,fresh_versions,fan_versions):
            result=(await ctrl.ReadAttribute(node,[(191,th)]))[191][th]
            assert result[ta.LocalTemperature]==2170 and result[DataVersion]==old,result
            result=(await ctrl.ReadAttribute(node,[(193,fan)]))[193][fan]
            assert result[fa.FanMode]==1 and result[DataVersion]==fan_old,result
        (root/"reports").write_text("climate-report 28 1 514 187e0a00003003\n")
        await both(193,fan,fa.FanMode,3)
        print(f"PASS {phase} native climate: cooling/auto/heat, occupied/unoccupied setpoints, bounds/calibration, running/demand/occupancy reports, both fabrics and subscriptions, refusals/unconfirmed writes, no replay, unknown recovery and auto fan sequences",flush=True)
    finally:
        for sub in subs:sub.Shutdown()
