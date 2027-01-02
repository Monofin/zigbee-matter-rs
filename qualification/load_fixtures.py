"""Two controller fabrics control eight independent endpoints in one burst."""
import asyncio
from collections import Counter
import json
import time


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.interaction_model import InteractionModelError, Status

    endpoints = range(70, 78)
    ledger = root / "unicast.jsonl"
    positions = []
    for command, expected, opcode in [(C.OnOff.Commands.Off, False, 0), (C.OnOff.Commands.On, True, 1)]:
        initial = ledger.stat().st_size
        start = time.monotonic()

        async def send(i, endpoint):
            try:
                await controllers[i % len(controllers)].SendCommand(node, endpoint, command())
                return endpoint
            except InteractionModelError as error:
                # Explicit backpressure is permitted; an uncertain timeout is a failure here.
                if error.status != Status.Busy:
                    raise
                return None

        async with asyncio.timeout(15):
            results = await asyncio.gather(*(send(i, ep) for i, ep in enumerate(endpoints)))
        accepted = [ep for ep in results if ep is not None]
        assert accepted, "the bridge made no progress under concurrent load"
        positions.append((len(accepted), round(time.monotonic() - start, 3)))
        with ledger.open("rb") as stream:
            stream.seek(initial)
            mutations = Counter()
            for line in stream:
                row = json.loads(line)
                frame = bytes.fromhex(row["zcl"])
                if row["cluster"] == 6 and row["short"] in endpoints and frame[0] & 3 == 1:
                    assert frame[2] == opcode, (row["short"], frame[2])
                    mutations[row["short"]] += 1
        assert mutations == Counter(accepted), (mutations, accepted)
        # The commands are answered; the lights' own reports follow.
        for ctrl in controllers:
            async with asyncio.timeout(5):
                while True:
                    records = await ctrl.ReadAttribute(node, [(ep, C.OnOff.Attributes.OnOff) for ep in accepted])
                    if all(records[ep][C.OnOff][C.OnOff.Attributes.OnOff] is expected for ep in accepted):
                        break
                    await asyncio.sleep(.05)
    print(f"PASS {phase} concurrent commands on two fabrics: accepted counts and seconds {positions}; one wire mutation per success", flush=True)
