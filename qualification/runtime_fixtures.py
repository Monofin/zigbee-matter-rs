"""Create an uncommissioned private instance with synthetic radios and reviewed capabilities."""
import json
from pathlib import Path
import secrets
import sys

import environment_fixtures
import battery_fixtures
import thermostat_fixtures
import fan_fixtures
import multigang_fixture
import air_fixtures
import meter_fixtures
import typed_meter_fixtures
import dc_meter_fixtures
import climate_fixtures
import color_fixtures
import combined_cover_fixtures
import cover_fixtures
import motion_fixtures
import detector_fixtures
import dimming_fixtures
import protocol_services
import tuya_fixtures
import configuration_fixtures
import mode_fixtures
import tuya_cover_fixtures
import radar_fixtures
import tuya_sensor_fixtures
import tuya_startup_fixtures
import group_multicast_fixtures
import scale_fixtures


def install(state):
    state.mkdir(mode=0o700)
    config = dict(port="/dev/zigbee", baud=115200, hardware_flow=False, max_children=64, tx_power_dbm=20, channel=20, pan=0x1234,
                  extended_pan=list(range(1, 9)), sensor_ieee="1122334455660001", endpoint=1,
                  instance_id=secrets.token_hex(16), matter_port=5540, discriminator=secrets.randbelow(4096),
                  freshness_seconds=4, endpoint_labels={"2": "Bench temperature", "520": "Bench movement"}, sources=[])
    while True:
        pin = secrets.randbelow(99999998) + 1
        if len(set(str(pin).zfill(8))) > 1 and pin not in (12345678, 87654321):
            config["passcode"] = pin
            break
    for ep, kind in enumerate(("humidity", "illuminance", "pressure", "flow"), 3):
        config["sources"].append(dict(ieee=config["sensor_ieee"], endpoint=1, matter_endpoint=ep, kind=kind))
    manifest = state / "bench.json"
    manifest.touch(mode=0o600, exist_ok=False)
    manifest.write_text(json.dumps(config))
    for fixture in (detector_fixtures, dimming_fixtures, cover_fixtures, air_fixtures, meter_fixtures):
        fixture.install(state)
    motion_fixtures.install(state)
    typed_meter_fixtures.install(state)
    dc_meter_fixtures.install(state)
    climate_fixtures.install(state)
    color_fixtures.install(state)
    combined_cover_fixtures.install(state)
    group_multicast_fixtures.install(state)
    multigang_fixture.install(state)
    fan_fixtures.install(state)
    thermostat_fixtures.install(state)
    battery_fixtures.install(state)
    environment_fixtures.install(state)
    protocol_services.install(state)
    tuya_fixtures.install(state)
    configuration_fixtures.install(state)
    mode_fixtures.install(state)
    tuya_cover_fixtures.install(state)
    radar_fixtures.install(state)
    tuya_sensor_fixtures.install(state)
    tuya_startup_fixtures.install(state)
    scale_fixtures.install(state)


if __name__ == "__main__":
    install(Path(sys.argv[1]))
