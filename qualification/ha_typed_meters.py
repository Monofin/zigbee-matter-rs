"""Real HA Matter sensor discovery on native-controller metering snapshots.

Run in the same pinned, network-disabled HA image as ha_standard_mappings.py.
This checks the installed integration, not a recreated sensor conversion layer.
"""
import argparse
import asyncio
from datetime import UTC, datetime
import json
import os
from pathlib import Path


async def verify(path, expected_version):
    from homeassistant.const import (__version__, UnitOfPower, UnitOfReactivePower,
                                     UnitOfApparentPower, UnitOfElectricPotential,
                                     UnitOfElectricCurrent, UnitOfFrequency, UnitOfEnergy, UnitOfRatio)
    from homeassistant.components.matter.discovery import async_discover_entities
    from matter_server.common.const import SCHEMA_VERSION
    from matter_server.common.models import MatterNodeData
    from matter_server.client.models.node import MatterNode
    from ha_standard_mappings import RecordingClient

    assert __version__ == expected_version, (__version__, expected_version)
    captured = json.loads(path.read_text())
    now = datetime.now(UTC)
    def data(attributes):
        return MatterNodeData(node_id=captured["node_id"], date_commissioned=now,
            last_interview=now, interview_version=SCHEMA_VERSION,
            available=True, is_bridge=True, attributes=attributes)
    node = MatterNode(data(captured["snapshots"][0]))
    entities = {}
    descriptions = []
    for endpoint_id in sorted({int(path.split("/")[0]) for path in captured["expected"][0]}):
        endpoint = node.endpoints[endpoint_id]
        for info in async_discover_entities(endpoint, SCHEMA_VERSION):
            attribute = info.primary_attribute
            key = f"{endpoint_id}/{attribute.cluster_id}/{attribute.attribute_id}"
            if key not in captured["expected"][0]:
                continue
            assert key not in entities, key
            entity = info.entity_class(RecordingClient(), endpoint, info)
            entities[key] = entity
            descriptions.append(dict(path=key, platform=info.platform, key=entity.entity_description.key,
                                     unique_id=entity.unique_id, unit=entity.native_unit_of_measurement,
                                     state_class=entity.state_class))
    assert set(entities) == set(captured["expected"][0]), descriptions
    units = {4: UnitOfElectricPotential.MILLIVOLT, 5: UnitOfElectricCurrent.MILLIAMPERE, 8: UnitOfPower.MILLIWATT, 9: UnitOfReactivePower.MILLIVOLT_AMPERE_REACTIVE,
             10: UnitOfApparentPower.MILLIVOLT_AMPERE, 11: UnitOfElectricPotential.MILLIVOLT,
             12: UnitOfElectricCurrent.MILLIAMPERE, 14: UnitOfFrequency.MILLIHERTZ, 17: UnitOfRatio.PERCENTAGE}
    identities = {path: entity.unique_id for path, entity in entities.items()}
    for index, snapshot in enumerate(captured["snapshots"]):
        if index:
            node.update(data(snapshot))
            for entity in entities.values():
                entity._update_from_device()
        for key, entity in entities.items():
            _, cluster, attr = map(int, key.split("/"))
            wanted = captured["expected"][index][key]
            if cluster == 0x90 and attr == 17:
                wanted /= 100
            assert entity.native_value == wanted, (key, entity.native_value, wanted)
            expected_unit = units[attr] if cluster == 0x90 else UnitOfEnergy.MILLIWATT_HOUR
            assert entity.native_unit_of_measurement == expected_unit, (key, entity.native_unit_of_measurement)
            assert entity.state_class == ("measurement" if cluster == 0x90 else "total_increasing")
        assert {path: entity.unique_id for path, entity in entities.items()} == identities
    return dict(home_assistant_version=__version__, image_id=os.getenv("QUALIFICATION_IMAGE_ID"),
                source=path.name, entities=descriptions,
                verified=["every electrical quantity present in this capture", "independent endpoint identities and readings",
                          "native captured state updates", "units and state classes", "stable identities"],
                not_verified=["live HA Matter websocket transport", "HA frontend rendering", "Apple Home UI"])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("capture", type=Path)
    parser.add_argument("--expected-version", default="2026.11.3")
    args = parser.parse_args()
    print(json.dumps(asyncio.run(verify(args.capture, args.expected_version)), indent=2))


if __name__ == "__main__":
    main()
