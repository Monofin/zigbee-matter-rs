"""Export actual native-controller reads for an isolated HA consumer qualification."""
import asyncio
import dataclasses
import json
from tuya_fixtures import record


def json_value(value):
    from chip.clusters.Types import NullValue
    if value is NullValue:
        return None
    if dataclasses.is_dataclass(value):
        return {field.name: json_value(getattr(value, field.name)) for field in dataclasses.fields(value)}
    if isinstance(value, (list, tuple)):
        return [json_value(item) for item in value]
    if isinstance(value, dict):
        return {str(key): json_value(item) for key, item in value.items()}
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    raise TypeError(f"Unexpected captured value type {type(value).__name__}")


async def capture(controller, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Attribute import ValueDecodeFailure

    selected = {
        110: [C.TemperatureMeasurement, C.PowerSource],
        112: [C.OccupancySensing, C.BooleanStateConfiguration],
        102: [C.ElectricalPowerMeasurement],
        140: [C.ModeSelect],
        141: [C.ModeSelect],
        142: [C.ModeSelect],
        143: [C.ModeSelect],
        160: [C.WindowCovering],
        170: [C.OnOff,C.LevelControl,C.ColorControl],
        180: [C.WindowCovering],
        190: [C.Thermostat],
        191: [C.Thermostat],
        192: [C.Thermostat],
        193: [C.FanControl],
        520: [C.OccupancySensing],
        521: [C.OccupancySensing],
        522: [C.OccupancySensing],
    }
    paths = [(0, C.Descriptor), (0, C.BasicInformation), (1, C.Descriptor)]
    for ep, clusters in selected.items():
        paths.extend((ep, cluster) for cluster in [C.Descriptor, C.BridgedDeviceBasicInformation, *clusters])
    snapshots = []
    for changed in (False, True):
        records = {
            91: [record(5, 2, 21), record(9, 4, int(changed)), record(15, 2, 88 if not changed else 87)],
            92: [record(1, 4, 1), record(2, 2, 3 if not changed else 7), record(102, 2, 300 if not changed else 400)],
            90: [record(22, 2, 1234), record(23, 2, 2301 if not changed else 2299),
                 record(14, 4, 2 if not changed else 1), record(101, 1, int(changed)), record(16, 1, int(changed))],
            94: [record(3, 2, 20 if not changed else 80)],
        }
        report_lines=[
            f"zcl {short} 61184 {(bytes([0x19, 0x7b, 2, 0, 1]) + b''.join(items)).hex()}\n"
            for short, items in records.items()]
        from climate_fixtures import DEFAULTS, encode
        def zcl(items):
            return (bytes.fromhex("187c0a")+b"".join(attr.to_bytes(2,"little")+bytes([ty])+encode(ty,value)
                for attr,(ty,value) in items.items())).hex()
        for ep,mode in [(1,3),(2,1),(3,4)]:
            values=dict(DEFAULTS[ep]);values[0]=(0x29,2250 if changed else 2150);values[0x1c]=(0x30,mode)
            values[0x10]=(0x28,-10 if changed else -5)
            if 8 in values:values[8]=(0x20,60 if changed else 40)
            if 0x11 in values:values[0x11]=(0x29,(2450 if changed else 2350) if ep==1 else (2500 if changed else 2400))
            if 0x12 in values:values[0x12]=(0x29,2100 if changed else 2000)
            values[0x29]=(0x19,2 if changed and ep in (1,2) else 1 if ep in (2,3) else 2)
            report_lines.append(f"climate-report 27 {ep} 513 {zcl(values)}\n")
        # Real IAS occupied/restore payloads for the two reviewed profiles.
        # IKEA instead transmits a timed On command; the second captured clear
        # is the bridge's expiry of that radio-supplied hold, not an invented
        # occupancy-clear packet or an edit to captured Matter attributes.
        report_lines.extend([
            f"520 {36 if changed else 33} 1280 1\n",
            f"521 {0 if changed else 1} 1280 0\n",
            "zcl 522 6 " + ("11b1420005000000" if changed else "11b0420014000000") + "\n",
            f"climate-report 28 1 514 {zcl({0:(0x30,1 if changed else 3)})}\n",
            f"zcl 25 6 {zcl({0:(0x10,int(changed))})}\n",
            f"zcl 25 8 {zcl({0:(0x20,200 if changed else 128),1:(0x21,0)})}\n",
            f"zcl 25 768 {zcl({0:(0x20,64 if changed else 127),1:(0x20,200 if changed else 127),2:(0x21,0),3:(0x21,19661 if changed else 13107),4:(0x21,26214 if changed else 19661),7:(0x21,333 if changed else 250),8:(0x30,int(changed)),0x4001:(0x30,int(changed))})}\n",
            f"zcl 24 258 {zcl({7:(0x18,0x18 if changed else 0x19),8:(0x20,75 if changed else 25),9:(0x20,60 if changed else 40),23:(0x18,9 if changed else 8)})}\n",
            f"zcl 24 256 {zcl({2:(0x18,1)})}\n",
        ])
        (root/"reports").write_text("".join(report_lines))
        deadline = asyncio.get_running_loop().time() + 3
        while True:
            response = await controller.ReadAttribute(node, paths)
            expected = [
                (112, C.BooleanStateConfiguration, C.BooleanStateConfiguration.Attributes.CurrentSensitivityLevel, 7 if changed else 3),
                (112, C.OccupancySensing, C.OccupancySensing.Attributes.HoldTime, 40 if changed else 30),
                (110, C.PowerSource, C.PowerSource.Attributes.BatPercentRemaining, 174 if changed else 176),
                (102, C.ElectricalPowerMeasurement, C.ElectricalPowerMeasurement.Attributes.Voltage, 229900 if changed else 230100),
                (140, C.ModeSelect, C.ModeSelect.Attributes.CurrentMode, int(changed)),
                (141, C.ModeSelect, C.ModeSelect.Attributes.CurrentMode, 1 if changed else 2),
                (142, C.ModeSelect, C.ModeSelect.Attributes.CurrentMode, int(changed)),
                (143, C.ModeSelect, C.ModeSelect.Attributes.CurrentMode, int(changed)),
                (160, C.WindowCovering, C.WindowCovering.Attributes.CurrentPositionLiftPercent100ths, 2000 if changed else 8000),
                (160, C.WindowCovering, C.WindowCovering.Attributes.OperationalStatus, 0),
                (170,C.OnOff,C.OnOff.Attributes.OnOff,changed),
                (170,C.ColorControl,C.ColorControl.Attributes.ColorMode,int(changed)),
                (170,C.ColorControl,C.ColorControl.Attributes.CurrentHue,64 if changed else 127),
                (170,C.LevelControl,C.LevelControl.Attributes.CurrentLevel,200 if changed else 128),
                (180,C.WindowCovering,C.WindowCovering.Attributes.CurrentPositionLiftPercent100ths,7500 if changed else 2500),
                (180,C.WindowCovering,C.WindowCovering.Attributes.CurrentPositionTiltPercent100ths,6000 if changed else 4000),
                (180,C.WindowCovering,C.WindowCovering.Attributes.OperationalStatus,0),
                (180,C.WindowCovering,C.WindowCovering.Attributes.ConfigStatus,0x1C if changed else 0x19),
                (180,C.WindowCovering,C.WindowCovering.Attributes.Mode,9 if changed else 8),
                (190,C.Thermostat,C.Thermostat.Attributes.OccupiedCoolingSetpoint,2450 if changed else 2350),
                (191,C.Thermostat,C.Thermostat.Attributes.SystemMode,1),
                (191,C.Thermostat,C.Thermostat.Attributes.OccupiedHeatingSetpoint,2100 if changed else 2000),
                (191,C.Thermostat,C.Thermostat.Attributes.ThermostatRunningState,2 if changed else 1),
                (191,C.Thermostat,C.Thermostat.Attributes.LocalTemperatureCalibration,-10 if changed else -5),
                (192,C.Thermostat,C.Thermostat.Attributes.OccupiedHeatingSetpoint,2100 if changed else 2000),
                (193,C.FanControl,C.FanControl.Attributes.FanMode,1 if changed else 3),
                *((ep,C.OccupancySensing,C.OccupancySensing.Attributes.Occupancy,int(not changed))
                  for ep in (520,521,522)),
            ]
            differ = [(ep, attr, response[ep][cluster].get(attr), value)
                      for ep, cluster, attr, value in expected
                      if response[ep][cluster].get(attr) != value]
            if not differ:
                break
            if asyncio.get_running_loop().time() > deadline:
                raise AssertionError(f"reported values not served: {differ}")
            await asyncio.sleep(.025)
        attributes = {}
        for ep, clusters in response.items():
            for cluster, values in clusters.items():
                for attribute, value in values.items():
                    if isinstance(value, ValueDecodeFailure) or not hasattr(attribute, "attribute_id"):
                        continue
                    attributes[f"{ep}/{cluster.id}/{attribute.attribute_id}"] = json_value(value)
        snapshots.append(attributes)
    output = root / f"ha-standard-{phase}.json"
    from motion_fixtures import PROFILES
    motion_profiles = [dict(endpoint=ep, manufacturer=maker, model=model,
        clear_source="reported IAS restore" if ep in (520,521) else "expiry of radio-supplied timed On hold")
        for ep,maker,model,*_ in PROFILES if ep in (520,521,522)]
    output.write_text(json.dumps({"node_id": node, "snapshots": snapshots,
        "motion_profiles": motion_profiles}, indent=2))
    print(f"PASS {phase} HA consumer input: two actual standard-attribute snapshots exported", flush=True)
