"""Independent golden-wire checks for every remaining reviewed property."""
import asyncio
import json
from protocol_services import interview
from tuya_fixtures import record

# Field ID -> (DP, Tuya type, radio value, Matter value). This is test evidence,
# deliberately independent of the production profile's encoding/decoding.
SOIL={0:(9,4,1,1),1:(14,4,2,2),2:(15,2,87,87)}
RADAR={3:(9,2,123,1230),4:(2,2,7,7),5:(4,2,450,4500),6:(3,2,15,150),7:(102,2,25,2500),8:(101,2,7,700)}
METER={9:(14,4,2,2),10:(16,1,1,1),11:(21,2,-123,-123),12:(23,2,2301,230100)}
SWITCH={**METER,13:(7,2,60,60)}
DOUBLE={**METER,14:(101,1,1,1)}
COVER={15:(3,2,37,37),16:(105,2,99,99)}
PEERS=[(90,120,'_TZE284_lq0ffndf',DOUBLE), (91,121,'_TZE284_oitavov2',SOIL),
       (92,122,'_TZE204_qasjif9e',RADAR),(93,123,'_TZE200_gbagoilo',SWITCH),
       (94,124,'_TZE200_rddyvrci',COVER),(95,125,'_TZE200_cowvfni3',COVER),
       (96,126,'_TZE284_xnwxmj8z',SWITCH)]
READONLY={1,2,3,11,12}

def install(state):
    path=state/'bench.json'; config=json.loads(path.read_text())
    for short,ep,maker,fields in PEERS:
        name=interview(state,short,maker)
        mask=sum(1<<f for f in fields)
        if fields is COVER:mask|=(1<<17)|(1<<18)
        config['sources'].append(dict(ieee=f'{0x1122334455660000+short:016x}',endpoint=1,matter_endpoint=ep,
            kind=dict(device_configuration=mask),interview=name,tuya=dict(property='configuration')))
    path.write_text(json.dumps(config))

async def verify(controllers,node,root,phase):
    from configuration_cluster import Configuration as C, SetField, ATTRS, register
    register()
    from chip.interaction_model import InteractionModelError
    from chip.clusters.Types import NullValue
    ledger=root/'unicast.jsonl'
    def writes():
        return [r for r in map(json.loads,ledger.read_text().splitlines())
                if r['cluster']==0xef00 and bytes.fromhex(r['zcl'])[2]==0]
    def send(short,records):
        zcl=bytes([0x19,0x68,2,0,1])+b''.join(records)
        (root/'reports').write_text(f'zcl {short} 61184 {zcl.hex()}\n')
    async def read(ctrl,ep,ident):
        attr=ATTRS[ident]
        return (await ctrl.ReadAttribute(node,[(ep,attr)]))[ep][C][attr]
    async def both(ep,ident,expected):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while (await read(ctrl,ep,ident))!=expected:await asyncio.sleep(.025)
    cases=0
    for short,ep,maker,fields in PEERS:
        # A mains startup query legitimately populates retained settings. Check
        # the last physical reply (including restore-time changes), rather than
        # treating a successfully reconciled setting as an unexpected cache.
        first = next(iter(fields))
        expected = NullValue
        if short in (90,93,94,95,96):
            # power_on_behavior is DP14 in the switch cases; curtain motors
            # answer the read-all with their position on DP3.
            assert first == (15 if short in (94,95) else 9)
            replies = root / "tuya-query-responses.jsonl"
            if replies.exists():
                for reply in map(json.loads, replies.read_text().splitlines()):
                    if reply["short"] == short and str(fields[first][0]) in reply["values"]:
                        expected = reply["values"][str(fields[first][0])][1]
        # After a restart the state cache may put back the last physically
        # reported setting from the previous run, with its original age.
        retained = {expected} | ({fields[first][3]} if phase == 'restore' and expected == NullValue else set())
        assert await read(controllers[0],ep,first) in retained, (short, first, retained)
        expected_mask=sum(1<<f for f in fields) | ((1<<17)|(1<<18) if fields is COVER else 0)
        await both(ep,0xfffc,expected_mask)
        attrs=await read(controllers[0],ep,0xfffb)
        assert set(attrs)==set(fields)|set(range(0xfff8,0xfffe)),attrs
        send(short,[record(dp,ty,raw) for dp,ty,raw,value in fields.values()])
        for ident,(dp,ty,raw,value) in fields.items():
            await both(ep,ident,value);cases+=1
            if ident in READONLY:continue
            before=len(writes())
            await controllers[cases%2].SendCommand(node,ep,SetField(ident,value))
            new=writes()[before:];assert len(new)==1,new
            assert bytes.fromhex(new[0]['zcl'])[5:]==record(2 if fields is COVER and ident==15 else dp,2 if ident in (0,9) else ty,raw),new
            await both(ep,ident,value)
        # Supported-on-another-profile and read-only requests never reach the radio.
        for ident,value in [(31,0),(next(iter(READONLY & fields.keys()),2),0)]:
            before=len(writes())
            try:await controllers[0].SendCommand(node,ep,SetField(ident,value))
            except InteractionModelError:pass
            else:raise AssertionError('unsupported setting accepted')
            assert len(writes())==before
        if fields is COVER:
            for action,dpvalue in enumerate(([1,2,0] if short==94 else [0,2,1])):
                before=len(writes());await controllers[0].SendCommand(node,ep,SetField(17,action))
                assert len(writes())==before+1
                frame=bytes.fromhex(writes()[-1]['zcl'])
                assert not frame[0]&16 and frame[5:]==record(1,4,dpvalue),frame
            await controllers[1].SendCommand(node,ep,SetField(18,1))
            assert bytes.fromhex(writes()[-1]['zcl'])[5:]==record(5,4,1)
            # Direction/action commands cannot fabricate position/movement state.
            await both(ep,15,37)
    # Configuration requires Manage, not merely permission to operate a light.
    from chip.clusters import Objects as Standard
    access=Standard.AccessControl
    ctrl=controllers[0]
    original=(await ctrl.ReadAttribute(node,[(0,access.Attributes.Acl)]))[0][access][access.Attributes.Acl]
    own=original[0]
    def grant(privilege,targets):
        return access.Structs.AccessControlEntryStruct(privilege=privilege,authMode=2,
            subjects=own.subjects,targets=targets,fabricIndex=own.fabricIndex)
    root_admin=grant(5,[access.Structs.AccessControlTargetStruct(endpoint=0)])
    try:
        for privilege in (1,3):
            result=await ctrl.WriteAttribute(node,[(0,access.Attributes.Acl([root_admin,grant(privilege,[access.Structs.AccessControlTargetStruct(cluster=C.id)])]))])
            assert all(int(r.Status)==0 for r in result),result
            before=len(writes())
            try:await ctrl.SendCommand(node,122,SetField(4,7))
            except InteractionModelError as exc:assert int(exc.status)==0x7e,exc
            else:raise AssertionError('non-manager changed configuration')
            assert len(writes())==before
        result=await ctrl.WriteAttribute(node,[(0,access.Attributes.Acl([root_admin,grant(4,[access.Structs.AccessControlTargetStruct(cluster=C.id)])]))])
        assert all(int(r.Status)==0 for r in result),result
        await ctrl.SendCommand(node,122,SetField(4,7))
    finally:
        result=await ctrl.WriteAttribute(node,[(0,access.Attributes.Acl(original))])
        assert all(int(r.Status)==0 for r in result),result
    # Numeric and enum constraints are rejected before a mutation.
    for ep,ident,value in [(122,4,10),(122,5,9501),(122,8,10100),(123,13,43201),(121,0,2),(124,15,101),(124,16,256),(124,17,3),(125,18,2)]:
        before=len(writes())
        try:await controllers[0].SendCommand(node,ep,SetField(ident,value))
        except InteractionModelError:pass
        else:raise AssertionError((ep,ident,value,'invalid setting accepted'))
        assert len(writes())==before
    # An equal stale value and an adapter send ACK cannot confirm a new write.
    (root/'tuya-drop-all').touch();before=len(writes())
    try:
        try:await controllers[1].SendCommand(node,122,SetField(4,7))
        except (InteractionModelError,TimeoutError):pass
        else:raise AssertionError('lost report accepted')
        assert len(writes())==before+1
    finally:(root/'tuya-drop-all').unlink()
    # A cover action needs a positive command response; rejection and silence fail once.
    for marker in ('tuya-reject','tuya-drop-all'):
        (root/marker).touch();before=len(writes())
        try:
            try:await controllers[0].SendCommand(node,124,SetField(17,2))
            except (InteractionModelError,TimeoutError):pass
            else:raise AssertionError('unaccepted cover action succeeded')
            assert len(writes())==before+1
        finally:(root/marker).unlink(missing_ok=True)
    # Both fabrics receive a diagnostic update. A sibling property's report
    # neither renews nor retires the battery reading; it stays as reported.
    loop=asyncio.get_running_loop();queues=[asyncio.Queue(),asyncio.Queue()];subs=[]
    try:
        for ctrl,queue in zip(controllers,queues):
            sub=await ctrl.ReadAttribute(node,[(121,ATTRS[2])],reportInterval=(0,2))
            sub.SetAttributeUpdateCallback(lambda path,tx,q=queue:loop.call_soon_threadsafe(q.put_nowait,tx.GetAttribute(path)))
            subs.append(sub)
        send(91,[record(15,2,88)])
        for queue in queues:
            async with asyncio.timeout(3):
                while await queue.get()!=88:pass
        await asyncio.sleep(3)
        send(91,[record(9,4,0)])
        await both(121,0,0)
        await asyncio.sleep(1.5)
        for queue in queues:
            while not queue.empty():assert queue.get_nowait()==88
        await both(121,2,88)
    finally:
        for sub in subs:sub.Shutdown()
    # A malformed aggregate does not partially update settings.
    bad=(bytes([0x19,0x68,2,0,1])+record(2,2,6)+bytes([3,2,0,4,1])).hex()
    fence=(bytes([0x19,0x69,2,0,1])+record(9,2,222)).hex()
    (root/'reports').write_text(f'zcl 92 61184 {bad}\nzcl 92 61184 {fence}\n')
    await both(122,3,2220)
    # Old fields may expire, but they must never contain the malformed batch's value.
    assert await read(controllers[0],122,4)!=6
    print(f'PASS {phase} configuration: {cases} report mappings, all writable fields, both cover enums, positive/negative/missing action ACKs, invalid/read-only and ACL rejection, lost confirmation, subscriptions/expiry on two fabrics',flush=True)
