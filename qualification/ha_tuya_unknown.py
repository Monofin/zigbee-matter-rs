"""Qualify the installed HA consumer's limits for a legacy Tuya cover.

Start from a native commissioned snapshot, then explicitly vary the missing
mandatory motion attribute. These variants test HA discovery/entity behavior;
they do not emulate the Matter server's treatment of an attribute read error.
Run offline in the existing pinned HA image, just like ha_standard_trial.sh.
"""
import argparse
import asyncio
from copy import deepcopy
from datetime import UTC, datetime
import hashlib
import json
from pathlib import Path

from ha_standard_mappings import RecordingClient


async def verify(path, expected_version):
    from homeassistant.const import __version__
    from homeassistant.components.matter.discovery import async_discover_entities
    from matter_server.client.models.node import MatterNode
    from matter_server.common.const import SCHEMA_VERSION
    from matter_server.common.models import MatterNodeData

    assert __version__ == expected_version, (__version__, expected_version)
    capture = json.loads(path.read_text())
    original = capture["snapshots"][0]
    now = datetime.now(UTC)

    def node_for(attributes):
        return MatterNode(MatterNodeData(node_id=capture["node_id"],
            date_commissioned=now, last_interview=now,
            interview_version=SCHEMA_VERSION, available=True,
            is_bridge=True, attributes=attributes))

    def covers(node):
        endpoint = node.endpoints[160]
        return [info for info in async_discover_entities(endpoint, SCHEMA_VERSION)
                if info.entity_class.__name__ == "MatterCover"]

    node = node_for(original)
    found = covers(node)
    assert len(found) == 1, found
    entity = found[0].entity_class(RecordingClient(), node.endpoints[160], found[0])
    assert entity.current_cover_position == 20
    # The real snapshot has neither a fabricated Mode nor ConfigStatus, yet HA
    # does discover the cover once the mandatory motion report is available.
    assert "160/258/7" not in original and "160/258/23" not in original
    actual_capture = {"entity": type(entity).__name__, "position": entity.current_cover_position,
                      "mode_readback": False, "config_status_readback": False}

    absent = deepcopy(original)
    del absent["160/258/10"]
    assert covers(node_for(absent)) == []

    unknown = deepcopy(original)
    unknown["160/258/10"] = None
    unknown_node = node_for(unknown)
    info = covers(unknown_node)
    assert len(info) == 1
    unknown_entity = info[0].entity_class(RecordingClient(), unknown_node.endpoints[160], info[0])
    # The installed client substitutes the generated default of this
    # nonnullable attribute. None would therefore fabricate Stopped in HA.
    assert unknown_node.endpoints[160].get_attribute_value(0x102, 10) == 0
    assert unknown_entity.is_opening is False and unknown_entity.is_closing is False
    endpoint = node.endpoints[160]
    endpoint.set_attribute_value("160/258/11", 2000)
    endpoint.set_attribute_value("160/258/10", 5)
    entity._update_from_device()
    assert entity.is_opening
    endpoint.set_attribute_value("160/258/10", None)
    entity._update_from_device()
    assert entity.is_opening is False and entity.is_closing is False

    return dict(home_assistant_version=__version__, source=path.name,
        source_sha256=hashlib.sha256(path.read_bytes()).hexdigest(),
        actual_capture=actual_capture,
        derived_variants={"missing_operational_status":"no cover entity discovered",
                          "unknown_operational_status":"raw None becomes generated default 0 (Stopped), including after Opening"},
        conclusion="ACK-only motor controls do not establish usable HA motion state",
        not_verified=["live Matter server handling of read/subscription errors",
                      "HA frontend rendering", "Apple Home", "physical motor firmware"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("capture", type=Path)
    parser.add_argument("--expected-version", default="2026.11.3")
    args = parser.parse_args()
    print(json.dumps(asyncio.run(verify(args.capture, args.expected_version)), indent=2))
