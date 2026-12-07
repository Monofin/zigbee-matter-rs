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
        if let Some((maker, model)) = identity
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
        if crate::dimming::is_outlet(&ep, device) {
            functions.push(json!({"source_endpoint":ep.id,"function":"dimmable_outlet","evidence":"interviewed_outlet_and_level_control_server"}));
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
            functions.push(json!({"source_endpoint":ep.id,"function":matter_frontend::Kind::Occupancy(matter_frontend::Technology::Pir),
                "cluster":decoder.cluster(),"evidence":"reviewed_motion_profile_and_interview"}));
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
    }
    Ok(
        json!({"model":descriptor.model,"manufacturer":descriptor.manufacturer,"definitions":definitions,"functions":functions}),
    )
}
