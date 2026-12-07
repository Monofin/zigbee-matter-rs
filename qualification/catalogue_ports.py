"""Render the porting ledger from zigbee-bridge-rs' pinned SDK and three-source inventory."""
import argparse
from collections import Counter, defaultdict
import gzip
import json
from pathlib import Path
from source_locations import locations
from matter_mapping import CLUSTERS, IDL_REV, IDL_SHA256, MatterPaths, ZhaDeclarations, align_expose_access, ancillary, decide, related_definitions


# Keys identify the upstream SDK template. Some profile/device pairs have multiple roles.
FAMILIES = [
    ("On/Off Light", "Confirmed On/Off; full Lighting services require typed command and attribute evidence", "onofflight onoffballast"),
    ("Dimmable Light", "Confirmed On/Off and Level Control; full Lighting services require additional evidence", "light dimmablelight dimmableballast"),
    ("Extended Color Light", "Confirmed On/Off/level and evidenced HS, enhanced hue, XY and colour temperature; verify discovered capabilities", "colordimmablelight colorlight extendedcolorlight"),
    ("Color Temperature Light", "Confirmed On/Off, level and colour temperature with verified limits/startup support", "colortemperaturelight"),
    ("On/Off Plug-in Unit", "On/Off path; qualify device fingerprint", "mpo onoffpluginunit smartplug"),
    ("Dimmable Plug-in Unit", "Confirmed On/Off and Level Control for interviewed HA/ZLL dimmable plug-in units", "dimmablepluginunit"),
    ("Light Sensor", "Illuminance measurement path", "lightsensor lightlevelsensor"),
    ("Occupancy Sensor", "Requires measured endpoint sensor type", "occupancysensor"),
    ("Temperature Sensor", "Temperature measurement path", "tempsensor"),
    ("Pressure Sensor", "Pressure measurement path", "pressuresensor"),
    ("Flow Sensor", "Flow measurement path", "flowsensor"),
    ("Contact Sensor or Water Leak Detector", "Read IAS zone type; other zone classes require their own semantics", "ias402"),
    ("On/Off, Dimmer or Color Dimmer Switch", "Reviewed SONOFF/SOMRIG/Tuya gestures are standard Switch events; other client command and binding roles require review", "onoff levelcontrol onofflightswitch switch dimmerswitch colordimmerswitch"),
    ("Window Covering", "Evidenced lift, tilt and combined-axis controls, status and reversal; product calibration procedures still need device evidence", "shade windowcovering"),
    ("Controller for Window Covering", "Review client role and bindings", "shadecontroller windowcoveringcontroller"),
    ("Door Lock", "Lock, bolt state, credentials and access controls pending", "doorlock"),
    ("Controller for Door Lock", "Review client role and fabric access policy", "doorlockcontroller"),
    ("Thermostat / HVAC", "Evidenced heat/cool/Auto, occupied/unoccupied setpoints, bounds, calibration and demand; weekly schedules and proprietary valve telemetry need further ports", "tstat heatcool"),
    ("Pump or Pump Controller", "Review supported modes and client/server role", "pump pumpcontroller"),
    ("Electrical measurements", "Typed A/B/C power, RMS voltage/current, frequency, power factor and both energy directions; explicit DC voltage/current/power with instrument calibration", "consumptionawarenessdevice meterinterface"),
    ("Generic Switch or controller", "Reviewed completed button gestures are implemented; other gesture or binding semantics require review", "remote sceneselector colorcontroller colorremote colorscenecontroller colorsceneremote noncolorcontroller noncolorremote noncolorscenecontroller noncolorsceneremote"),
    ("On/Off Sensor", "Check whether the endpoint emits switch commands", "onoffsensor"),
    ("Output or appliance", "Resolve attached load before assigning an actuator type", "onnoffoutput levelcontrollableoutput whitegoods"),
    ("Interview-dependent sensor", "Resolve actual server attributes", "simplesensor"),
    ("IAS panel, keypad or warning device", "Review role, alarm behaviour and available Matter model", "ias400 ias401 ias403"),
    ("Infrastructure / commissioning", "No automatic consumer endpoint", "controlbridge combinedinterface rangeextender configurationtool homegatewayems"),
]
BY_TEMPLATE = {key: (target, detail) for target, detail, keys in FAMILIES for key in keys.split()}
OTHER_PROFILES = {
    0x0105: "Commercial Building Automation",
    0x0107: "Telecom Applications",
    0x0108: "Health Care",
    0x0109: "Smart Energy",
    0xA1E0: "Green Power",
}


def profile_candidate(profile, name):
    # These candidates need a different Zigbee profile implementation. Match
    # explicit names only. Health measurements such as blood pressure have
    # different units and semantics from domestic environmental sensors.
    if profile == 0x0105:
        return {
            "On/Off Light": "On/Off Light", "Dimmable Light": "Dimmable Light",
            "Color Dimmable Light": "Extended Color Light", "Mains Power Outlet": "On/Off Plug-in Unit",
            "Light Sensor": "Light Sensor", "Occupancy Sensor": "Occupancy Sensor",
            "Temperature Sensor": "Temperature Sensor", "Pressure Sensor": "Pressure Sensor",
            "Flow Sensor": "Flow Sensor", "Humidity Sensor": "Humidity Sensor",
            "Shade": "Window Covering", "Thermostat": "Thermostat", "Pump": "Pump",
            "Pump Controller": "Pump Controller", "IAS Zone": "Typed IAS detector",
        }.get(name.removeprefix("CBA "))
    if profile == 0x0108:
        return {
            "HC Smoke Sensor":"Smoke CO Alarm, smoke function",
            "HC CO Sensor":"Smoke CO Alarm, carbon monoxide function",
            "HC Contact Closure Sensor":"Contact Sensor if it monitors an opening",
            "HC Water Sensor":"Water Leak Detector if it specifically reports leakage",
            "HC Motion Sensor":"Occupancy Sensor if occupancy semantics are established",
        }.get(name)
    if profile == 0x0109:
        if "Metering Device" in name:
            return "Electrical Energy Measurement if the meter measures electricity"
        if "Communicating Thermostat" in name:
            return "Thermostat"
    return None


def mapping(template):
    if template["excluded"]:
        return ("Excluded upstream", template["excluded"])
    profile = template["profile"]
    if profile in OTHER_PROFILES:
        candidate = profile_candidate(profile, template["name"])
        if candidate:
            return (candidate, f"{OTHER_PROFILES[profile]} profile and role need qualification")
        detail = {
            0x0105:"Inspect BACnet or command role and commercial profile endpoints",
            0x0107:"Telecom application role; no general domestic projection established",
            0x0108:"Preserve healthcare measurement or alarm context; no domestic projection established",
            0x0109:"Keep utility trust, load control, meter-mirror and billing semantics separate",
            0xa1e0:"Proxy, sink or commissioning infrastructure; identify the actual Green Power end device separately",
        }[profile]
        return (OTHER_PROFILES[profile], detail)
    if profile not in (0x0104, 0xC05E):
        return ("Unreviewed profile", "Inspect endpoint and trust model")
    if template["name"] == "Mini Split AC":
        return ("Room Air Conditioner", "HVAC operating mode, limits and fan control pending")
    key = template["template"].partition("-")[2].lower()
    return BY_TEMPLATE.get(key, ("Unreviewed template", "Inspect role and endpoint evidence"))


def converter_evidence(inventory, functions, zha, names):
    evidence = {}
    decisions = {}
    for lock in inventory["source_locks"]:
        source = lock["source"]
        group = functions[source]
        if group["revision"] != lock["revision"] or len(group["definitions"]) != lock["records"]:
            raise ValueError(f"{source} function inventory is from a different revision")
        for index, definition in enumerate(group["definitions"], 1):
            evidence[source, index] = (definition, defaultdict(list), set(), Counter())
        for category, requirements in group["requirements"].items():
            for index, requirement in enumerate(requirements):
                decision = decide(source, category, requirement["signature"], zha)
                if (source,category)==("z2m","expose"):
                    align_expose_access(decision,requirement["signature"],names)
                paths = decision.get("paths", [])
                decision["matter_paths"] = {p:names[p] for p in paths}
                decision.pop("paths", None)
                decisions[source,category,index] = {
                    "source":source, "category":category, "index":index, "signature":requirement["signature"],
                    "source_uses":requirement["uses"], "definition_count":len(requirement["definitions"]), **decision
                }
                for definition_id in requirement["definitions"]:
                    _, refs, candidates, statuses = evidence[source, definition_id + 1]
                    refs[category].append(index)
                    candidates.update(paths)
                    statuses[decision["status"]] += 1
    return evidence, decisions


def listing_ports(inventory, evidence, names, decisions):
    templates = defaultdict(list)
    for item in inventory["device_types"]:
        if not item["excluded"]:
            target, detail = mapping(item)
            templates[item["profile"], item["device"]].append(
                {"template": item["template"], "target": target, "qualification": detail}
            )
    seen = set()
    for row in inventory["listings"]:
        selectors = []
        wire = False
        ancillary_wire = False
        templated = False
        for selector in row["selectors"]:
            endpoints = []
            for ep in selector["endpoints"]:
                key = ep.get("profileID"), ep.get("deviceID")
                ports = templates.get(key, [])
                hints = {}
                if key[0] in (0x0104,0xc05e) and ep.get("ID") != 0:
                    for direction,field in (("server","inputClusters"),("client","outputClusters")):
                        hints[direction] = [
                            {"zigbee_cluster":c,"matter_family":CLUSTERS[c],"cluster_id":names[CLUSTERS[c]]["cluster_id"]}
                            for c in ep.get(field,[]) if c in CLUSTERS
                        ]
                for hints_for_role in hints.values():
                    for hint in hints_for_role:
                        if ancillary(hint["matter_family"]):
                            ancillary_wire = True
                        else:
                            wire = True
                templated |= bool(ports)
                endpoints.append({**ep, "possible_ports":ports, "cluster_families":hints})
            selectors.append({**selector, "endpoints": endpoints})
        identity=row["source"],row["source_row"]
        definition, refs, candidates, statuses = evidence[identity]
        if identity in seen or any(definition[k] != row[k] for k in ("path","symbol","models","manufacturers")):
            raise ValueError(f"Definition and selector indexes disagree at {identity}")
        seen.add(identity)
        primary = {p for p in candidates if not ancillary(p)}
        concrete=any(
            decision["status"] in ("candidate","partial") and any("." in p and not ancillary(p) for p in decision["matter_paths"])
            for category,indices in refs.items() for index in indices
            for decision in [decisions[row["source"],category,index]]
        )
        if concrete:
            status = "function_candidate"
        elif primary:
            status = "family_only"
        elif wire:
            status = "cluster_role_only"
        elif templated:
            status = "template_only"
        elif candidates or ancillary_wire:
            status = "ancillary_only"
        else:
            status = "no_supported_inference"
        yield {**row, "selectors": selectors, "requirement_indices": refs, "function_dispositions": statuses,
               "mapping_disposition":status, "source_semantic_candidates": sorted(candidates)}
    if seen != set(evidence):
        raise ValueError("Selector inventory omitted source definitions")


def report(inventory, listings, decisions, source_ast):
    if inventory["schema"] != 1:
        raise ValueError("Unsupported device-type inventory schema")
    summary = inventory["summary"]
    rows = []
    for item in inventory["device_types"]:
        target, status = mapping(item)
        key = f'0x{item["profile"]:04x}/0x{item["device"]:04x}'
        counts_by_source = inventory["rows_per_type"].get(key, {})
        rows.append((key, item["name"], target, status,
                     "/".join(str(counts_by_source.get(k, 0)) for k in ("zha", "deconz", "z2m"))))
    lines = [
        "# Zigbee to Matter port inventory", "",
        f'{summary["indexed_keys"]} indexed profile/device pairs, {summary["indexed_variants"]} indexed variants, '
        f'{summary["excluded_sdk_templates"]} excluded SDK templates and {summary["source_rows"]} source listings.', "",
        "Each row is a template. The source counts apply to the profile/device pair and may repeat across variants. "
        "They count source definitions. Only device interviews resolve direction, optional functions and quirks. "
        "A target below is a proposed mapping or a qualification boundary.", "",
        "## Profile and device templates", "",
        "| Profile/device | Source template | Matter target or review area | Implementation / qualification | ZHA/deCONZ/Z2M rows |",
        "|---|---|---|---|---|",
    ]
    lines.extend("| " + " | ".join(str(cell).replace("|", "\\|") for cell in row) + " |" for row in rows)
    lines.extend(["", "## Source selectors outside the SDK index", "",
                  "| Profile/device | Reason for review | ZHA/deCONZ/Z2M rows |", "|---|---|---|"])
    for key, ref in sorted(summary["unindexed_keys_with_source_rows"].items()):
        n = "/".join(str(ref["rows"].get(k, 0)) for k in ("zha", "deconz", "z2m"))
        lines.append(f'| {key} | {ref["review"]} | {n} |')
    evidence = defaultdict(Counter)
    for row in inventory["listings"]:
        evidence[row["source"]][row["status"]] += 1
    lines.extend(["", "## Source fingerprint evidence", "",
                  "| Source | Complete profile/device key | No explicit endpoint key | Partial or unresolved |",
                  "|---|---:|---:|---:|"])
    for source, counts in sorted(evidence.items()):
        complete = counts["has_profile_device"]
        missing = counts["no_explicit_endpoint_key"]
        lines.append(f"| {source} | {complete} | {missing} | {sum(counts.values())-complete-missing} |")
    lines.extend(["", "## Mapping decisions", "",
                  "Each source definition has one strongest evidence category. Catalogue evidence never grants a runtime read, write or event route.", "",
                  "| Strongest evidence | ZHA | deCONZ | Z2M | Total |", "|---|---:|---:|---:|---:|"])
    for status in ("function_candidate","family_only","cluster_role_only","template_only","ancillary_only","no_supported_inference"):
        n=Counter(r["source"] for r in listings if r["mapping_disposition"]==status)
        lines.append(f"| {status} | {n['zha']} | {n['deconz']} | {n['z2m']} | {sum(n.values())} |")
    lines.extend(["","A function candidate identifies a possible standard operation. A family points to a cluster only. "
                  "A cluster-role hint requires an interview to distinguish a command sender from an actuator. "
                  "A template describes possible device roles and can have conflicting variants.", "",
                  "## Individual requirements", "",
                  "Each distinct source/category/signature has one decision. The function ledger includes its index, "
                  "source signature, decision, reason and exact Matter paths where known. Definition indices refer to this ledger. "
                  "A definition can contain both mapped and unresolved functions.", "",
                  "| Decision | Distinct signatures | Definition references | Source uses |", "|---|---:|---:|---:|"])
    for status in sorted({r["status"] for r in decisions.values()}):
        subset=[r for r in decisions.values() if r["status"]==status]
        lines.append(f"| {status} | {len(subset)} | {sum(r['definition_count'] for r in subset)} | {sum(r['source_uses'] for r in subset)} |")
    lines.extend(["","## Remaining evidence gaps","",
                  "Where a row has no primary candidate, the per-definition ledger retains source identities, "
                  "the original function references and other-source leads with the same manufacturer and model. "
                  "Confirm the endpoint and hardware variant before using any lead. "
                  "The occurrence ledger distinguishes each source operation using its original subdevice/item or exposure position. "
                  "Private or dynamic behaviour may need an interview, a capture, or separate device configuration.", "",
                  "| Source | No direct family, cluster or template | With exact-pair lead | Without such a lead |",
                  "|---|---:|---:|---:|"])
    for source in sorted(evidence):
        pending=[r for r in listings if r["source"]==source and r["mapping_disposition"] in ("no_supported_inference","ancillary_only")]
        leads=sum(bool(r["cross_source_leads"]) for r in pending)
        lines.append(f"| {source} | {len(pending)} | {leads} | {len(pending)-leads} |")
    lines.extend(["", f"Matter targets use the V1.6.0.0 IDL pinned by rs-matter at `{IDL_REV}`. "
                  "Client support, feature conformance, units and access must be qualified independently. "
                  f"ZHA builder keyword arguments read from the pinned Git revision: {source_ast}."])
    lines.extend(["", "## Inventory provenance", "",
                  f'- SDK: {inventory["sdk_lock"]["repository"]} at `{inventory["sdk_lock"]["commit"]}`.'])
    for ref in inventory["source_locks"]:
        lines.append(f'- {ref["source"]}: {ref["repository"]} at `{ref["revision"]}` ({ref["records"]} definitions).')
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inventory", type=Path)
    parser.add_argument("--listings", type=Path, help="Write per-definition port candidates to a separate JSONL file")
    parser.add_argument("--occurrences",type=Path,help="Write original locations, including repeated uses; needs matching z2m.jsonl and deconz.jsonl inputs")
    parser.add_argument("--functions",type=Path,help="Write a decision for every distinct function signature")
    parser.add_argument("--zha-checkout",type=Path,help="Local ZHA source repository containing the locked revision")
    parser.add_argument("--matter-idl",type=Path,help="Verify target paths against the full pinned rs-matter IDL")
    args = parser.parse_args()
    with gzip.open(args.inventory, "rt") as stream:
        inventory = json.load(stream)
    with gzip.open(args.inventory.with_name("function-inventory.json.gz"), "rt") as stream:
        functions = json.load(stream)
    names = json.loads(Path(__file__).with_name("matter-paths.json").read_text())
    if names["idl_sha256"] != IDL_SHA256:
        raise ValueError("Unexpected Matter path index")
    names=names["paths"]
    if args.matter_idl:
        full=MatterPaths(args.matter_idl).paths
        if any(full.get(name)!=value for name,value in names.items()):
            raise ValueError("Matter path index differs from the locked IDL")
    zha = ZhaDeclarations(args.zha_checkout, functions["zha"]["revision"]) if args.zha_checkout else None
    evidence, decisions = converter_evidence(inventory, functions, zha, names)
    listings = list(listing_ports(inventory, evidence, names, decisions))
    related_definitions(listings)
    for path, rows in ((args.listings, listings), (args.functions, decisions.values()),
                       (args.occurrences,locations(args.inventory.parent,inventory,listings,decisions))):
        if path:
            with path.open("w") as output:
                for row in rows:
                    print(json.dumps(row, separators=(",", ":")), file=output)
    print(report(inventory, listings, decisions, bool(zha)), end="")
