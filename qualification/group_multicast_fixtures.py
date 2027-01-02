"""Encrypted group commands from independent fabrics, beyond five endpoints/group."""
import asyncio
import json

ENDPOINTS = tuple(range(70, 78))
GROUP = 0x101


def install(state):
    from dimming_fixtures import lighting_evidence
    path = state / "bench.json"
    config = json.loads(path.read_text())
    for ep in ENDPOINTS:
        ieee = f"{0x1122334455660000 + ep:016x}"
        name = f"group-light-{ep}.jsonl"
        rows = [dict(event="target", ieee=ieee, short=ep, identity_source="announcement"),
                dict(event="active_endpoints", sequence=1, endpoints=[1]),
                dict(event="simple_descriptor", sequence=2, endpoint=1,
                     descriptor=dict(profile=260, device=0x100, version=0, servers=[3, 6], clients=[]))]
        rows += [row for row in lighting_evidence() if row.get("cluster") == 6]
        rows.append(dict(event="finished"))
        (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **row)) + "\n" for row in rows))
        config["sources"].append(dict(ieee=ieee, endpoint=1, matter_endpoint=ep,
                                      interview=name, kind="on_off_light", identify="light_output"))
    path.write_text(json.dumps(config))


async def verify(controllers, node, phase, root):
    from chip.clusters import Objects as C
    from chip.clusters.Types import NullValue
    groups, keys, access = C.Groups, C.GroupKeyManagement, C.AccessControl
    on = C.OnOff.Attributes.OnOff
    async def states():
        values = await controllers[0].ReadAttribute(node, [(ep, on) for ep in ENDPOINTS])
        return [values[ep][C.OnOff][on] for ep in ENDPOINTS]
    async def expect(wanted):
        async with asyncio.timeout(8):
            while await states() != wanted:
                await asyncio.sleep(.05)
    for index, ctrl in enumerate(controllers):
        ctrl.InitGroupTestingData()
        fabric = (await ctrl.ReadAttribute(node, [(0, C.OperationalCredentials.Attributes.CurrentFabricIndex)]))[0][C.OperationalCredentials][C.OperationalCredentials.Attributes.CurrentFabricIndex]
        # Public test vectors from Project CHIP TestGroupData.h (Apache-2.0),
        # matching InitGroupTestingData's group 0x101/keyset 0x1a1. Fabric-specific
        # key derivation must still isolate equal group IDs and epoch keys. A node
        # with Groupcast takes two epoch keys (Core 11.2.5.4): the later two.
        key = keys.Structs.GroupKeySetStruct(groupKeySetID=0x1a1, groupKeySecurityPolicy=0,
              epochKey0=bytes(range(0xb0, 0xc0)), epochStartTime0=1110001,
              epochKey1=bytes(range(0xc0, 0xd0)), epochStartTime1=1110002,
              epochKey2=NullValue, epochStartTime2=NullValue)
        await ctrl.SendCommand(node, 0, keys.Commands.KeySetWrite(key))
        mapping = (await ctrl.ReadAttribute(node, [(0, keys.Attributes.GroupKeyMap)]))[0][keys][keys.Attributes.GroupKeyMap]
        mapping = [row for row in mapping if row.groupId != GROUP]
        mapping.append(keys.Structs.GroupKeyMapStruct(groupId=GROUP, groupKeySetID=0x1a1, fabricIndex=fabric))
        result = await ctrl.WriteAttribute(node, [(0, keys.Attributes.GroupKeyMap(mapping))])
        assert all(int(row.Status) == 0 for row in result), result
        acl = (await ctrl.ReadAttribute(node, [(0, access.Attributes.Acl)]))[0][access][access.Attributes.Acl]
        acl = [row for row in acl if int(row.authMode) != 3]
        acl.append(access.Structs.AccessControlEntryStruct(privilege=3, authMode=3, subjects=[GROUP], targets=NullValue, fabricIndex=fabric))
        result = await ctrl.WriteAttribute(node, [(0, access.Attributes.Acl(acl))])
        assert all(int(row.Status) == 0 for row in result), result
        members = ENDPOINTS[:6] if index == 0 else ENDPOINTS[6:]
        for ep in members:
            response = await ctrl.SendCommand(node, ep, groups.Commands.AddGroup(GROUP, "multicast"))
            assert response.status == 0, response
        table = (await ctrl.ReadAttribute(node, [(0, keys.Attributes.GroupTable)]))[0][keys][keys.Attributes.GroupTable]
        actual = next(row.endpoints for row in table if row.groupId == GROUP)
        assert sorted(actual) == list(members), actual
    for ep in ENDPOINTS:
        await controllers[0].SendCommand(node, ep, C.OnOff.Commands.Off())
    await expect([False] * 8)
    controllers[0].SendGroupCommand(GROUP, C.OnOff.Commands.On())
    await expect([True] * 6 + [False] * 2)
    controllers[1].SendGroupCommand(GROUP, C.OnOff.Commands.On())
    await expect([True] * 8)
    await controllers[0].SendCommand(node, 70, groups.Commands.RemoveGroup(GROUP))
    controllers[0].SendGroupCommand(GROUP, C.OnOff.Commands.Off())
    await expect([True] + [False] * 5 + [True] * 2)
    controllers[1].SendGroupCommand(GROUP, C.OnOff.Commands.Off())
    await expect([True] + [False] * 7)
    # Leave identical persisted membership for the restart phase.
    await controllers[0].SendCommand(node, 70, groups.Commands.AddGroup(GROUP, "multicast"))
    print("PASS encrypted Matter multicast: six-member group, same group/key bytes on two fabrics, scoped removal and command isolation", flush=True)
