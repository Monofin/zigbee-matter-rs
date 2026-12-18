//! Reconcile a completed interview with the same three-source catalogue and
//! reviewed converter profiles used by the other coordinator frontend.
use anyhow::{Result, ensure};
use ember_coordinator::{catalogue_evidence::evidence, interview_log::InterviewReport};
use serde_json::{Value, json};
use std::{fs::File, path::Path};
use zigbee_devices::{Endpoint, StandardLights, light_index::LightIndex};

pub fn describe(database: &Path, light_index: &Path, interview: &Path) -> Result<Value> {
    let report = InterviewReport::open(interview)?;
    ensure!(report.finished, "incomplete device interview");
    let descriptor = evidence(&report)?;
    let definitions = zigbee_catalogue::identify(database, &descriptor)?;
    let index = LightIndex::from_reader(File::open(light_index)?)?;
    let standard = StandardLights::builtin()?;
    let outlets = zigbee_devices::outlet::Outlets::builtin()?;
    let mut endpoints = Vec::new();
    for ep in &descriptor.endpoints {
        if let (Some(profile), Some(device), Some(servers), Some(clients)) =
            (ep.profile, ep.device, &ep.servers, &ep.clients)
        {
            endpoints.push((
                ep.id,
                profile,
                device,
                servers.iter().copied().collect::<Vec<_>>(),
                clients.iter().copied().collect::<Vec<_>>(),
            ));
        }
    }
    let views: Vec<_> = endpoints
        .iter()
        .map(|(id, profile, device, servers, clients)| {
            (
                Endpoint {
                    id: *id,
                    profile: *profile,
                    servers,
                    clients,
                },
                *device,
            )
        })
        .collect();
    let light_count = views
        .iter()
        .filter(|(ep, d)| standard.matches(ep, *d))
        .count();
    let mut functions = Vec::new();
    let identity = descriptor
        .manufacturer
        .as_deref()
        .zip(descriptor.model.as_deref());
    for (ep, device) in views {
        if ep.profile != 0x0104 && ep.profile != 0xc05e {
            continue;
        }
        if let Some((maker, model)) = identity
            && let Some(tuya) = zigbee_devices::tuya::household::Device::resolve(maker, model, &ep)?
        {
            functions.push(json!({"source_endpoint":ep.id,"function":"tuya_datapoints","evidence":"reviewed_tuya_fingerprint","fields":crate::tuya::coverage(tuya)}));
        }
        let keys: Vec<_> = match identity {
            Some((maker, model)) => ember_coordinator::buttons::keys(maker, model)
                .into_iter()
                .filter(|key| {
                    ember_coordinator::buttons::Button::resolve_key(
                        maker,
                        model,
                        &ep,
                        device,
                        Some(key),
                    )
                    .is_ok_and(|b| b.is_some())
                })
                .collect(),
            None => Vec::new(),
        };
        if !keys.is_empty() {
            // One Matter switch per physical key, each a source with "button".
            for key in keys {
                functions.push(json!({"source_endpoint":ep.id,"function":"momentary_button","button":key,"gestures":["single","hold"],"evidence":"reviewed_remote_key"}));
            }
        } else if let Some((maker, model)) = identity
            && ember_coordinator::buttons::Button::resolve(maker, model, &ep, device)?.is_some()
        {
            functions.push(json!({"source_endpoint":ep.id,"function":"momentary_button","gestures":["single","double","hold"],"evidence":"reviewed_button_fingerprint"}));
        } else if let Some(access) = descriptor
            .model
            .as_deref()
            .and_then(|model| index.resolve(model, &ep, device, light_count))
        {
            functions.push(json!({"source_endpoint":ep.id,"function":"light","evidence":"reviewed_light_index","on_off":{"read":access.state.read,"write":access.state.write,"report":access.state.report},"level":{"read":access.brightness.read,"write":access.brightness.write,"report":access.brightness.report}}));
        }
        if identity
            .and_then(|(maker, model)| {
                zigbee_devices::lighting::LightingQuirk::resolve(maker, model, &ep, device)
            })
            .is_some()
            && !functions
                .iter()
                .any(|f| f["source_endpoint"] == ep.id && f["function"] == "light")
        {
            functions.push(json!({"source_endpoint":ep.id,"function":"light","evidence":"reviewed_innr_quirk","level_one_is_off":true}));
        }
        if standard.matches(&ep, device)
            && let Some(mut features) = crate::color::classify_features(&report, &ep)
        {
            if features.temperature.is_some() && !features.startup_temperature {
                functions.push(json!({"source_endpoint":ep.id,"function":"colour_temperature",
                    "matter_mapping_available":false,"evidence":"interviewed_colour_capabilities_and_physical_limits",
                    "missing_capability":"physical_start_up_color_temperature_mireds",
                    "reason":"Matter CT requires the physical startup setting; the bridge cannot choose the first colour shown while the bulb boots"}));
                features.temperature = None;
            }
            if features.bits() != 0 {
                let kind = if features.hue_saturation || features.xy {
                    matter_frontend::Kind::ExtendedColorLight(features)
                } else {
                    matter_frontend::Kind::ColorTemperatureLight(features.temperature.unwrap())
                };
                let device = if features.xy && features.temperature.is_some() {
                    "extended_color_light"
                } else if features.temperature.is_some() {
                    "color_temperature_light"
                } else {
                    "dimmable_light_with_color_control"
                };
                functions.push(
                    json!({"source_endpoint":ep.id,"function":kind,"matter_device_type":device,
                    "evidence":"interviewed_colour_capabilities_and_physical_limits",
                    "requires":["physical_lighting_services","identify","trigger_effect"]}),
                );
            }
        }
        if standard.matches(&ep, device)
            && [6, 8].iter().all(|cluster| ep.servers.contains(cluster))
        {
            functions.push(json!({"source_endpoint":ep.id,"function":"dimmable_light","evidence":"interviewed_standard_light_and_level_server","cluster":8}));
        }
        // A reviewed product profile wins over the descriptor: IKEA sockets
        // advertise Level Control but do not dim.
        let reviewed_outlet = identity
            .is_some_and(|(maker, model)| outlets.resolve(maker, model, &ep, device).is_some());
        if !reviewed_outlet && crate::dimming::is_outlet(&ep, device) {
            functions.push(json!({"source_endpoint":ep.id,"function":"dimmable_outlet","evidence":"interviewed_outlet_and_level_control_server"}));
        } else {
            // The same rule the runtime applies to an "outlet" source: a reviewed
            // fingerprint, or a standard On/Off plug, outlet or relay device type.
            let (maker, model) = identity.unwrap_or_default();
            let reviewed = outlets.resolve(maker, model, &ep, device);
            // A valve is not an outlet, even though it switches with On/Off.
            if reviewed.is_some_and(|o| o.kind() == zigbee_devices::outlet::Kind::Valve) {
                functions.push(json!({"source_endpoint":ep.id,"function":"water_valve",
                    "evidence":"reviewed_valve_fingerprint",
                    "note":"Apple Home does not take a Matter Water Valve; serve it as an outlet there."}));
            }
            if let Some(outlet) = reviewed
                .or_else(|| zigbee_devices::outlet::Outlet::standard(&ep, device))
                .filter(|o| o.kind() != zigbee_devices::outlet::Kind::Valve)
            {
                let relay = outlet.kind() == zigbee_devices::outlet::Kind::Relay;
                functions.push(json!({"source_endpoint":ep.id,"function":"outlet",
                    "evidence":if reviewed.is_some() {"reviewed_outlet_fingerprint"} else {"interviewed_on_off_outlet_device_type"},
                    "zigbee_kind":if relay {"relay"} else {"outlet"},
                    "note":if relay {"Matter has no relay type. Controllers such as Apple Home can show an outlet as a light."} else {""}}));
            }
        }
        if standard.matches(&ep, device)
            && ep.servers.contains(&6)
            && !ep.servers.contains(&8)
            && identity.is_none_or(|(maker, model)| {
                ember_coordinator::buttons::Button::resolve(maker, model, &ep, device)
                    .ok()
                    .flatten()
                    .is_none()
            })
            && !functions
                .iter()
                .any(|f| f["source_endpoint"] == ep.id && f["function"] == "light")
        {
            functions.push(json!({"source_endpoint":ep.id,"function":"on_off_light","evidence":"interviewed_standard_on_off_light"}));
        }
        if let Some(meter) = zigbee_devices::metering::Meter::standard(&ep) {
            // Calibration is evidence the interview cannot supply. A source needs
            // the documented minimum, maximum and maximum absolute error.
            let mut quantities = Vec::new();
            if meter.supports_watts() {
                quantities.extend(["ac_active_power", "ac_voltage"]);
            }
            if meter.supports_delivered_kwh() {
                quantities.push("cumulative_imported_energy");
            }
            for quantity in quantities {
                functions.push(json!({"source_endpoint":ep.id,"function":quantity,
                    "evidence":"interviewed_standard_meter_server",
                    "requires":["accuracy: documented minimum, maximum and fixed_max"]}));
            }
        }
        if crate::lighting::classify(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":"physical_lighting_services","evidence":"typed_values_writable_access_and_received_commands","ownership":"physical_device"}));
        }
        if let Some(cap) = crate::thermostat::classify_extended(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::Thermostat(cap),"evidence":"typed_thermostat_capabilities_limits_and_state","requires_identify":true}));
        }
        if let Some(sequence) = crate::fan::classify(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::Fan(sequence),"evidence":"interviewed_fan_mode_sequence","requires_identify":true}));
        }
        if let Some(kind) = crate::covers::classify(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::PositionAwareCover(kind),"evidence":"closed_loop_axis_and_motion_status"}));
        }
        let (maker, model) = identity.unwrap_or_default();
        for substance in crate::air::candidates(&ep, maker, model) {
            let evidence = if substance == matter_frontend::AirSubstance::Pm25Mass {
                "reviewed_pm25_mass_fingerprint"
            } else {
                "standard_concentration_server"
            };
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::Air(substance),"evidence":evidence}));
        }
        let motion = crate::motion::Decoder::resolve(&report, &ep, device, maker, model)?;
        if let Some(ref decoder) = motion {
            let evidence = if decoder.vibration() {
                "reviewed_vibration_profile: Matter has no vibration sensor, so occupancy clears after motion_hold_seconds (default 90)"
            } else {
                "reviewed_motion_profile_and_interview"
            };
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::Occupancy(decoder.technology()),
                "cluster":decoder.cluster(),"evidence":evidence}));
        }
        for cluster in [0x0406, zigbee_devices::ias::CLUSTER] {
            if cluster == 0x0406 && motion.is_some() {
                continue;
            }
            if let Some(kind) = crate::detectors::classify(&report, &ep, cluster)? {
                functions.push(json!({"source_endpoint":ep.id,"function":kind,"evidence":"interviewed_detector_type"}));
            }
        }
        for (cluster, kind) in [
            (0x402, "temperature"),
            (0x405, "humidity"),
            (0x403, "pressure"),
            (0x400, "illuminance"),
            (0x404, "flow"),
        ] {
            if ep.servers.contains(&cluster) {
                functions.push(json!({"source_endpoint":ep.id,"function":kind,"evidence":"interviewed_server"}));
            }
        }
        if let Some(kind) = crate::inputs::measurement(&report, &ep)
            && !ep.servers.contains(&(kind.cluster() as u16))
        {
            functions.push(json!({"source_endpoint":ep.id,"function":kind,"evidence":"analog_input_application_type"}));
        }
        if crate::barrier::classify(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":"barrier",
                "evidence":"interviewed_barrier_moving_state"}));
        }
        if let Some(p) = crate::pump::classify(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":"pump",
                "evidence":"interviewed_pump_limits","pump_features":p.features}));
        }
        if let Some(lock) = crate::door_lock::classify(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":"door_lock",
                "evidence":"interviewed_lock_at_network_security",
                "lock_type":lock.lock_type,"door_sensor":lock.door}));
        }
        if !ep.servers.contains(&6)
            && crate::binary_output::classify(&report, &ep) == Some(crate::binary_output::OUTPUT)
        {
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::Outlet,
                "evidence":"settable_binary_output_present_value"}));
        }
        if let Some(m) = crate::multistate::classify(&report, &ep) {
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::ModeSelect,
                "evidence":"settable_multistate_present_value","modes":m.definition.labels}));
        }
        if let Some(kind) = crate::inputs::detector(&report, &ep)
            && !ep.servers.contains(&zigbee_devices::ias::CLUSTER)
        {
            functions.push(json!({"source_endpoint":ep.id,"function":kind,"evidence":"binary_input_application_type"}));
        }
    }
    Ok(
        json!({"model":descriptor.model,"manufacturer":descriptor.manufacturer,"definitions":definitions,"functions":functions}),
    )
}
