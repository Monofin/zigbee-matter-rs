"""Offline recommendations. Inputs are static declarations, never live command permissions."""
from collections import defaultdict
from hashlib import sha256
from pathlib import Path
import ast
import re
import subprocess

IDL_SHA256 = "f7b9a8be07f6b9e6280b42a279dd57275919e2dd443734536a5c7248c805e0e9"
IDL_REV = "caeeff5835ed31af12b36da3146ac55c751535c8"

class MatterPaths:
    """Resolve names in the same CSA IDL that the pinned Rust code generator consumes."""
    def __init__(self, path):
        data = Path(path).read_bytes()
        if sha256(data).hexdigest() != IDL_SHA256:
            raise ValueError("Matter IDL differs from pinned rs-matter input")
        text = re.sub(r"/\*[\s\S]*?\*/|//[^\n]*", "", data.decode())
        self.paths = {}
        for cluster, number, body in re.findall(r"^(?:\w+ )*cluster (\w+) = (\d+) \{([\s\S]*?)^\}", text, re.M):
            self.paths[cluster] = {"cluster_id": int(number)}
            for member, pattern in {
                "attribute": r"^[^\n]*\battribute\b[^\n]*?\b(\w+)(?:\[\])? = (\d+)\s*;",
                "command": r"^[^\n]*\bcommand\b[^\n]*?\b(\w+)\(\w*\):\s*\w+ = (\d+)\s*;",
                "event": r"^[^\n]*\bevent\b[^\n]*?\b(\w+) = (\d+)\s*\{",
            }.items():
                for match in re.finditer(pattern, body, re.M):
                    name,ident=match.groups()
                    address={"cluster_id": int(number), member + "_id": int(ident)}
                    if member=="attribute":
                        address["writable"]="readonly" not in match.group(0).split("attribute",1)[0].split()
                    self.paths[cluster + "." + name] = address


def outcome(status, reason, paths="", role=None):
    result = {"status": status, "reason": reason}
    if paths:
        result["paths"] = paths.split()
    if role:
        result["role"] = role
    return result


# Units here are source units. A candidate does not assert that its encoding is
# wire-compatible: e.g. Matter energy uses a structured value in mWh.
QUANTITIES = [
    ("temperature", "°C ℃ °F", "TemperatureMeasurement.measuredValue"),
    ("humidity", "%", "RelativeHumidityMeasurement.measuredValue"),
    ("illuminance", "lx lux Lx", "IlluminanceMeasurement.measuredValue"),
    ("pressure", "hPa kPa", "PressureMeasurement.measuredValue"),
    ("power active_power", "W kW", "ElectricalPowerMeasurement.activePower"),
    ("apparent_power", "VA", "ElectricalPowerMeasurement.apparentPower"),
    ("reactive_power", "VAR VAr var", "ElectricalPowerMeasurement.reactivePower"),
    ("current", "A mA", "ElectricalPowerMeasurement.activeCurrent"),
    ("ac_frequency frequency", "Hz", "ElectricalPowerMeasurement.frequency"),
    ("energy consumed_energy", "Wh kWh", "ElectricalEnergyMeasurement.cumulativeEnergyImported"),
    ("produced_energy energy_produced", "Wh kWh", "ElectricalEnergyMeasurement.cumulativeEnergyExported"),
    ("co2", "ppm", "CarbonDioxideConcentrationMeasurement.measuredValue"),
    ("carbon_monoxide", "ppm", "CarbonMonoxideConcentrationMeasurement.measuredValue"),
    ("pm25 pm2_5", "µg/m³ μg/m³", "Pm25ConcentrationMeasurement.measuredValue"),
    ("pm10", "µg/m³ μg/m³", "Pm10ConcentrationMeasurement.measuredValue"),
    ("pm1", "µg/m³ μg/m³", "Pm1ConcentrationMeasurement.measuredValue"),
    ("formaldehyde", "ppm ppb µg/m³ mg/m³", "FormaldehydeConcentrationMeasurement.measuredValue"),
    ("voc", "ppb ppm µg/m³", "TotalVolatileOrganicCompoundsConcentrationMeasurement.measuredValue"),
    ("soil_moisture", "%", "SoilMeasurement.soilMoistureMeasuredValue"),
    ("battery", "%", "PowerSource.batPercentRemaining"),
]
NUMERIC = {(p, u): path for props, units, path in QUANTITIES for p in props.split() for u in units.split()}
BINARY = {"contact": "BooleanState.stateValue", "water_leak": "BooleanState.stateValue",
          "occupancy": "OccupancySensing.occupancy", "presence": "OccupancySensing.occupancy",
          "smoke": "SmokeCoAlarm.smokeState", "carbon_monoxide": "SmokeCoAlarm.COState",
          "battery_low": "PowerSource.batChargeLevel"}
PARENTS = {"light":"OnOff","switch":"OnOff","cover":"WindowCovering","climate":"Thermostat","fan":"FanControl","lock":"DoorLock"}
CHILDREN = {
    "light": {"state": "OnOff.onOff", "brightness": "LevelControl.currentLevel",
              "color_temp": "ColorControl.colorTemperatureMireds", "color_temp_startup": "ColorControl.startUpColorTemperatureMireds",
              "x": "ColorControl.currentX", "y": "ColorControl.currentY", "hue": "ColorControl.currentHue",
              "saturation": "ColorControl.currentSaturation"},
    "switch": {"state": "OnOff.onOff"},
    "lock": {"state":"DoorLock.lockState","lock_state":"DoorLock.lockState"},
    "cover": {"position":"WindowCovering.currentPositionLiftPercent100ths","tilt":"WindowCovering.currentPositionTiltPercent100ths"},
    "fan": {"fan_mode":"FanControl.fanMode", "speed":"FanControl.speedCurrent"},
    "climate": {"local_temperature":"Thermostat.localTemperature","system_mode":"Thermostat.systemMode",
                "running_state":"Thermostat.thermostatRunningState","occupied_heating_setpoint":"Thermostat.occupiedHeatingSetpoint",
                "occupied_cooling_setpoint":"Thermostat.occupiedCoolingSetpoint","unoccupied_heating_setpoint":"Thermostat.unoccupiedHeatingSetpoint",
                "unoccupied_cooling_setpoint":"Thermostat.unoccupiedCoolingSetpoint","local_temperature_calibration":"Thermostat.localTemperatureCalibration",
                "pi_heating_demand":"Thermostat.PIHeatingDemand", "min_heat_setpoint_limit":"Thermostat.minHeatSetpointLimit",
                "max_heat_setpoint_limit":"Thermostat.maxHeatSetpointLimit"},
}
COMMANDS = {"OnOff.onOff":"OnOff.On OnOff.Off","LevelControl.currentLevel":"LevelControl.MoveToLevel",
    "ColorControl.colorTemperatureMireds":"ColorControl.MoveToColorTemperature",
    "ColorControl.currentX":"ColorControl.MoveToColor","ColorControl.currentY":"ColorControl.MoveToColor",
    "ColorControl.currentHue":"ColorControl.MoveToHue","ColorControl.currentSaturation":"ColorControl.MoveToSaturation",
    "DoorLock.lockState":"DoorLock.LockDoor DoorLock.UnlockDoor",
    "WindowCovering.currentPositionLiftPercent100ths":"WindowCovering.GoToLiftPercentage",
    "WindowCovering.currentPositionTiltPercent100ths":"WindowCovering.GoToTiltPercentage",
    "FanControl.speedCurrent":"FanControl.speedSetting"}
GESTURES = {"single":"Switch.MultiPressComplete","double":"Switch.MultiPressComplete","triple":"Switch.MultiPressComplete",
            "hold":"Switch.LongPress"}
SETTINGS = {"operation_mode","child_lock","indicator_mode","backlight_mode","sensitivity","switch_type",
            "do_not_disturb","calibration","temperature_calibration","humidity_calibration","power_outage_memory"}
CLUSTERS = {
    0x0001:"PowerSource", 0x0003:"Identify", 0x0004:"Groups", 0x0005:"ScenesManagement",
    0x0006:"OnOff",0x0008:"LevelControl",0x0101:"DoorLock",0x0102:"WindowCovering",
    0x0200:"PumpConfigurationAndControl",0x0201:"Thermostat",0x0202:"FanControl",
    0x0204:"ThermostatUserInterfaceConfiguration",0x0300:"ColorControl",
    0x0400:"IlluminanceMeasurement",0x0402:"TemperatureMeasurement",0x0403:"PressureMeasurement",
    0x0404:"FlowMeasurement",0x0405:"RelativeHumidityMeasurement",0x0406:"OccupancySensing",
    0x0408:"SoilMeasurement",0x040c:"CarbonMonoxideConcentrationMeasurement",0x040d:"CarbonDioxideConcentrationMeasurement",
    0x042a:"Pm25ConcentrationMeasurement",0x0702:"ElectricalEnergyMeasurement",0x0b04:"ElectricalPowerMeasurement",
}

def conditional(path,reason):
    return outcome("candidate",reason,path)

# These labels encode an outbound controller intent. A binding target,
# endpoint and command parameters still need independent evidence.
REMOTE = {
    "on":"OnOff.On", "off":"OnOff.Off", "toggle":"OnOff.Toggle",
    "brightness_move_up":"LevelControl.Move", "brightness_move_down":"LevelControl.Move",
    "brightness_stop":"LevelControl.Stop", "brightness_step_up":"LevelControl.Step",
    "brightness_step_down":"LevelControl.Step", "brightness_move_to_level":"LevelControl.MoveToLevel",
    "color_temperature_step_up":"ColorControl.StepColorTemperature",
    "color_temperature_step_down":"ColorControl.StepColorTemperature",
}
def actions(values):
    resolved, pending = {}, []
    for label in values:
        # Preserve the original label. Only a separate numeric button/channel
        # token is removable; arbitrary suffixes may change the gesture itself.
        key=re.sub(r"^\d+_|_\d+$","",label)
        if key in GESTURES:
            resolved[label]={"role":"event","path":GESTURES[key]}
        elif key in REMOTE:
            resolved[label]={"role":"controller_intent","path":REMOTE[key]}
        else:
            pending.append(label)
    if not resolved:
        return outcome("review","Decode each action and confirm its endpoint and replay semantics")
    paths=" ".join(sorted({v["path"] for v in resolved.values()}))
    answer=outcome("partial" if pending else "candidate",
                   "Observed actions only; preserve button identity, command parameters and binding destination. A release alone does not establish a long press.",
                   paths,"event_or_controller_intent")
    answer["action_values"]=resolved
    if pending: answer["unresolved_values"]=pending
    return answer

def expose(s):
    kind, prop, unit = s["type"],s.get("property"),s.get("unit")
    parents=s.get("parents",[])
    if not parents and kind in PARENTS:
        return outcome("family","Compound exposure; resolve its children and endpoint separately",PARENTS[kind])
    # A suffixed property can denote an endpoint, but only strip an independently declared suffix.
    if prop and s.get("endpoint") and prop.endswith("_"+str(s["endpoint"])):
        prop=prop.removesuffix("_"+str(s["endpoint"]))
    if parents:
        domain=parents[0]
        allowed_parent = len(parents)==1 or (domain=="light" and parents[1:]==["color"] and prop in ("x","y","hue","saturation"))
        if parents==["light"] and prop=="color" and kind=="composite" and s.get("name") in ("color_xy","color_hs"):
            xy=s["name"]=="color_xy"
            access=s.get("access",0)
            paths=(("ColorControl.currentX ColorControl.currentY" if xy else "ColorControl.currentHue ColorControl.currentSaturation").split() if access&5 else [])
            if access&2: paths.append("ColorControl.MoveToColor" if xy else "ColorControl.MoveToHueAndSaturation")
            if paths: return conditional(" ".join(paths),"Paired colour components; validate both together and preserve the active colour mode")
        path=CHILDREN.get(domain,{}).get(prop) if allowed_parent else None
        if path:
            access=s.get("access",0)
            writable=bool(access & 2)
            paths=([path] if access & 5 or path not in COMMANDS else []) + (COMMANDS.get(path,"").split() if writable else [])
            if path=="OnOff.onOff" and writable and s.get("value_toggle")=="TOGGLE":
                paths.append("OnOff.Toggle")
            return conditional(" ".join(paths),"Preserve access, endpoint and scale; confirm writes. An explicitly offered toggle is a single non-idempotent command")
        if parents==["cover"] and prop=="state" and kind=="enum" and s.get("access",0)&2:
            commands={"OPEN":"WindowCovering.UpOrOpen","CLOSE":"WindowCovering.DownOrClose","STOP":"WindowCovering.StopMotion"}
            values=s.get("values",[])
            paths=[commands[value] for value in values if value in commands]
            if paths:
                pending=[value for value in values if value not in commands]
                result=outcome("partial" if pending else "candidate","Check supported commands, direction and orientation"," ".join(paths))
                if pending: result["unresolved_values"]=pending
                return result
        return outcome("review","Nested property needs its own semantics; the parent alone cannot establish a mapping")
    if kind=="numeric":
        path=NUMERIC.get((prop,unit))
        if path:
            return conditional(path,"Verify quantity, scale, origin and valid range; preserve source units and access")
        if prop=="voltage" and unit in ("V","mV"):
            return outcome("ambiguous","Establish whether this is battery voltage or electrical supply voltage")
    if kind=="binary" and prop in BINARY:
        return conditional(BINARY[prop],"Verify contact polarity, alarm severity or occupancy modality as applicable")
    if kind=="enum" and prop=="action":
        values=s.get("values",[])
        return actions(values)
    effects={"blink","breathe","okay","channel_change","finish_effect","stop_effect"}
    if prop=="effect" and kind=="enum" and s.get("access",0)&2 and s.get("values"):
        labels=set(s["values"])
        if labels & effects:
            result=outcome("partial" if labels-effects else "candidate",
                           "Map only the declared identification effects; custom lighting animations require a separate implementation",
                           "Identify.TriggerEffect")
            result["mapped_values"]=sorted(labels & effects)
            if labels-effects:result["unresolved_values"]=sorted(labels-effects)
            return result
    if prop=="identify" and s.get("access",0)&2:
        return conditional("Identify.Identify","Confirm identification support, duration and physical effect")
    if prop=="power_on_behavior":
        return conditional("OnOff.startUpOnOff","Confirm power-up semantics and enum for this endpoint")
    if prop in SETTINGS:
        return outcome("configuration","Keep as device configuration until a matching standard operation is verified")
    if prop in ("state","position","mode"):
        return outcome("ambiguous","Load, orientation or operation is unspecified outside a typed parent")
    return outcome("review","Requires a documented semantic equivalent, including unit or enum interpretation")

DECONZ = {
    "ZHAOpenClose":{"open":"BooleanState.stateValue"}, "ZHAWater":{"water":"BooleanState.stateValue","flow":"FlowMeasurement.measuredValue"},
    "ZHAPresence":{"presence":"OccupancySensing.occupancy"}, 
    "ZHACarbonMonoxide":{"carbonmonoxide":"SmokeCoAlarm.COState"}, "ZHAHumidity":{"humidity":"RelativeHumidityMeasurement.measuredValue"},
    "ZHATemperature":{"temperature":"TemperatureMeasurement.measuredValue"}, "ZHAPressure":{"pressure":"PressureMeasurement.measuredValue"},
    "ZHALightLevel":{"lux":"IlluminanceMeasurement.measuredValue","lightlevel":"IlluminanceMeasurement.measuredValue"},
    "ZHAConsumption":{"consumption":"ElectricalEnergyMeasurement.cumulativeEnergyImported","power":"ElectricalPowerMeasurement.activePower"},
    "ZHAPower":{"power":"ElectricalPowerMeasurement.activePower","current":"ElectricalPowerMeasurement.activeCurrent","voltage":"ElectricalPowerMeasurement.voltage"},
    "ZHAAirQuality":{"airquality":"AirQuality.airQuality"}, "ZHAParticulateMatter":{"pm2_5":"Pm25ConcentrationMeasurement.measuredValue"},
    "ZHACarbonDioxide":{"measured_value":"CarbonDioxideConcentrationMeasurement.measuredValue"},
    "ZHAFormaldehyde":{"measured_value":"FormaldehydeConcentrationMeasurement.measuredValue"},
    "ZHAMoisture":{"moisture":"SoilMeasurement.soilMoistureMeasuredValue"}, "ZHADoorLock":{"lockstate":"DoorLock.lockState"},
    "Window covering device":{"lift":"WindowCovering.currentPositionLiftPercent100ths","tilt":"WindowCovering.currentPositionTiltPercent100ths"},
    "ZHAThermostat":{"temperature":"Thermostat.localTemperature"}, "ZHABattery":{"charging":"PowerSource.batChargeState"},

}
LOADS = {"On/Off plug-in unit","Smart plug","On/Off output","Dimmable plug-in unit","Color light","Extended color light","Dimmable light","Color temperature light","On/Off light"}
LIGHT_FIELDS={"on":"OnOff.onOff","bri":"LevelControl.currentLevel","ct":"ColorControl.colorTemperatureMireds","hue":"ColorControl.currentHue",
              "sat":"ColorControl.currentSaturation","x":"ColorControl.currentX","y":"ColorControl.currentY"}
def deconz_resource(s):
    domain,item=s["type"],s["name"]
    if domain in ("Color light","Color temperature light","Extended color light"):
        capabilities={"cap/color/capabilities":"ColorControl.colorCapabilities","cap/color/ct/min":"ColorControl.colorTempPhysicalMinMireds",
                      "cap/color/ct/max":"ColorControl.colorTempPhysicalMaxMireds","state/colormode":"ColorControl.colorMode"}
        if item in capabilities:
            return conditional(capabilities[item],"Verify advertised colour modes, bit definitions and mired limits")
    if item=="state/reachable" or item=="config/reachable":
        return conditional("BridgedDeviceBasicInformation.reachable","Check how and when reachability was observed")
    if item in ("state/battery","config/battery","state/lowbattery"):
        return conditional("PowerSource.batChargeLevel" if item.endswith("lowbattery") else "PowerSource.batPercentRemaining",
                           "Verify percentage, threshold and battery identity")
    if domain=="ZHAFire" and item=="state/fire":
        return outcome("ambiguous","Fire resource can mean heat or smoke; require independently established detection modality")
    if item.startswith("state/"):
        prop=item[6:]
        path=DECONZ.get(domain,{}).get(prop)
        if domain in LOADS:
            path=LIGHT_FIELDS.get(prop)
        if path:
            return conditional(path,"Resource type and state item; verify polarity, unit, scale and endpoint")
        if prop=="lastupdated":
            return outcome("metadata","Local observation timestamp; preserve freshness independently")
        if prop in ("gesture","buttonevent","rotaryevent"):
            return outcome("review","Separate physical switch events from bound or relative commands")
    if item.startswith("attr/"):
        return outcome("metadata","Resource identity or descriptor evidence")
    if item.startswith("config/"):
        return outcome("configuration","Resource configuration; review attribute semantics and write access")
    return outcome("review","Resource-specific state or diagnostic needs endpoint and converter review")


ZHA_HELPERS={
    "tuya_temperature":"TemperatureMeasurement.measuredValue","tuya_humidity":"RelativeHumidityMeasurement.measuredValue",
    "tuya_illuminance":"IlluminanceMeasurement.measuredValue","tuya_battery":"PowerSource.batPercentRemaining",
    "tuya_soil_moisture":"SoilMeasurement.soilMoistureMeasuredValue","tuya_co2":"CarbonDioxideConcentrationMeasurement.measuredValue",
    "tuya_pm25":"Pm25ConcentrationMeasurement.measuredValue","tuya_formaldehyde":"FormaldehydeConcentrationMeasurement.measuredValue",
    "tuya_smoke":"SmokeCoAlarm.smokeState","tuya_onoff":"OnOff.onOff",
}
SENSOR_CLASSES={"TEMPERATURE":"TemperatureMeasurement.measuredValue","HUMIDITY":"RelativeHumidityMeasurement.measuredValue",
    "ILLUMINANCE":"IlluminanceMeasurement.measuredValue","ATMOSPHERIC_PRESSURE":"PressureMeasurement.measuredValue",
    "POWER":"ElectricalPowerMeasurement.activePower","CURRENT":"ElectricalPowerMeasurement.activeCurrent",
    "FREQUENCY":"ElectricalPowerMeasurement.frequency","BATTERY":"PowerSource.batPercentRemaining",
    "CARBON_DIOXIDE":"CarbonDioxideConcentrationMeasurement.measuredValue","PM25":"Pm25ConcentrationMeasurement.measuredValue",
    "PM10":"Pm10ConcentrationMeasurement.measuredValue","PM1":"Pm1ConcentrationMeasurement.measuredValue"}
BINARY_CLASSES={"OPENING":"BooleanState.stateValue","WINDOW":"BooleanState.stateValue","DOOR":"BooleanState.stateValue",
    "MOISTURE":"BooleanState.stateValue","OCCUPANCY":"OccupancySensing.occupancy","SMOKE":"SmokeCoAlarm.smokeState",
    "CO":"SmokeCoAlarm.COState"}

class ZhaDeclarations:
    """Read the locked Git blobs; no imports, decorators, builds or converter execution."""
    def __init__(self, checkout, revision):
        self.checkout,self.revision,self.files=checkout,revision,{}
        self.trees={}
        self.blobs=set(subprocess.check_output(["git","-C",str(checkout),"ls-tree","-r","--name-only",revision,"--","zhaquirks"],text=True).splitlines())

    def tree(self,path):
        if path not in self.blobs:
            return None
        if path not in self.trees:
            blob=subprocess.check_output(["git","-C",str(self.checkout),"show",f"{self.revision}:{path}"])
            self.trees[path]=ast.parse(blob,filename=path)
        return self.trees[path]

    def trigger_dict(self,s,category):
        path,line,symbol=s["declaration"]
        tree=self.tree(path)
        if tree is None:return None
        if category=="class_attribute":
            for cls in tree.body:
                if isinstance(cls,ast.ClassDef) and cls.name==symbol and cls.lineno==line:
                    for n in cls.body:
                        targets=n.targets if isinstance(n,ast.Assign) else [n.target] if isinstance(n,ast.AnnAssign) else []
                        if any(isinstance(t,ast.Name) and t.id=="device_automation_triggers" for t in targets):
                            return n.value
        else:
            calls=[n for n in ast.walk(tree) if isinstance(n,ast.Call) and isinstance(n.func,ast.Attribute) and
                   n.func.attr=="device_automation_triggers" and n.func.end_lineno==s["line"]]
            if len(calls)==1 and calls[0].args:return calls[0].args[0]
        return None

    def literal(self,path,node,seen=()):
        if isinstance(node,ast.Constant):return node.value
        if isinstance(node,(ast.Tuple,ast.List)):return tuple(self.literal(path,x,seen) for x in node.elts)
        if isinstance(node,ast.Dict):
            return {self.literal(path,k,seen): self.literal(path,v,seen) for k,v in zip(node.keys,node.values)}
        if not isinstance(node,ast.Name) or (path,node.id) in seen: raise ValueError("dynamic expression")
        seen=seen+((path,node.id),)
        for n in self.tree(path).body:
            if isinstance(n,ast.Assign) and any(isinstance(t,ast.Name) and t.id==node.id for t in n.targets):
                return self.literal(path,n.value,seen)
            if isinstance(n,ast.ImportFrom) and n.level==0 and n.module=="zhaquirks.const":
                for alias in n.names:
                    if (alias.asname or alias.name)==node.id:
                        return self.literal("zhaquirks/const.py",ast.Name(id=alias.name),seen)
        raise ValueError("unresolved name")

    def triggers(self,s,category):
        node=self.trigger_dict(s,category)
        if not isinstance(node,ast.Dict):return None
        path=s["declaration"][0]
        targets=set()
        # Keep each physical trigger paired with its source endpoint and parameters.
        rows=[]
        for key,value in zip(node.keys,node.values):
            target=None
            try:
                gesture=self.literal(path,key)
                wire=self.literal(path,value)
                if not isinstance(wire,dict) or not isinstance(gesture,tuple):raise ValueError()
                ep=wire.get("endpoint_id")
                if isinstance(ep,int) and 1<=ep<=240:
                    target=ZHA_COMMANDS.get((wire.get("cluster_id"),wire.get("command")))
                row={"gesture":gesture,"wire":wire}
            except (TypeError,ValueError):
                row={"expression":ast.unparse(key) if key else "**"}
            if target:
                targets.add(target)
                row["path"]=target
            rows.append(row)
        result=outcome("partial" if targets and any("path" not in r for r in rows) else "candidate" if targets else "review",
                       "Physical trigger to emitted client command; keep endpoint and parameters and verify a binding destination",
                       " ".join(sorted(targets)),"controller_intent")
        result["triggers"]=rows
        return result

    def inherited_cluster(self,path,name,seen=()):
        key=path,name
        if key in seen or not name.isidentifier():
            return None
        tree=self.tree(path)
        if tree is None:
            return None
        for node in tree.body:
            if isinstance(node,ast.ImportFrom) and node.level==0:
                for alias in node.names:
                    if (alias.asname or alias.name)!=name: continue
                    module=node.module or ""
                    direct=ZIGPY_CLASSES.get((module,alias.name))
                    if direct:return direct
                    if module.startswith("zhaquirks"):
                        base=module.replace(".","/")
                        for sub in (base+".py",base+"/__init__.py"):
                            if sub in self.blobs:
                                return self.inherited_cluster(sub,alias.name,seen+(key,))
            if isinstance(node,ast.ClassDef) and node.name==name:
                bases={p for b in node.bases if isinstance(b,ast.Name)
                       for p in [self.inherited_cluster(path,b.id,seen+(key,))] if p}
                return next(iter(bases)) if len(bases)==1 else None
        return None
    def keywords(self,s):
        path=s["declaration"][0]
        if path not in self.files:
            tree=self.tree(path)
            if tree is None: raise ValueError(f"Pinned ZHA declaration missing: {path}")
            calls=defaultdict(list)
            for n in ast.walk(tree):
                if isinstance(n,ast.Call) and isinstance(n.func,ast.Attribute):
                    calls[n.func.end_lineno,n.func.attr].append(n)
            self.files[path]=calls
        nodes=self.files[path][s["line"],s["method"]]
        if len(nodes)!=1:
            return {}
        keys={"device_class","unit","scale","multiplier","divisor","dp_id","endpoint_id","cluster_id","attribute_name","entity_type"}
        result={kw.arg:ast.unparse(kw.value) for kw in nodes[0].keywords if kw.arg in keys
                and isinstance(kw.value,(ast.Name,ast.Attribute,ast.Constant))}
        if s["method"] in ("replaces","adds") and nodes[0].args and isinstance(nodes[0].args[0],ast.Name):
            symbol=nodes[0].args[0].id
            result["class"]=symbol
            inherited=self.inherited_cluster(path,symbol)
            if inherited: result["standard_base"]=inherited
        return result

ZIGPY_CLASSES={(f"zigpy.zcl.clusters.{module}",symbol):target for module,symbol,target in [
    ("general","OnOff","OnOff"),("general","LevelControl","LevelControl"),("general","PowerConfiguration","PowerSource"),
    ("lighting","Color","ColorControl"),("closures","DoorLock","DoorLock"),("closures","WindowCovering","WindowCovering"),
    ("homeautomation","ElectricalMeasurement","ElectricalPowerMeasurement"),("smartenergy","Metering","ElectricalEnergyMeasurement"),
    ("hvac","Thermostat","Thermostat"),("hvac","Fan","FanControl"),("measurement","TemperatureMeasurement","TemperatureMeasurement"),
    ("measurement","PressureMeasurement","PressureMeasurement"),("measurement","RelativeHumidity","RelativeHumidityMeasurement"),
    ("measurement","IlluminanceMeasurement","IlluminanceMeasurement"),("measurement","OccupancySensing","OccupancySensing"),
]}

def zha_builder(s,source):
    method=s["method"]
    fields=source.keywords(s) if source else {}
    path=ZHA_HELPERS.get(method)
    cls=fields.get("device_class","").split(".")
    if len(cls)>=2 and method in ("sensor","tuya_sensor","binary_sensor","tuya_binary_sensor"):
        if cls[-2]=="SensorDeviceClass" and method in ("sensor","tuya_sensor"):
            path=SENSOR_CLASSES.get(cls[-1])
        elif cls[-2]=="BinarySensorDeviceClass" and method in ("binary_sensor","tuya_binary_sensor"):
            path=BINARY_CLASSES.get(cls[-1])
    if path:
        item=conditional(path,"Builder declaration; review scale, manufacturer fingerprint, converter and endpoint")
    elif "standard_base" in fields:
        item=outcome("family","Added or replacement class inherits a standard Zigbee cluster; verify the virtual endpoint, role and converter",fields["standard_base"])
    elif method in ("applies_to","also_applies_to","clone","friendly_name","firmware_version_filter","node_descriptor"):
        item=outcome("metadata","Registration, inheritance or match condition")
    elif method in ("switch","tuya_switch","number","tuya_number","enum","tuya_enum","write_attr_button"):
        item=outcome("review","Generic configurable entity; check the declared quantity, converter and operation")
    else:
        item=outcome("review","Builder or custom cluster behaviour needs a declaration-specific mapping")
    if fields:
        item["declaration_fields"]=fields
    return item

NAMED_CONVERTERS={
    "fz.temperature":"TemperatureMeasurement.measuredValue","fz.humidity":"RelativeHumidityMeasurement.measuredValue",
    "fz.pressure":"PressureMeasurement.measuredValue","fz.occupancy":"OccupancySensing.occupancy",
    "fz.on_off":"OnOff.onOff","fz.brightness":"LevelControl.currentLevel","fz.battery":"PowerSource",
    "fz.electrical_measurement":"ElectricalPowerMeasurement","fz.metering":"ElectricalEnergyMeasurement",
    "fz.color_colortemp":"ColorControl","tz.on_off":"OnOff","tz.light_onoff_brightness":"LevelControl OnOff",
    "tz.light_colortemp":"ColorControl","fz.ias_contact_alarm_1":"BooleanState.stateValue",
    "fz.ias_water_leak_alarm_1":"BooleanState.stateValue","fz.ias_occupancy_alarm_1":"OccupancySensing.occupancy",
    "fz.ias_smoke_alarm_1":"SmokeCoAlarm.smokeState",
}
# Restrict matches by both the DDF item and the standard wire attribute.
# A manufacturer attribute at the same numeric address is a different contract.
DDF_ATTRS={
    (0x201,0,"state/temperature"):"Thermostat.localTemperature",
    (0x201,0x12,"config/heatsetpoint"):"Thermostat.occupiedHeatingSetpoint",
    (0x201,0x11,"config/coolsetpoint"):"Thermostat.occupiedCoolingSetpoint",
    (0x201,0x1c,"config/mode"):"Thermostat.systemMode",
    (0x201,0x10,"config/offset"):"Thermostat.localTemperatureCalibration",
    (0x402,0,"state/temperature"):"TemperatureMeasurement.measuredValue",
    (0x405,0,"state/humidity"):"RelativeHumidityMeasurement.measuredValue",
    (0x406,0,"state/presence"):"OccupancySensing.occupancy",
    (0x400,0,"state/lightlevel"):"IlluminanceMeasurement.measuredValue",
    (1,0x21,"state/battery"):"PowerSource.batPercentRemaining",
    (1,0x21,"config/battery"):"PowerSource.batPercentRemaining",
}
DP_PATHS={
    "local_temperature":"Thermostat.localTemperature","occupied_heating_setpoint":"Thermostat.occupiedHeatingSetpoint",
    "temperature":"TemperatureMeasurement.measuredValue","humidity":"RelativeHumidityMeasurement.measuredValue",
    "illuminance":"IlluminanceMeasurement.measuredValue","soil_moisture":"SoilMeasurement.soilMoistureMeasuredValue",
    **BINARY, "battery":"PowerSource.batPercentRemaining",
}
def deconz_attribute(category,s):
    if s.get("fn")!="zcl:attr" or any(k in s for k in ("manufacturer","mf","manufacturerCode")):
        return None
    try:
        key=(int(str(s["cl"]),0),int(str(s["at"]),0),s["item"])
    except (KeyError,ValueError):
        return None
    path=DDF_ATTRS.get(key)
    if path and (category!="write" or key[:2] in ((0x201,0x11),(0x201,0x12),(0x201,0x10),(0x201,0x1c))):
        return outcome("candidate","Standard DDF wire attribute and matching resource item; verify script scaling, endpoint and access",path,category)
    return None

ZHA_COMMANDS={(6,"on"):"OnOff.On",(6,"off"):"OnOff.Off",(6,"toggle"):"OnOff.Toggle",
              (8,"move"):"LevelControl.Move",(8,"step"):"LevelControl.Step",(8,"stop"):"LevelControl.Stop",
              (8,"move_with_on_off"):"LevelControl.MoveWithOnOff",(8,"step_with_on_off"):"LevelControl.StepWithOnOff",
              (8,"stop_with_on_off"):"LevelControl.StopWithOnOff",(0x300,"step_color_temp"):"ColorControl.StepColorTemperature",
              (0x300,"step_hue"):"ColorControl.StepHue",(0x300,"step_saturation"):"ColorControl.StepSaturation"}

def align_expose_access(decision,s,names):
    if not decision.get("paths") or decision["status"]=="family":return
    access=s.get("access",0)
    observed=bool(access&5)
    setting=bool(access&2)
    operations={}
    for path in decision["paths"]:
        info=names[path]
        if decision.get("role")=="event_or_controller_intent":
            ops=["observed_action"] if observed else []
        elif "command_id" in info:
            ops=["invoke"] if setting else []
        else:
            ops=(["observation"] if observed else [])+(["write"] if setting and info.get("writable") else [])
        if ops:operations[path]=ops
    decision["paths"]=list(operations)
    decision["operations"]=operations
    if setting and not any("invoke" in ops or "write" in ops for ops in operations.values()):
        decision["unmapped_access"]=["set"]
        decision["reason"] += "; source SET has no established Matter write or command"
        decision["status"]="partial" if operations else "review"
    if observed and not any("observation" in ops or "observed_action" in ops for ops in operations.values()):
        decision.setdefault("unmapped_access",[]).append("observation")
        decision["reason"] += "; no corresponding observed state established"
        decision["status"]="partial" if operations else "review"
    if not operations:
        decision["status"]="review"

def decide(source,category,s,zha):
    if source=="z2m":
        if category=="expose":
            return expose(s)
        if category in ("from_zigbee","to_zigbee"):
            path=NAMED_CONVERTERS.get(s.get("symbol"))
            if path:
                return outcome("family","Named converter; qualify supported attributes, commands and scaling",path,category)
            return outcome("adapter","Converter implements a wire transformation; review it with its exposure")
        if category=="tuya_datapoint":
            # The presence of a converter in the reverse direction does not advertise a user write.
            if s.get("from") and s.get("symbol") and s.get("property") in DP_PATHS:
                return outcome("family","Definition-local Tuya datapoint and named decoder; confirm units, polarity, manufacturer and destination endpoint",DP_PATHS[s["property"]],"decoder_hint")
            return outcome("adapter","Datapoint number, direction and converter are scoped to this manufacturer and definition")
        if category=="brightness_1_quirk":
            return outcome("adapter","Special low-level brightness behaviour; preserve on/off and minimum-level semantics")
        if category in ("hook","dynamic_exposes"):
            return outcome("dynamic","Inspect runtime conditions and device-specific lifecycle")
    elif source=="deconz":
        if category=="resource":
            return deconz_resource(s)
        if category in ("read","write","parse"):
            return deconz_attribute(category,s) or outcome("adapter","Apply the resource's interpretation to this endpoint, wire attribute and conversion")
        if category in ("static","match_predicate"):
            return outcome("metadata","Static resource metadata or match restriction")
    elif source=="zha":
        if zha and (category,s.get("method",s.get("name"))) in (("class_attribute","device_automation_triggers"),("builder_step","device_automation_triggers")):
            triggers=zha.triggers(s,category)
            if triggers is not None:return triggers
        if category=="builder_step":
            return zha_builder(s,zha)
        if category in ("base_class","override","class_attribute","quirk"):
            return outcome("adapter","Inspect inherited or replacement behaviour alongside the endpoint signature")
    raise ValueError(f"Unaccounted requirement category: {source}/{category}")

# Capabilities useful for diagnosis or commissioning must not win the primary-device count.
ANCILLARY = {"BridgedDeviceBasicInformation","Identify","PowerSource","Groups","ScenesManagement"}

def ancillary(path):
    return path.partition(".")[0] in ANCILLARY or path=="OnOff.startUpOnOff"

def fingerprint_pairs(row):
    """Never take a Cartesian product of the model/manufacturer lists."""
    for s in row["selectors"]:
        c=s.get("conditions",{})
        m,model=c.get("manufacturerName"),c.get("modelID")
        if isinstance(m,str) and isinstance(model,str) and m and model:
            yield m,model
    if len(row["manufacturers"])==len(row["models"])==1:
        m,model=row["manufacturers"][0],row["models"][0]
        if m and model:
            yield m,model

def related_definitions(rows):
    """Other sources can point to evidence; they never authorise inheriting a route."""
    by_pair=defaultdict(list)
    for row in rows:
        for pair in set(fingerprint_pairs(row)):
            by_pair[pair].append(row)
    for row in rows:
        related=[]
        for pair in sorted(set(fingerprint_pairs(row))):
            for other in by_pair[pair]:
                if row["source"]==other["source"] or not other["source_semantic_candidates"]:
                    continue
                related.append({"manufacturer":pair[0],"model":pair[1],"source":other["source"],"source_row":other["source_row"]})
        row["cross_source_leads"]=related
