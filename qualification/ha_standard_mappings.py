"""Run real HA Matter discovery/entities on captured native-controller attributes.

Run inside the pinned Home Assistant image with networking disabled. Only the
Matter client's transport boundary is replaced: discovery, node parsing, entity
state updates and command conversion are the installed integration's real code.
This is not a websocket, full HA startup, or Apple Home UI qualification.
"""
import argparse
import asyncio
from copy import deepcopy
import dataclasses
from datetime import UTC, datetime
import json
import math
import os
from pathlib import Path


class RecordingClient:
    def __init__(self):
        from matter_server.common.const import SCHEMA_VERSION
        from matter_server.common.models import ServerInfoMessage
        self.server_info = ServerInfoMessage(
            fabric_id=1, compressed_fabric_id=1,
            schema_version=SCHEMA_VERSION, min_supported_schema_version=SCHEMA_VERSION,
            sdk_version="isolated consumer qualification",
            wifi_credentials_set=False, thread_credentials_set=False, bluetooth_enabled=False)
        self.calls = []
        self.fail_next_write = False

    async def write_attribute(self, *, node_id, attribute_path, value):
        if self.fail_next_write:
            self.fail_next_write=False
            raise RuntimeError("isolated rejected write")
        self.calls.append({"operation": "write", "node": node_id, "path": attribute_path, "value": value})

    async def send_device_command(self, *, node_id, endpoint_id, command, **kwargs):
        self.calls.append({"operation": "command", "node": node_id, "endpoint": endpoint_id,
            "cluster": command.cluster_id, "command": command.command_id,
            "payload": dataclasses.asdict(command), "options": kwargs})


async def verify(path, expected_version):
    from homeassistant.const import __version__
    from homeassistant.components.matter.discovery import async_discover_entities
    from matter_server.common.const import SCHEMA_VERSION
    from matter_server.common.models import MatterNodeData
    from matter_server.client.models.node import MatterNode

    assert __version__ == expected_version, (__version__, expected_version)
    captured = json.loads(path.read_text())
    assert len(captured["snapshots"]) == 2
    now = datetime.now(UTC)
    def data(attributes):
        return MatterNodeData(node_id=captured["node_id"], date_commissioned=now,
            last_interview=now, interview_version=SCHEMA_VERSION,
            available=True, is_bridge=True, attributes=attributes)
    node = MatterNode(data(captured["snapshots"][0]))
    client = RecordingClient()
    entities = {}
    descriptions = []
    for endpoint in node.endpoints.values():
        for info in async_discover_entities(endpoint, SCHEMA_VERSION):
            entity = info.entity_class(client, endpoint, info)
            attribute = info.primary_attribute
            key = (endpoint.endpoint_id, attribute.cluster_id, attribute.attribute_id)
            if key in entities:
                # HA deliberately exposes local temperature both as a climate
                # input and as a measurement sensor (allow_multi schemas).
                key=(*key,type(entity).__name__)
            assert key not in entities,key
            entities[key] = entity
            descriptions.append({"path": "/".join(map(str, key[:3])), "platform": info.platform,
                "class": type(entity).__name__, "key": entity.entity_description.key,
                "unique_id": entity.unique_id})

    units = entities[140, 0x50, 3]
    startup = entities[141, 0x50, 3]
    lock = entities[142, 0x50, 3]
    sensitivity = entities[112, 0x80, 0]
    hold = entities[112, 0x406, 3]
    battery = entities[110, 0x2f, 12]
    voltage = entities[102, 0x90, 4]
    backlight = entities[143, 0x50, 3]
    cover = entities[160, 0x102, 10]
    from homeassistant.components.binary_sensor import BinarySensorDeviceClass
    from homeassistant.components.matter.binary_sensor import MatterBinarySensor
    motion = {ep: entities[ep,0x406,0] for ep in (520,521,522)}
    for ep, sensor in motion.items():
        assert type(sensor) is MatterBinarySensor, (ep,type(sensor).__name__)
        assert sensor.device_class == BinarySensorDeviceClass.OCCUPANCY
        assert sensor.is_on is True, (ep,sensor.is_on)
    assert {(row["endpoint"],row["manufacturer"],row["model"]) for row in captured["motion_profiles"]} == {
        (520,"TUYATEC-b5g40alm","RH3040"),
        (521,"_TZ3000_otvn3lne","TS0202"),
        (522,"IKEA of Sweden","TRADFRI motion sensor"),
    }
    def entity_for(endpoint, class_name):
        matches=[entity for (ep,*_),entity in entities.items() if ep==endpoint and type(entity).__name__==class_name]
        assert len(matches)==1,(endpoint,class_name,[type(e).__name__ for e in matches])
        return matches[0]
    cool=entity_for(190,"MatterClimate");dual=entity_for(191,"MatterClimate");heat=entity_for(192,"MatterClimate")
    colour=entity_for(170,"MatterLight");combined=entity_for(180,"MatterCover");fan=entity_for(193,"MatterFan")
    calibration=entities[191,0x201,0x10];demand=entities[191,0x201,8]
    cover_problem=entities[180,0x102,7];reverse=entities[180,0x102,23]
    assert type(cover_problem) is MatterBinarySensor
    assert cover_problem.device_class == BinarySensorDeviceClass.PROBLEM
    assert cover_problem.is_on is False
    from homeassistant.components.matter.switch import MatterBitmapSwitch
    assert type(reverse) is MatterBitmapSwitch and reverse.is_on is False
    assert calibration.native_value==-0.5 and calibration.native_step==0.1
    assert demand.native_value==40 and demand.native_unit_of_measurement=="%"
    from homeassistant.components.climate import HVACMode, HVACAction
    from homeassistant.components.light import ColorMode
    from homeassistant.components.cover import CoverEntityFeature
    assert cool.hvac_modes==[HVACMode.OFF,HVACMode.COOL] and cool.hvac_mode==HVACMode.COOL
    assert cool.native_target_temperature==23.5 and cool.native_current_temperature==21.5
    assert dual.hvac_modes==[HVACMode.OFF,HVACMode.HEAT,HVACMode.COOL,HVACMode.HEAT_COOL]
    assert dual.hvac_mode==HVACMode.HEAT_COOL and dual.hvac_action==HVACAction.HEATING
    assert (dual.native_target_temperature_low,dual.native_target_temperature_high)==(20,24)
    assert heat.hvac_modes==[HVACMode.OFF,HVACMode.HEAT] and heat.native_target_temperature==20
    assert colour.supported_color_modes=={ColorMode.HS,ColorMode.XY,ColorMode.COLOR_TEMP}
    assert colour.color_mode==ColorMode.HS and colour.hs_color==(180,50)
    assert colour.is_on is False
    assert (combined.current_cover_position,combined.current_cover_tilt_position)==(75,60)
    assert combined.supported_features & CoverEntityFeature.SET_POSITION
    assert combined.supported_features & CoverEntityFeature.SET_TILT_POSITION
    assert fan.preset_modes==["low","medium","high","auto"] and fan.preset_mode=="high"
    assert fan.percentage==100
    assert units.options == ["celsius", "fahrenheit"] and units.current_option == "celsius"
    assert units.name == "Display temperature unit"
    assert startup.options == ["off", "on", "previous"] and startup.current_option == "previous"
    assert lock.options == ["UNLOCK", "LOCK"] and lock.current_option == "UNLOCK"
    assert sensitivity.native_value == 4
    assert (sensitivity.native_min_value, sensitivity.native_max_value) == (1, 10)
    assert hold.native_value == 30 and hold.native_unit_of_measurement == "s"
    assert battery.native_value == 88 and battery.native_unit_of_measurement == "%"
    assert voltage.native_value == 230100 and voltage.native_unit_of_measurement == "mV"
    assert backlight.options == ["OFF", "ON"] and backlight.current_option == "OFF"
    assert cover.current_cover_position == 20 and not cover.is_opening and not cover.is_closing

    # Invoke the real entity methods. The client boundary captures precisely what
    # HA would send; it does not implement the conversions being tested.
    await units.async_select_option("fahrenheit")
    await startup.async_select_option("previous")
    await lock.async_select_option("LOCK")
    await sensitivity.async_set_native_value(10)
    await hold.async_set_native_value(90)
    await backlight.async_select_option("ON")
    await cover.async_open_cover()
    await cover.async_set_cover_position(position=65)
    await cover.async_stop_cover()
    calls = client.calls
    assert len(calls) == 9, calls
    assert [(c["endpoint"], c["cluster"], c["command"], c["payload"]["newMode"])
            for c in calls[:3]] == [(140, 0x50, 0, 1), (141, 0x50, 0, 2), (142, 0x50, 0, 1)], calls
    assert calls[3]["path"] == "112/128/0" and calls[3]["value"] == 9, calls
    assert calls[4]["path"] == "112/1030/3" and calls[4]["value"] == 90, calls
    assert (calls[5]["endpoint"], calls[5]["cluster"], calls[5]["command"]) == (143, 0x50, 0), calls
    assert calls[5]["payload"]["newMode"] == 1
    assert [(c["endpoint"],c["cluster"],c["command"]) for c in calls[6:]] == [(160,0x102,0),(160,0x102,5),(160,0x102,2)], calls
    assert calls[7]["payload"]["liftPercent100thsValue"] == 3500, calls
    # No optimistic state: dispatching the command alone did not change the entity.
    assert units.current_option == "celsius" and backlight.current_option == "OFF"
    assert cover.current_cover_position == 20
    # Climate, full colour, both cover axes and Auto fan use the installed HA
    # entity methods, not locally reimplemented unit/command conversions.
    start=len(client.calls)
    await cool.async_set_temperature(temperature=22.5)
    await dual.async_set_temperature(target_temp_low=19,target_temp_high=25)
    await dual.async_set_hvac_mode(HVACMode.HEAT)
    assert dual.hvac_mode==HVACMode.HEAT  # HA intentionally caches a successful mode write.
    client.fail_next_write=True
    try:
        await dual.async_set_hvac_mode(HVACMode.OFF)
        raise AssertionError("rejected climate mode write appeared successful")
    except RuntimeError as error:
        assert str(error)=="isolated rejected write"
    assert dual.hvac_mode==HVACMode.HEAT
    await colour.async_turn_on(hs_color=(180,50),brightness=128,transition=1.2)
    await colour.async_turn_on(xy_color=(.2,.4),transition=.5)
    await colour.async_turn_on(color_temp_kelvin=5000)
    await combined.async_set_cover_position(position=65)
    await combined.async_set_cover_tilt_position(tilt_position=30)
    await combined.async_stop_cover()
    await fan.async_set_preset_mode("auto")
    await fan.async_set_percentage(75)
    await calibration.async_set_native_value(-1.2)
    additional=client.calls[start:]
    assert [(c["path"],c["value"]) for c in additional[:4]]==[
        ("190/513/17",2250),("191/513/18",1900),("191/513/17",2500),("191/513/28",4)],additional
    assert [(c["endpoint"],c["cluster"],c["command"]) for c in additional[4:10]]==[
        (170,0x300,6),(170,8,4),(170,0x300,7),(170,6,1),(170,0x300,10),(170,6,1)],additional
    assert additional[4]["payload"]==dict(hue=127,saturation=127,transitionTime=12,optionsMask=1,optionsOverride=1)
    assert additional[5]["payload"]["level"]==128
    assert additional[6]["payload"]["colorX"]==13107 and additional[6]["payload"]["colorY"]==26214
    assert additional[8]["payload"]["colorTemperatureMireds"]==200
    assert [(c["endpoint"],c["cluster"],c["command"]) for c in additional[10:13]]==[(180,0x102,5),(180,0x102,8),(180,0x102,2)],additional
    assert additional[10]["payload"]["liftPercent100thsValue"]==3500
    assert additional[11]["payload"]["tiltPercent100thsValue"]==7000
    assert [(c["path"],c["value"]) for c in additional[13:]]==[("193/514/0",5),("193/514/2",75),("191/513/16",-12)]
    assert colour.is_on is False and combined.current_cover_position==75 and fan.preset_mode=="high"
    assert cool.native_target_temperature==23.5
    before_direction=len(client.calls)
    await reverse.async_turn_on()
    await reverse.async_turn_off()
    assert [(call["path"],call["value"]) for call in client.calls[before_direction:]] == [
        ("180/258/23",9),("180/258/23",8)]  # preserve the LED-mode bit
    assert reverse.is_on is False and cover_problem.is_on is False
    old_ids = {path: entity.unique_id for path, entity in entities.items()}
    node.update(data(captured["snapshots"][1]))
    for entity in entities.values():
        entity._update_from_device()
    assert units.current_option == "fahrenheit" and startup.current_option == "on"
    assert lock.current_option == "LOCK" and backlight.current_option == "ON"
    assert sensitivity.native_value == 8 and hold.native_value == 40
    assert battery.native_value == 87 and voltage.native_value == 229900
    assert cover.current_cover_position == 80 and not cover.is_opening and not cover.is_closing
    assert cool.native_target_temperature==24.5 and cool.native_current_temperature==22.5
    assert dual.hvac_mode==HVACMode.HEAT_COOL and dual.hvac_action==HVACAction.COOLING
    assert (dual.native_target_temperature_low,dual.native_target_temperature_high)==(21,25)
    assert heat.native_target_temperature==21
    assert calibration.native_value==-1 and demand.native_value==60
    assert colour.is_on is True and colour.color_mode==ColorMode.XY
    assert math.isclose(colour.xy_color[0],.3,abs_tol=0.001) and math.isclose(colour.xy_color[1],.4,abs_tol=0.001)
    assert (combined.current_cover_position,combined.current_cover_tilt_position)==(25,40)
    assert fan.preset_mode=="low" and fan.percentage==33
    assert reverse.is_on is True and cover_problem.is_on is True
    for ep, sensor in motion.items():
        assert sensor.is_on is False, (ep,sensor.is_on)
    assert {path: entity.unique_id for path, entity in entities.items()} == old_ids

    # These are explicitly derived capability variants, not additional native
    # captures. They isolate whether this HA version discovers the Core-permitted
    # DimmableLight + optional ColorControl shape used for sparse Zigbee lights.
    sparse_results=[]
    globals_={0xfff8,0xfff9,0xfffb,0xfffc,0xfffd}
    common={2,8,15,16,0x4001,0x400a}|globals_
    for name,feature,mode,allowed,commands,wanted in [
        ("hs_only",1,0,common|{0,1},set(range(7))|{0x47},ColorMode.HS),
        ("xy_only",8,1,common|{3,4},{7,8,9,0x47},ColorMode.XY),
    ]:
        attributes=deepcopy(captured["snapshots"][0])
        descriptors=attributes["170/29/0"]
        for descriptor in descriptors:
            if descriptor["deviceType"]!=0x13:
                descriptor.update(deviceType=0x101,revision=4)
        for key in list(attributes):
            if key.startswith("170/768/") and int(key.rsplit("/",1)[1]) not in allowed:
                del attributes[key]
        attributes["170/768/65532"]=feature
        attributes["170/768/16394"]=feature
        attributes["170/768/8"]=mode
        attributes["170/768/16385"]=mode
        attributes["170/768/65531"]=[a for a in attributes["170/768/65531"] if a in allowed]
        attributes["170/768/65529"]=[c for c in attributes["170/768/65529"] if c in commands]
        variant=MatterNode(data(attributes));endpoint=variant.endpoints[170];transport=RecordingClient()
        found=[info.entity_class(transport,endpoint,info) for info in async_discover_entities(endpoint,SCHEMA_VERSION)
               if info.entity_class.__name__=="MatterLight"]
        assert len(found)==1,(name,found)
        light=found[0]
        assert light.supported_color_modes=={wanted} and light.color_mode==wanted,(name,light.supported_color_modes,light.color_mode)
        if name=="hs_only":
            assert light.hs_color==(180,50)
            await light.async_turn_on(hs_color=(180,50),transition=.5)
            assert transport.calls[0]["command"]==6 and transport.calls[0]["payload"]["hue"]==127
        else:
            assert math.isclose(light.xy_color[0],.2,abs_tol=.001) and math.isclose(light.xy_color[1],.3,abs_tol=.001)
            await light.async_turn_on(xy_color=(.2,.4),transition=.5)
            assert transport.calls[0]["command"]==7 and transport.calls[0]["payload"]["colorX"]==13107
        sparse_results.append({"variant":name,"device_type":0x101,"feature_map":feature,
            "entity":type(light).__name__,"controls":transport.calls,
            "evidence":"derived from native captured values; descriptor and capability subset varied for actual HA discovery"})

    # This installed HA version ignores the actual HoldTimeLimits for its number
    # entity. Record the consequence rather than hiding the consumer limitation.
    limits = node.endpoints[112].get_attribute_value(0x406, 4)
    limitation = {"hold_time_ha_range": [hold.native_min_value, hold.native_max_value],
        "hold_time_device_range": [limits.holdTimeMin, limits.holdTimeMax],
        "consequence": "HA can offer values above the device limit; the bridge must reject them"}
    return {"home_assistant_version": __version__, "image_id": os.getenv("QUALIFICATION_IMAGE_ID"), "source": path.name,
        "entities": descriptions, "control_calls": calls,
        "motion_profiles": [dict(**row,entity=type(motion[row["endpoint"]]).__name__,
            device_class=motion[row["endpoint"]].device_class,states=[True,False],
            unique_id=motion[row["endpoint"]].unique_id) for row in captured["motion_profiles"]], "derived_descriptor_variants":sparse_results,"consumer_limitations": [limitation,
            {"thermostat_ui_limits":"HA uses absolute bounds instead of adjustable user bounds; bridge validates the latter",
             "temperature_ui_entity_paths":[item["path"] for item in descriptions if item["path"].startswith(("190/","191/","192/"))]},
            {"thermostat_mode_state":"HA updates its local SystemMode after successful write RPC; a rejected RPC leaves it unchanged"},
            {"optional_thermostat_controls":"HA exposes temperature calibration as a configuration number and heating demand as a diagnostic sensor; no unoccupied-setpoint controls or cooling-demand entity are provided",
             "calibration_ha_range":[calibration.native_min_value,calibration.native_max_value],
             "zigbee_calibration_range":[-2.5,2.5],
             "calibration_constraint":"HA's newer Matter range is wider; the bridge clamps to the supported Zigbee offset and confirms it, as Matter requires"}],
        "verified": ["real discovery and entity construction", "captured state updates",
            "standard command/write conversion", "stable identities", "confirmed state updates and HA climate mode cache behavior", "cooling and heat/cool climate entities", "full colour and combined cover axes", "Auto fan preset and percentage controls", "RH3040 and TS0202 IAS occupied/restore and IKEA timed occupancy in actual HA binary sensors", "cover operational diagnostic and reverse-direction switch with unrelated mode bits preserved"],
        "not_verified": ["live HA Matter websocket transport", "HA frontend rendering", "Apple Home UI"]}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("capture", type=Path)
    parser.add_argument("--expected-version", default="2026.11.3")
    args = parser.parse_args()
    result = asyncio.run(verify(args.capture, args.expected_version))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
