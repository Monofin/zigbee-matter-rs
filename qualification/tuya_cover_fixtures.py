"""Standard WindowCovering uses real arrival reports, not a quiet-time stop guess."""
import asyncio
import json
from protocol_services import interview
from tuya_fixtures import record

PEERS=((94,160,'_TZE200_rddyvrci'),(95,161,'_TZE200_cowvfni3'))


def install(state):
    path=state/'bench.json'
    config=json.loads(path.read_text())
    for short,ep,maker in PEERS:
        name=interview(state,short,maker)
        config['sources'].append(dict(ieee=f'{0x1122334455660000+short:016x}', endpoint=1,
            matter_endpoint=ep, kind=dict(position_aware_cover='drapery'),
            interview=name, tuya=dict(property='position')))
    path.write_text(json.dumps(config))


async def verify(controllers,node,root,phase):
    from chip.clusters import Objects as C
    from chip.clusters.Attribute import ValueDecodeFailure
    from chip.clusters.Types import NullValue
    from chip.interaction_model import InteractionModelError
    from configuration_cluster import SetField
    cluster=C.WindowCovering
    attrs=cluster.Attributes
    ledger=root/'unicast.jsonl'
    def writes():
        return [r for r in map(json.loads,ledger.read_text().splitlines())
                if r['cluster']==0xef00 and bytes.fromhex(r['zcl'])[2]==0]
    def report(short,dp,value):
        zcl=bytes([0x19,0x65,2,0,1])+record(dp,2,value)
        (root/'reports').write_text(f'zcl {short} 61184 {zcl.hex()}\n')
    async def read(ctrl,ep,attr):
        return (await ctrl.ReadAttribute(node,[(ep,attr)]))[ep][cluster][attr]
    async def both(ep,attr,expected):
        for ctrl in controllers:
            async with asyncio.timeout(3):
                while await read(ctrl,ep,attr)!=expected:await asyncio.sleep(.025)
    for short,ep,maker in PEERS:
        await both(ep,attrs.FeatureMap,5)  # Lift + position-aware lift.
        report(short,3,37)
        await both(ep,attrs.CurrentPositionLiftPercent100ths,6300)
        await both(ep,attrs.OperationalStatus,0)
        report(short,2,80)
        await both(ep,attrs.TargetPositionLiftPercent100ths,2000)
        await both(ep,attrs.OperationalStatus,5)
        await both(ep,attrs.CurrentPositionLiftPercent100ths,6300)
        report(short,3,80)
        await both(ep,attrs.CurrentPositionLiftPercent100ths,2000)
        await both(ep,attrs.OperationalStatus,0)
        # Correct action enums differ between the two reviewed motors.
        for ctrl,command,raw,target in [
            (controllers[0],cluster.Commands.UpOrOpen(),2,0),
            (controllers[1],cluster.Commands.DownOrClose(),1 if short==94 else 0,10000),
        ]:
            before=len(writes())
            await ctrl.SendCommand(node,ep,command)
            new=writes()[before:]
            assert len(new)==1 and bytes.fromhex(new[0]['zcl'])[5:]==record(1,4,raw),new
            await both(ep,attrs.TargetPositionLiftPercent100ths,target)
            report(short,3,100-target//100)
            await both(ep,attrs.CurrentPositionLiftPercent100ths,target)
        # A successful move can leave the old position before reporting any
        # target. A subsequent target must not infer direction from that origin.
        report(short,3,20)
        await both(ep,attrs.CurrentPositionLiftPercent100ths,8000)
        await controllers[0].SendCommand(node,ep,cluster.Commands.UpOrOpen())
        report(short,2,50)
        await both(ep,attrs.TargetPositionLiftPercent100ths,5000)
        for ctrl in controllers:
            assert isinstance(await read(ctrl,ep,attrs.OperationalStatus),ValueDecodeFailure)
        # Malformed known DPs reject the whole batch, including its valid prefix.
        report(short,3,30)
        await both(ep,attrs.CurrentPositionLiftPercent100ths,7000)
        malformed=bytes([0x19,0x66,2,0,1])+record(3,2,80)+record(2,4,20)
        following=bytes([0x19,0x67,2,0,1])+record(2,2,60)
        (root/'reports').write_text(f'zcl {short} 61184 {malformed.hex()}\nzcl {short} 61184 {following.hex()}\n')
        await both(ep,attrs.TargetPositionLiftPercent100ths,4000)
        await both(ep,attrs.CurrentPositionLiftPercent100ths,7000)
        await both(ep,attrs.OperationalStatus,5)
        report(short,3,60)
        await both(ep,attrs.CurrentPositionLiftPercent100ths,4000)
        (root/'tuya-cover-target-only').touch()
        try:
            before=len(writes())
            await controllers[0].SendCommand(node,ep,cluster.Commands.GoToLiftPercentage(liftPercent100thsValue=6350))
            new=writes()[before:]
            assert len(new)==1 and bytes.fromhex(new[0]['zcl'])[5:]==record(2,2,36),new
            # Rounded to the motor's whole-percent resolution, still only a target.
            await both(ep,attrs.TargetPositionLiftPercent100ths,6400)
            await both(ep,attrs.CurrentPositionLiftPercent100ths,4000)
            report(short,3,36)
            await both(ep,attrs.CurrentPositionLiftPercent100ths,6400)
            await both(ep,attrs.OperationalStatus,0)
        finally:(root/'tuya-cover-target-only').unlink()
        before=len(writes())
        await controllers[1].SendCommand(node,ep,cluster.Commands.StopMotion())
        assert len(writes())==before+1
        assert bytes.fromhex(writes()[-1]['zcl'])[5:]==record(1,4,0 if short==94 else 1)
        # Acceptance alone is neither measured arrival nor proof of stopped motion.
        assert isinstance(await read(controllers[0],ep,attrs.OperationalStatus),ValueDecodeFailure)
        report(short,3,36)
        await both(ep,attrs.OperationalStatus,0)
        before=len(writes())
        result=await controllers[0].WriteAttribute(node,[(ep,attrs.Mode(2))])
        assert any(int(r.Status)!=0 for r in result),result
        assert len(writes())==before
        # The development interface operates this same motor. Acknowledging an
        # action must retire the standard view's old stationary tuple, too.
        config_ep=124 if short==94 else 125
        for field,value,expected in [(17,1,record(1,4,2)), (18,1,record(5,4,1))]:
            # Distinct position fences the new report rather than accidentally
            # accepting the previous cached Stopped value before it is handled.
            percent_open=field+36
            report(short,3,percent_open)
            await both(ep,attrs.CurrentPositionLiftPercent100ths,(100-percent_open)*100)
            await both(ep,attrs.OperationalStatus,0)
            before=len(writes())
            await controllers[0].SendCommand(node,config_ep,SetField(field,value))
            assert len(writes())==before+1
            assert bytes.fromhex(writes()[-1]['zcl'])[5:]==expected
            for ctrl in controllers:
                assert isinstance(await read(ctrl,ep,attrs.OperationalStatus),ValueDecodeFailure)
        # A DP3 received while the alias waits for confirmation is authoritative.
        await controllers[1].SendCommand(node,config_ep,SetField(15,73))
        await both(ep,attrs.CurrentPositionLiftPercent100ths,2700)
        await both(ep,attrs.OperationalStatus,0)
    # The physical motor can arrive even when its command ACK is lost. Failure
    # of the interaction must not erase that independently observed position.
    (root/'tuya-cover-drop-ack').touch()
    before=len(writes())
    try:
        try:await controllers[0].SendCommand(node,160,cluster.Commands.GoToLiftPercentage(liftPercent100thsValue=4100))
        except (InteractionModelError,TimeoutError):pass
        else:raise AssertionError('motor command without its ACK succeeded')
        assert len(writes())==before+1
        await both(160,attrs.CurrentPositionLiftPercent100ths,4100)
        await both(160,attrs.OperationalStatus,0)
    finally:(root/'tuya-cover-drop-ack').unlink(missing_ok=True)
    # A missing response on the custom action alias retires the standard state
    # as well; it cannot leave a separate cached Stopped tuple behind.
    (root/'tuya-drop-all').touch()
    before=len(writes())
    try:
        try:await controllers[1].SendCommand(node,124,SetField(17,1))
        except (InteractionModelError,TimeoutError):pass
        else:raise AssertionError('unconfirmed custom cover action succeeded')
        assert len(writes())==before+1
        for ctrl in controllers:
            assert isinstance(await read(ctrl,160,attrs.OperationalStatus),ValueDecodeFailure)
    finally:(root/'tuya-drop-all').unlink(missing_ok=True)
    # A refused or lost response never retries a motor action.
    for marker in ('tuya-reject','tuya-drop-all'):
        (root/marker).touch()
        before=len(writes())
        try:
            try:await controllers[0].SendCommand(node,160,cluster.Commands.UpOrOpen())
            except (InteractionModelError,TimeoutError):pass
            else:raise AssertionError('unconfirmed motor command succeeded')
            assert len(writes())==before+1
        finally:(root/marker).unlink(missing_ok=True)
    # A quiet motor does not acquire a fabricated stopped observation. Freshness
    # expires normally; neither a sleep nor a repeated target restores certainty.
    report(94,3,20)
    await both(160,attrs.CurrentPositionLiftPercent100ths,8000)
    report(94,2,80)
    await both(160,attrs.OperationalStatus,5)
    async with asyncio.timeout(6):
        while not isinstance(await read(controllers[0],160,attrs.OperationalStatus),ValueDecodeFailure):await asyncio.sleep(.1)
    await both(160,attrs.CurrentPositionLiftPercent100ths,NullValue)
    report(94,3,80)
    await both(160,attrs.CurrentPositionLiftPercent100ths,2000)
    await both(160,attrs.OperationalStatus,0)
    print(f'PASS {phase} Tuya covers: standard lift commands and reports on two fabrics; target/arrival separation; consumed motion origins; atomic malformed batches; cross-interface control and lost-ACK evidence; manufacturer enums; one mutation; no timed stop; expiry and recovery',flush=True)
