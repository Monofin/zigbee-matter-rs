//! Native standard colour commands and reported state for interviewed Zigbee lights.
use crate::controls::{command_ack, exchange, read_attr, write_attr};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Member, Report},
    interview_log::{AttributeResult, InterviewReport, Observation},
};
use matter_frontend::{AttributePath, ColorCommand, ColorFeatures, ColorLimits};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use zigbee_devices::Endpoint;
use zigbee_zcl::{
    Direction, Frame,
    attributes::Status,
    cluster::{ColorControl, Command},
    foundation::Payload,
};

const CLUSTER: u16 = 0x300;
#[cfg(test)]
pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<ColorLimits> {
    let features = classify_features(report, ep)?;
    (!features.hue_saturation && !features.xy && features.startup_temperature)
        .then_some(features.temperature)
        .flatten()
}
pub fn classify_features(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<ColorFeatures> {
    if !report.finished
        || !(1..=240).contains(&ep.id)
        || !matches!(ep.profile, 0x104 | 0xc05e)
        || ![6, 8, CLUSTER].iter().all(|cl| ep.servers.contains(cl))
    {
        return None;
    }
    let word = |id, ty| {
        let mut proof = None;
        for entry in &report.entries {
            if let Observation::Attribute {
                endpoint,
                cluster,
                attribute,
                result: AttributeResult::Value { data_type, bytes },
                ..
            } = &entry.observation
                && *endpoint == ep.id
                && *cluster == CLUSTER
                && *attribute == id
            {
                if *data_type != ty {
                    return None;
                }
                let v = u16::from_le_bytes(bytes.as_slice().try_into().ok()?);
                if proof.replace(v).is_some_and(|old| old != v) {
                    return None;
                }
            }
        }
        proof
    };
    let capabilities = word(0x400a, 0x19)?;
    if capabilities & !0x1f != 0 {
        return None;
    }
    let hue_saturation = capabilities & 1 != 0;
    let enhanced_hue = capabilities & 2 != 0;
    if enhanced_hue && !hue_saturation {
        return None;
    }
    let xy = capabilities & 8 != 0;
    let temperature = if capabilities & 0x10 != 0 {
        (|| {
            let min_mireds = word(0x400b, 0x21)?;
            let max_mireds = word(0x400c, 0x21)?;
            // CoupleColorTempToLevelMinMireds is often absent or zero on Tuya,
            // GLEDOPTO and IKEA lamps; the Matter side then serves the physical
            // minimum, which is always a valid coupling floor.
            if min_mireds == 0 || min_mireds > max_mireds || max_mireds > 0xfeff {
                return None;
            }
            Some(ColorLimits {
                min_mireds,
                max_mireds,
            })
        })()
    } else {
        None
    };
    let startup_temperature = temperature.is_some_and(|limits| {
        word(0x4010, 0x21)
            .is_some_and(|v| v == 0xffff || (limits.min_mireds..=limits.max_mireds).contains(&v))
    });
    (hue_saturation || xy || temperature.is_some()).then_some(ColorFeatures {
        hue_saturation,
        enhanced_hue,
        xy,
        temperature,
        startup_temperature,
    })
}

fn status(features: ColorFeatures, settings: bool) -> Vec<(u16, u8)> {
    let mut attrs = Vec::new();
    if features.hue_saturation {
        attrs.extend([(0, 0x20), (1, 0x20)]);
    }
    if features.enhanced_hue {
        attrs.extend([(0x4000, 0x21), (0x4001, 0x30)]);
    }
    if features.xy {
        attrs.extend([(3, 0x21), (4, 0x21)]);
    }
    if features.temperature.is_some() {
        attrs.push((7, 0x21));
    }
    if features.hue_saturation || features.xy {
        attrs.push((8, 0x30));
    }
    attrs.push((2, 0x21));
    if settings {
        attrs.push((15, 0x18));
        if features.temperature.is_some() {
            attrs.push((0x400d, 0x21));
        }
        if features.startup_temperature {
            attrs.push((0x4010, 0x21));
        }
    }
    attrs
}
fn decode(features: ColorFeatures, attr: u16, ty: u8, bytes: &[u8]) -> Option<i32> {
    match (attr, ty, bytes) {
        (0 | 1, 0x20, [v]) if features.hue_saturation => {
            Some(if *v == 255 { -1 } else { i32::from(*v) })
        }
        (3 | 4, 0x21, [a, b]) if features.xy => {
            let v = u16::from_le_bytes([*a, *b]);
            Some(if v > 0xfeff { -1 } else { i32::from(v) })
        }
        (0x4000, 0x21, [a, b]) if features.enhanced_hue => {
            Some(i32::from(u16::from_le_bytes([*a, *b])))
        }
        (0x4001, 0x30, [3]) if features.hue_saturation => {
            Some(if features.enhanced_hue { 3 } else { 0 })
        }
        (8 | 0x4001, 0x30, [mode]) => Some(
            if match mode {
                0 => features.hue_saturation,
                1 => features.xy,
                2 => features.temperature.is_some(),
                _ => false,
            } {
                i32::from(*mode)
            } else {
                -1
            },
        ),
        (2, 0x21, [a, b]) => Some(i32::from(u16::from_le_bytes([*a, *b]))),
        (7 | 0x400d | 0x4010, 0x21, [a, b]) => {
            let limits = features.temperature?;
            let v = u16::from_le_bytes([*a, *b]);
            Some(
                if (limits.min_mireds..=limits.max_mireds).contains(&v)
                    || attr == 0x4010 && v == 0xffff
                {
                    i32::from(v)
                } else {
                    -1
                },
            )
        }
        (0xf, 0x18, [b]) => Some(i32::from(b & 1)),
        _ => None,
    }
}
pub fn reports(
    ep: u16,
    features: impl Into<ColorFeatures>,
    body: &[u8],
) -> Vec<(AttributePath, i32)> {
    let features = features.into();
    let Ok(frame) = Frame::decode(body) else {
        return Vec::new();
    };
    if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() {
        return Vec::new();
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return Vec::new();
    };
    let mut values: Vec<_> = attrs
        .iter()
        .filter_map(|a| {
            decode(features, a.id, a.value.data_type().id(), a.value.as_bytes())
                .map(|v| ((ep, u32::from(CLUSTER), u32::from(a.id)), v))
        })
        .collect();
    normalize_modes(features, &mut values);

    values
}
fn normalize_modes(features: ColorFeatures, values: &mut Vec<(AttributePath, i32)>) {
    let ordinary = values.iter().find(|((_, _, a), _)| *a == 8).copied();
    let enhanced = values.iter().find(|((_, _, a), _)| *a == 0x4001).copied();
    if let (Some((path, a)), Some((_, b))) = (ordinary, enhanced) {
        if a != if b == 3 { 0 } else { b } {
            values.retain(|((_, _, attr), _)| !matches!(attr, 8 | 0x4001));
            values.extend([((path.0, path.1, 8), -1), ((path.0, path.1, 0x4001), -1)]);
        }
    } else if let Some((path, value)) = enhanced {
        values.push(((path.0, path.1, 8), if value == 3 { 0 } else { value }));
    } else if let Some((path, value)) = ordinary {
        if !features.enhanced_hue || value != 0 {
            values.push(((path.0, path.1, 0x4001), value));
        } else {
            values.push(((path.0, path.1, 0x4001), -1));
        }
    }
}

async fn collect(
    radio: &mut Ezsp<'_>,
    dir: &Directory,
    member: &Member,
    peer: (u64, u8),
    features: ColorFeatures,
    attrs: &[(u16, u8)],
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Vec<crate::observed::Observation> {
    let mut values = Vec::new();
    // Six scalar attributes keep each secured APS response unfragmented.
    // Preserve each response's radio timestamp; the last batch is not a clock
    // for the first one. A malformed batch cannot leak a valid-looking prefix.
    for batch in attrs.chunks(6) {
        if Instant::now() >= until {
            break;
        }
        if let Ok(observed) =
            read_batch(radio, dir, member, peer, features, batch, seq, until, other).await
        {
            values.extend(observed);
        }
    }
    // Reads are sequential, not a snapshot. Re-read every changing coordinate
    // after RemainingTime reaches zero so an intermediate colour is not final.
    if values.iter().any(|v| v.attr == 2 && v.value == Some(0)) {
        let changing: Vec<_> = attrs
            .iter()
            .copied()
            .filter(|(a, _)| matches!(a, 0 | 1 | 3 | 4 | 7 | 8 | 0x4000 | 0x4001))
            .collect();
        values.retain(|v| !changing.iter().any(|(a, _)| u32::from(*a) == v.attr));
        for batch in changing.chunks(6) {
            if Instant::now() >= until {
                break;
            }
            if let Ok(observed) =
                read_batch(radio, dir, member, peer, features, batch, seq, until, other).await
            {
                values.extend(observed);
            }
        }
    }

    // Ordinary mode0 cannot tell us whether an EHUE peer is using mode0 or3.
    // Keep independent physical mode timestamps; synthesize only exact aliases.
    if !features.enhanced_hue {
        if let Some(mode) = values.iter().find(|v| v.attr == 8).cloned() {
            values.push(crate::observed::Observation {
                attr: 0x4001,
                ..mode
            });
        }
    }

    let ordinary = values.iter().find(|v| v.attr == 8).and_then(|v| v.value);
    let enhanced = values
        .iter()
        .find(|v| v.attr == 0x4001)
        .and_then(|v| v.value);
    if let (Some(a), Some(b)) = (ordinary, enhanced) {
        if a != if b == 3 { 0 } else { b } {
            for value in &mut values {
                if matches!(value.attr, 8 | 0x4001) {
                    value.value = None;
                }
            }
        }
    }

    values
}
fn decode_batch(
    features: ColorFeatures,
    requested: &[(u16, u8)],
    body: &[u8],
) -> Result<BTreeMap<u16, Option<i32>>> {
    ensure!(
        !requested.is_empty() && requested.len() <= 6,
        "invalid colour read batch size"
    );
    let mut bytes = vec![0x18, 0, 1];
    bytes.extend_from_slice(body);
    let frame = Frame::decode(&bytes)?;
    let Payload::ReadAttributesResponse(records) = Payload::decode(frame)? else {
        anyhow::bail!("unexpected colour read response");
    };
    ensure!(
        records.len() == requested.len(),
        "colour response omitted or added fields"
    );
    let mut values = BTreeMap::new();
    for record in records {
        let Some(&(_, ty)) = requested.iter().find(|(id, _)| *id == record.id) else {
            anyhow::bail!("unrequested colour attribute");
        };
        let value = match record.result {
            Status::Success(value) => {
                ensure!(
                    value.data_type().id() == ty,
                    "unexpected colour attribute type"
                );
                let raw = decode(features, record.id, ty, value.as_bytes())
                    .ok_or_else(|| anyhow::anyhow!("invalid colour attribute width or feature"))?;
                (raw >= 0).then_some(raw)
            }
            _ => None,
        };
        ensure!(
            values.insert(record.id, value).is_none(),
            "duplicate colour attribute"
        );
    }
    Ok(values)
}
async fn read_batch(
    radio: &mut Ezsp<'_>,
    dir: &Directory,
    member: &Member,
    peer: (u64, u8),
    features: ColorFeatures,
    attrs: &[(u16, u8)],
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<crate::observed::Observation>> {
    let mut frame = vec![0x10, 0, 0];
    for &(attr, _) in attrs {
        frame.extend(attr.to_le_bytes());
    }
    let reply = exchange(
        radio, dir, member, peer, CLUSTER, &mut frame, 1, seq, until, other,
    )
    .await?;
    Ok(decode_batch(features, attrs, &reply.value)?
        .into_iter()
        .map(|(attr, value)| crate::observed::Observation {
            cluster: u32::from(CLUSTER),
            attr: u32::from(attr),
            value: value.map(i64::from),
            received: reply.received,
        })
        .collect())
}

pub async fn refresh(
    radio: &mut Ezsp<'_>,
    dir: &mut Directory,
    peer: (u64, u8),
    features: impl Into<ColorFeatures>,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<crate::observed::Observation>> {
    let features = features.into();
    let m = dir.resolve(radio, peer.0, seq, until, other).await?;
    Ok(collect(
        radio,
        dir,
        &m,
        peer,
        features,
        &status(features, true),
        seq,
        until,
        other,
    )
    .await)
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    dir: &mut Directory,
    peer: (u64, u8),
    features: impl Into<ColorFeatures>,
    op: ColorCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Vec<crate::observed::Observation>> {
    let features = features.into();
    if let ColorCommand::Startup(value) = op {
        ensure!(
            features.startup_temperature,
            "startup colour temperature is unavailable"
        );
        let limits = features
            .temperature
            .ok_or_else(|| anyhow::anyhow!("colour temperature is not supported"))?;
        ensure!(
            value.is_none_or(|v| (limits.min_mireds..=limits.max_mireds).contains(&v)),
            "invalid startup colour temperature"
        );
    }
    let member = dir.resolve(radio, peer.0, seq, until, other).await?;
    let limits = || {
        features
            .temperature
            .ok_or_else(|| anyhow::anyhow!("colour temperature is not supported"))
    };
    let bounds = |min: u16, max: u16| -> Result<(u16, u16)> {
        let limits = limits()?;
        let min = min.max(limits.min_mireds);
        let max = if max == 0 {
            limits.max_mireds
        } else {
            max.min(limits.max_mireds)
        };
        ensure!(min <= max, "colour temperature range is empty");
        Ok((min, max))
    };
    let command = match op {
        ColorCommand::EnhancedHueTo {
            hue,
            direction,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.enhanced_hue && direction <= 3,
                "invalid enhanced hue command"
            );
            ColorControl::EnhancedMoveToHue {
                enhanced_hue: hue,
                direction,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::EnhancedHueMove {
            mode,
            rate,
            mask,
            overrides,
        } => {
            ensure!(
                features.enhanced_hue && matches!(mode, 0 | 1 | 3),
                "invalid enhanced hue move"
            );
            ColorControl::EnhancedMoveHue {
                move_mode: mode,
                rate,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::EnhancedHueStep {
            mode,
            size,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.enhanced_hue && matches!(mode, 1 | 3),
                "invalid enhanced hue step"
            );
            ColorControl::EnhancedStepHue {
                step_mode: mode,
                step_size: size,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::EnhancedHueSaturation {
            hue,
            saturation,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.enhanced_hue && saturation < 255,
                "invalid enhanced hue/saturation"
            );
            ColorControl::EnhancedMoveToHueAndSaturation {
                enhanced_hue: hue,
                saturation,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::HueTo {
            hue,
            direction,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.hue_saturation && hue < 255 && direction <= 3,
                "invalid hue command"
            );
            ColorControl::MoveToHue {
                hue,
                direction,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::HueMove {
            mode,
            rate,
            mask,
            overrides,
        } => {
            ensure!(
                features.hue_saturation && matches!(mode, 0 | 1 | 3),
                "invalid hue move"
            );
            ColorControl::MoveHue {
                move_mode: mode,
                rate,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::HueStep {
            mode,
            size,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.hue_saturation && matches!(mode, 1 | 3),
                "invalid hue step"
            );
            ColorControl::StepHue {
                step_mode: mode,
                step_size: size,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::SaturationTo {
            saturation,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.hue_saturation && saturation < 255,
                "invalid saturation command"
            );
            ColorControl::MoveToSaturation {
                saturation,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::SaturationMove {
            mode,
            rate,
            mask,
            overrides,
        } => {
            ensure!(
                features.hue_saturation && matches!(mode, 0 | 1 | 3),
                "invalid saturation move"
            );
            ColorControl::MoveSaturation {
                move_mode: mode,
                rate,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::SaturationStep {
            mode,
            size,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.hue_saturation && matches!(mode, 1 | 3),
                "invalid saturation step"
            );
            ColorControl::StepSaturation {
                step_mode: mode,
                step_size: size,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::HueSaturation {
            hue,
            saturation,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.hue_saturation && hue < 255 && saturation < 255,
                "invalid hue/saturation command"
            );
            ColorControl::MoveToHueAndSaturation {
                hue,
                saturation,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::XyTo {
            x,
            y,
            time,
            mask,
            overrides,
        } => {
            ensure!(
                features.xy && x <= 0xfeff && y <= 0xfeff,
                "invalid XY command"
            );
            ColorControl::MoveToColor {
                color_x: x,
                color_y: y,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::XyMove {
            x,
            y,
            mask,
            overrides,
        } => {
            ensure!(features.xy, "XY unsupported");
            ColorControl::MoveColor {
                rate_x: x,
                rate_y: y,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::XyStep {
            x,
            y,
            time,
            mask,
            overrides,
        } => {
            ensure!(features.xy, "XY unsupported");
            ColorControl::StepColor {
                step_x: x,
                step_y: y,
                transition_time: time,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::To {
            mireds,
            time,
            mask,
            overrides,
        } => ColorControl::MoveToColorTemperature {
            color_temperature: mireds.clamp(limits()?.min_mireds, limits()?.max_mireds),
            transition_time: time,
            options_mask: mask & 1,
            options_override: overrides & 1,
        },
        ColorCommand::Stop { mask, overrides } => ColorControl::StopMoveStep {
            options_mask: mask & 1,
            options_override: overrides & 1,
        },
        ColorCommand::Move {
            mode,
            rate,
            min,
            max,
            mask,
            overrides,
        } => {
            let (min, max) = bounds(min, max)?;
            ColorControl::MoveColorTemperature {
                move_mode: mode,
                rate,
                color_temperature_minimum: min,
                color_temperature_maximum: max,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::Step {
            mode,
            size,
            time,
            min,
            max,
            mask,
            overrides,
        } => {
            let (min, max) = bounds(min, max)?;
            ColorControl::StepColorTemperature {
                step_mode: mode,
                step_size: size,
                transition_time: time,
                color_temperature_minimum: min,
                color_temperature_maximum: max,
                options_mask: mask & 1,
                options_override: overrides & 1,
            }
        }
        ColorCommand::Options(_) | ColorCommand::Startup(_) => {
            let (attr, ty, b) = match op {
                ColorCommand::Options(value) => {
                    let b = read_attr(
                        radio,
                        dir,
                        &member,
                        peer,
                        (CLUSTER, 15, 0x18),
                        seq,
                        until,
                        other,
                    )
                    .await?;
                    let [old] = b.value.as_slice() else {
                        anyhow::bail!("malformed colour options")
                    };
                    (15, 0x18, vec![old & !1 | (value & 1)])
                }
                ColorCommand::Startup(value) => {
                    (0x4010, 0x21, value.unwrap_or(0xffff).to_le_bytes().to_vec())
                }
                _ => unreachable!(),
            };
            write_attr(
                radio,
                dir,
                &member,
                peer,
                (CLUSTER, attr, ty),
                &b,
                seq,
                until,
                other,
                mutation,
            )
            .await?;
            let confirmed = read_attr(
                radio,
                dir,
                &member,
                peer,
                (CLUSTER, attr, ty),
                seq,
                until,
                other,
            )
            .await?;
            ensure!(confirmed.value == b, "colour setting did not read back");
            return Ok(vec![crate::observed::Observation::known(
                u32::from(CLUSTER),
                u32::from(attr),
                decode(features, attr, ty, &b)
                    .ok_or_else(|| anyhow::anyhow!("invalid colour setting"))?,
                confirmed.received,
            )]);
        }
    };
    let cmd = Command::ColorControl(command);
    let mut frame = vec![1, 0, cmd.key().command];
    frame.extend(cmd.encode()?);
    command_ack(
        radio, dir, &member, peer, CLUSTER, &mut frame, seq, until, other, mutation,
    )
    .await?;
    Ok(collect(
        radio,
        dir,
        &member,
        peer,
        features,
        &status(features, false),
        seq,
        (Instant::now() + Duration::from_millis(800)).min(until),
        other,
    )
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    #[test]
    fn colour_modes_preserve_wire_types_and_unknown_values() {
        let features = ColorFeatures {
            hue_saturation: true,
            enhanced_hue: false,
            xy: true,
            temperature: Some(ColorLimits {
                min_mireds: 153,
                max_mireds: 500,
            }),
            startup_temperature: true,
        };
        assert_eq!(features.bits(), 25);
        for (attr, ty, bytes, expected) in [
            (0, 0x20, vec![254], 254),
            (1, 0x20, vec![255], -1),
            (3, 0x21, vec![0x10, 0x27], 10000),
            (4, 0x21, vec![255, 255], -1),
            (8, 0x30, vec![1], 1),
            (0x4001, 0x30, vec![3], 0),
            (7, 0x21, vec![0, 0], -1),
        ] {
            assert_eq!(decode(features, attr, ty, &bytes), Some(expected));
        }
        assert_eq!(decode(features, 0, 0x21, &[1, 0]), None);
        let xy = ColorFeatures {
            hue_saturation: false,
            enhanced_hue: false,
            xy: true,
            temperature: None,
            startup_temperature: false,
        };
        assert_eq!(decode(xy, 0, 0x20, &[42]), None);
        assert_eq!(decode(xy, 8, 0x30, &[0]), Some(-1));
        assert!(
            !status(xy, true)
                .iter()
                .any(|(attr, _)| matches!(attr, 0 | 1 | 7 | 0x4010))
        );
        let malformed = [0x18, 1, 10, 0, 0, 0x20, 42, 3, 0, 0x21, 1];
        assert!(reports(2, features, &malformed).is_empty());
        assert_eq!(
            reports(2, features, &[0x18, 1, 10, 8, 0, 0x30, 1]),
            vec![((2, 0x300, 8), 1), ((2, 0x300, 0x4001), 1)]
        );
        assert_eq!(
            reports(2, features, &[0x18, 1, 10, 8, 0, 0x30, 1, 1, 0x40, 0x30, 3]),
            vec![((2, 0x300, 8), -1), ((2, 0x300, 0x4001), -1)]
        );
    }

    #[test]
    fn native_enhanced_hue_has_independent_mode_and_unsigned_sixteen_bit_state() {
        let features = ColorFeatures {
            hue_saturation: true,
            enhanced_hue: true,
            xy: true,
            temperature: None,
            startup_temperature: false,
        };
        assert_eq!(decode(features, 0x4000, 0x21, &[255, 255]), Some(65535));
        assert_eq!(decode(features, 0x4001, 0x30, &[3]), Some(3));
        let report = [
            0x18, 1, 10, 0, 0x40, 0x21, 0, 0x80, 8, 0, 0x30, 0, 1, 0x40, 0x30, 3,
        ];
        let values = reports(2, features, &report);
        assert!(values.contains(&((2, 0x300, 0x4000), 32768)));
        assert!(values.contains(&((2, 0x300, 8), 0)));
        assert!(values.contains(&((2, 0x300, 0x4001), 3)));
        // An ordinary HS report alone cannot manufacture enhanced-mode proof.
        let partial = reports(2, features, &[0x18, 2, 10, 8, 0, 0x30, 0]);
        assert!(partial.contains(&((2, 0x300, 0x4001), -1)));
        let command = Command::ColorControl(ColorControl::EnhancedMoveToHueAndSaturation {
            enhanced_hue: 0x1234,
            saturation: 80,
            transition_time: 10,
            options_mask: 1,
            options_override: 1,
        });
        assert_eq!(command.key().command, 0x43);
        assert_eq!(command.encode().unwrap(), vec![0x34, 0x12, 80, 10, 0, 1, 1]);
    }

    #[test]
    fn full_colour_exposes_native_enhanced_hue_without_claiming_loop_features() {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[6, 8, CLUSTER],
            clients: &[],
        };
        let report = InterviewReport {
            finished: true,
            entries: vec![
                reading(1, 0x400a, 0x19, 0x1f),
                reading(1, 0x400b, 0x21, 153),
                reading(1, 0x400c, 0x21, 500),
                reading(1, 0x400d, 0x21, 153),
                reading(1, 0x4010, 0x21, 0xffff),
            ],
        };
        let features = classify_features(&report, &ep).unwrap();
        assert!(features.hue_saturation && features.xy);
        assert_eq!(features.bits(), 27);
        assert!(classify(&report, &ep).is_none());
        let xy = InterviewReport {
            finished: true,
            entries: vec![reading(1, 0x400a, 0x19, 8)],
        };
        assert_eq!(
            classify_features(&xy, &ep),
            Some(ColorFeatures {
                hue_saturation: false,
                enhanced_hue: false,
                xy: true,
                temperature: None,
                startup_temperature: false
            })
        );
    }
    #[test]
    fn temperature_does_not_need_a_physical_coupling_floor() {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[6, 8, CLUSTER],
            clients: &[],
        };
        let mut report = InterviewReport {
            finished: true,
            entries: vec![
                reading(1, 0x400a, 0x19, 25),
                reading(1, 0x400b, 0x21, 153),
                reading(1, 0x400c, 0x21, 500),
                reading(1, 0x4010, 0x21, 65535),
            ],
        };
        // Tuya, GLEDOPTO and IKEA lamps often omit CoupleColorTempToLevelMinMireds.
        let partial = classify_features(&report, &ep).unwrap();
        assert!(partial.hue_saturation && partial.xy && partial.temperature.is_some());
        report.entries.push(reading(1, 0x400d, 0x21, 0));
        assert!(
            classify_features(&report, &ep)
                .unwrap()
                .temperature
                .is_some()
        );
        report.entries.pop();
        report.entries.push(reading(1, 0x400d, 0x21, 180));
        let full = classify_features(&report, &ep).unwrap();
        assert!(full.temperature.is_some());
        assert_eq!(decode(full, 0x400d, 0x21, &180u16.to_le_bytes()), Some(180));
        assert_eq!(
            decode(full, 0x400d, 0x21, &65535u16.to_le_bytes()),
            Some(-1)
        );
        assert!(status(full, true).contains(&(0x400d, 0x21)));
    }
    #[test]
    fn batched_colour_reads_require_complete_unique_typed_records() {
        let features = ColorFeatures {
            hue_saturation: true,
            enhanced_hue: false,
            xy: true,
            temperature: None,
            startup_temperature: false,
        };
        let requested = [(0, 0x20), (1, 0x20)];
        assert_eq!(
            decode_batch(
                features,
                &requested,
                &[0, 0, 0, 0x20, 42, 1, 0, 0, 0x20, 80]
            )
            .unwrap(),
            [(0, Some(42)), (1, Some(80))].into()
        );
        assert_eq!(
            decode_batch(features, &requested, &[0, 0, 0, 0x20, 255, 1, 0, 0x86]).unwrap(),
            [(0, None), (1, None)].into()
        );
        for body in [
            vec![0, 0, 0, 0x20, 42],
            vec![0, 0, 0, 0x20, 42, 0, 0, 0, 0x20, 80],
            vec![0, 0, 0, 0x21, 42, 0, 1, 0, 0, 0x20, 80],
            vec![0, 0, 0, 0x20, 42, 3, 0, 0, 0x21, 80, 0],
            vec![0, 0, 0, 0x20, 42, 1, 0, 0, 0x20],
        ] {
            assert!(decode_batch(features, &requested, &body).is_err());
        }
    }

    fn reading(endpoint: u8, id: u16, ty: u8, value: u16) -> Entry {
        Entry {
            unix_ms: 0,
            observation: Observation::Attribute {
                sequence: 1,
                endpoint,
                cluster: CLUSTER,
                attribute: id,
                result: AttributeResult::Value {
                    data_type: ty,
                    bytes: value.to_le_bytes().to_vec(),
                },
            },
        }
    }

    #[test]
    fn require_consistent_capabilities_bounds_and_startup_on_the_same_endpoint() {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[6, 8, CLUSTER],
            clients: &[],
        };
        let mut report = InterviewReport {
            finished: true,
            entries: vec![
                reading(1, 0x400a, 0x19, 0x10),
                reading(1, 0x400b, 0x21, 153),
                reading(1, 0x400c, 0x21, 500),
                reading(1, 0x400d, 0x21, 180),
            ],
        };
        assert_eq!(classify(&report, &ep), None);
        report.entries.push(reading(2, 0x4010, 0x21, 0xffff));
        assert_eq!(classify(&report, &ep), None);
        report.entries.push(reading(1, 0x4010, 0x21, 0xffff));
        assert_eq!(
            classify(&report, &ep),
            Some(ColorLimits {
                min_mireds: 153,
                max_mireds: 500
            })
        );
        for contradictory in [
            reading(1, 0x400a, 0x19, 0x11),
            reading(1, 0x400b, 0x21, 530),
            reading(1, 0x400c, 0x19, 500),
        ] {
            report.entries.push(contradictory);
            assert_eq!(classify(&report, &ep), None);
            report.entries.pop();
        }
    }
}
