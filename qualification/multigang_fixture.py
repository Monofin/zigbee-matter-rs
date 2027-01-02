"""Address a second gang while two peer endpoints act as witnesses."""
import asyncio
import json

PEERS = {44: (44, 1), 45: (44, 2), 46: (46, 2)}


def install(state):
    manifest = state / "bench.json"
    config = json.loads(manifest.read_text())
    for short in (44, 46):
        ieee = f"{0x1122334455660000 + short:016x}"
        endpoints = [ep for owner, ep in PEERS.values() if owner == short]
        name = f"outlet-{short}.jsonl"
        records = [dict(event="target", ieee=ieee, short=short, identity_source="announcement"),
                   dict(event="active_endpoints", sequence=1, endpoints=endpoints)]
        for ep in endpoints:
            records.append(dict(event="simple_descriptor", sequence=2, endpoint=ep, descriptor=dict(
                profile=260, device=0x0051, version=0, servers=[6], clients=[])))
            records.append(dict(event="attribute", sequence=3, endpoint=ep, cluster=6, attribute=0,
                                result="value", data_type=0x10, bytes=[0]))
        records.append(dict(event="finished"))
        (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r))+"\n" for r in records))
        for matter_ep, (owner, ep) in PEERS.items():
            if owner == short:
                config["sources"].append(dict(kind="outlet", ieee=ieee, endpoint=ep, matter_endpoint=matter_ep, interview=name))
    manifest.write_text(json.dumps(config))


async def verify(controllers, node, root):
    from chip.clusters import Objects as C
    attr = C.OnOff.Attributes.OnOff

    async def check(expected):
        for controller in controllers:
            async with asyncio.timeout(3):
                while True:
                    values = await controller.ReadAttribute(node, [(ep,attr) for ep in PEERS])
                    if all(values[ep][C.OnOff][attr] is state for ep,state in expected.items()):
                        break
                    await asyncio.sleep(.05)

    # These three come from two physical address pairs and the same cluster.
    await controllers[0].SendCommand(node,45,C.OnOff.Commands.On())
    fifo = root / "reports"
    for ep, (short, zigbee_ep) in PEERS.items():
        fifo.write_text(f"zcl-ep {short} {zigbee_ep} 6 18010a00001001\n")
    await check(dict.fromkeys(PEERS,True))
    ledger = root / "unicast.jsonl"
    start = ledger.stat().st_size
    await controllers[1].SendCommand(node,45,C.OnOff.Commands.Off())
    await check({44:True,45:False,46:True})
    with ledger.open("rb") as stream:
        stream.seek(start)
        rows = [json.loads(line) for line in stream]
    mutations = [(r["short"],r["endpoint"],r["cluster"],zcl[2]) for r in rows
                 if (zcl:=bytes.fromhex(r["zcl"]))[0]&3 == 1 or zcl[2] == 2]
    assert mutations == [(44,2,6,0)], mutations
    print("PASS second gang: exactly one physical mutation to the intended short address and endpoint; both peer states preserved on two fabrics",flush=True)
