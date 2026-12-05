//! Preserve level command direction and wait for a response from the bound lamp.
use crate::controls::{command_ack, read_attr, write_attr};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Member, Report},
};
use matter_frontend::{AttributePath, LevelAction, LevelCommand};
use std::time::Instant;
use zigbee_zcl::{
    Direction, Frame,
    cluster::{Command, LevelControl},
    foundation::Payload,
};

/// Dimmable plug-in device IDs are profile-specific. A client-only dimmer
/// switch and a generic level-controllable output are not evidence of a socket.
pub fn is_outlet(ep: &zigbee_devices::Endpoint<'_>, device_type: u16) -> bool {
    (1..=240).contains(&ep.id)
        && ep.servers.contains(&6)
        && ep.servers.contains(&8)
        && (matches!(
            (ep.profile, device_type),
            (0x0104, 0x010b) | (0xc05e, 0x0110)
        ) || zigbee_devices::outlet::Outlet::standard(ep, device_type)
            .is_some_and(|outlet| outlet.kind() == zigbee_devices::outlet::Kind::Outlet))
}

fn wire(action: LevelAction, on: bool, option_mask: u8, option_override: u8) -> Result<Vec<u8>> {
    let op = match action {
        LevelAction::To { level, transition } => {
            let transition_time = transition.unwrap_or(0xffff);
            if on {
                LevelControl::MoveToLevelWithOnOff {
                    level,
                    transition_time,
                    option_mask,
                    option_override,
                }
            } else {
                LevelControl::MoveToLevel {
                    level,
                    transition_time,
                    option_mask,
                    option_override,
                }
            }
        }
        LevelAction::Move {
            mode: move_mode,
            rate,
        } => {
            let rate = rate.unwrap_or(0xff);
            if on {
                LevelControl::MoveWithOnOff {
                    move_mode,
                    rate,
                    option_mask,
                    option_override,
                }
            } else {
                LevelControl::Move {
                    move_mode,
                    rate,
                    option_mask,
                    option_override,
                }
            }
        }
        LevelAction::Step {
            mode: step_mode,
            size: step_size,
            transition,
        } => {
            let transition_time = transition.unwrap_or(0xffff);
            if on {
                LevelControl::StepWithOnOff {
                    step_mode,
                    step_size,
                    transition_time,
                    option_mask,
                    option_override,
                }
            } else {
                LevelControl::Step {
                    step_mode,
                    step_size,
                    transition_time,
                    option_mask,
                    option_override,
                }
            }
        }
        LevelAction::Stop => {
            if on {
                LevelControl::StopWithOnOff {
                    option_mask,
                    option_override,
                }
            } else {
                LevelControl::Stop {
                    option_mask,
                    option_override,
                }
            }
        }
    };
    let command = Command::LevelControl(op);
    let mut frame = vec![1, 0, command.key().command]; // Cluster command, default response enabled.
    frame.extend(command.encode()?);
    Ok(frame)
}
const ATTRIBUTES: [(u16, u8); 5] = [(0, 0x20), (1, 0x21), (15, 0x18), (17, 0x20), (0x4000, 0x20)];

fn decode(attr: u16, ty: u8, b: &[u8]) -> Option<i32> {
    match (attr, ty, b) {
        (0 | 17, 0x20, [v]) => Some(i32::from(*v)),
        (0x4000, 0x20, [v]) => Some(i32::from(*v)),
        (1, 0x21, [lo, hi]) => Some(i32::from(u16::from_le_bytes([*lo, *hi]))),
        (15, 0x18, [v]) => Some(i32::from(v & 3)),
        _ => None,
    }
}
pub fn reports(ep: u16, body: &[u8]) -> Vec<(AttributePath, i32)> {
    let Ok(frame) = Frame::decode(body) else {
        return Vec::new();
    };
    if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() {
        return Vec::new();
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return Vec::new();
    };
    attrs
        .iter()
        .filter_map(|a| {
            decode(a.id, a.value.data_type().id(), a.value.as_bytes())
                .map(|v| ((ep, 8, u32::from(a.id)), v))
        })
        .collect()
}

async fn collect(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    attrs: &[(u16, u8)],
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Vec<crate::observed::Observation> {
    let mut values = Vec::new();
    for &(attr, ty) in attrs {
        if Instant::now() >= until {
            break;
        }
        if let Ok(bytes) = read_attr(
            radio,
            directory,
            member,
            peer,
            (8, attr, ty),
            seq,
            until,
            other,
        )
        .await
            && let Some(v) = decode(attr, ty, &bytes.value)
        {
            values.push(crate::observed::Observation::known(
                8,
                u32::from(attr),
                v,
                bytes.received,
            ))
        }
    }
    // Separate attribute reads are not a snapshot. A fade may finish between
    // CurrentLevel and RemainingTime: zero must be paired with a later level.
    if values
        .iter()
        .any(|value| value.attr == 0 && value.value.is_some())
        && values
            .iter()
            .any(|value| value.attr == 1 && value.value == Some(0))
    {
        values.retain(|value| value.attr != 0);
        if let Ok(reply) = read_attr(
            radio,
            directory,
            member,
            peer,
            (8, 0, 0x20),
            seq,
            until,
            other,
        )
        .await
            && let Some(value) = decode(0, 0x20, &reply.value)
        {
            values.push(crate::observed::Observation::known(
                8,
                0,
                value,
                reply.received,
            ));
        }
    }
    values
}
pub async fn refresh(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    startup: bool,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<crate::observed::Observation>> {
    let member = directory.resolve(radio, peer.0, seq, until, other).await?;
    Ok(collect(
        radio,
        directory,
        &member,
        peer,
        if startup {
            &ATTRIBUTES
        } else {
            &ATTRIBUTES[..4]
        },
        seq,
        until,
        other,
    )
    .await)
}
pub async fn read_startup(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<crate::observed::Observation>> {
    let member = directory.resolve(radio, peer.0, seq, until, other).await?;
    let reply = read_attr(
        radio,
        directory,
        &member,
        peer,
        (8, 0x4000, 0x20),
        seq,
        until,
        other,
    )
    .await?;
    let value = decode(0x4000, 0x20, &reply.value)
        .ok_or_else(|| anyhow::anyhow!("invalid physical startup level"))?;
    Ok(vec![crate::observed::Observation::known(
        8,
        0x4000,
        value,
        reply.received,
    )])
}
pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    quirk: Option<zigbee_devices::lighting::LightingQuirk>,
    op: LevelCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Vec<crate::observed::Observation>> {
    let member = directory.resolve(radio, peer.0, seq, until, other).await?;
    if let LevelCommand::Action {
        action,
        with_on_off,
        mask,
        overrides,
    } = op
    {
        let action = match (action, quirk) {
            (
                LevelAction::To {
                    level: 1,
                    transition,
                },
                Some(quirk),
            ) => {
                // The reviewed Innr family turns off at raw level one.
                let zigbee_devices::lighting::Setting::Brightness(level) =
                    quirk.combined_setting(true, 1, transition.is_some())?
                else {
                    anyhow::bail!("unexpected Innr brightness conversion")
                };
                LevelAction::To { level, transition }
            }
            _ => action,
        };
        let mut frame = wire(action, with_on_off, mask & 3, overrides & 3)?;
        command_ack(
            radio, directory, &member, peer, 8, &mut frame, seq, until, other, mutation,
        )
        .await?;
        // Acceptance may precede the final level by minutes. Only publish observations.
        // A slow read after acceptance must not turn an acknowledged mutation into a retryable timeout.
        let read_until = (Instant::now() + std::time::Duration::from_millis(800)).min(until);
        let mut values = collect(
            radio,
            directory,
            &member,
            peer,
            &ATTRIBUTES[..2],
            seq,
            read_until,
            other,
        )
        .await;
        if with_on_off
            && let Ok(b) = read_attr(
                radio,
                directory,
                &member,
                peer,
                (6, 0, 0x10),
                seq,
                read_until,
                other,
            )
            .await
            && let [v @ 0..=1] = b.value.as_slice()
        {
            values.push(crate::observed::Observation::known(
                6,
                0,
                i32::from(*v),
                b.received,
            ))
        }
        return Ok(values);
    }
    let (attr, ty, value) = match op {
        LevelCommand::Options(v) => (15, 0x18, v),
        LevelCommand::OnLevel(v) => (17, 0x20, v.unwrap_or(255)),
        LevelCommand::Startup(v) => (0x4000, 0x20, v.unwrap_or(255)),
        LevelCommand::Action { .. } => unreachable!(),
    };
    // Preserve Zigbee-only option flags on this lamp.
    let value = if attr == 15 {
        let old = read_attr(
            radio,
            directory,
            &member,
            peer,
            (8, attr, ty),
            seq,
            until,
            other,
        )
        .await?;
        let [old] = old.value.as_slice() else {
            anyhow::bail!("malformed level options")
        };
        (old & !3) | (value & 3)
    } else {
        value
    };
    write_attr(
        radio,
        directory,
        &member,
        peer,
        (8, attr, ty),
        &[value],
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let b = read_attr(
        radio,
        directory,
        &member,
        peer,
        (8, attr, ty),
        seq,
        until,
        other,
    )
    .await?;
    ensure!(b.value == [value], "lamp did not confirm level setting");
    Ok(vec![crate::observed::Observation::known(
        8,
        u32::from(attr),
        decode(attr, ty, &b.value).ok_or_else(|| anyhow::anyhow!("invalid level setting"))?,
        b.received,
    )])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_zero_replaces_old_data_and_zero_target_uses_one_command() {
        assert_eq!(decode(0, 0x20, &[0]), Some(0));
        assert_eq!(decode(17, 0x20, &[0]), Some(0));
        let frame = wire(
            LevelAction::To {
                level: 0,
                transition: Some(0),
            },
            true,
            0,
            0,
        )
        .unwrap();
        assert_eq!(frame, vec![1, 0, 4, 0, 0, 0, 0, 0]);
    }
    #[test]
    fn outlet_classifier_preserves_profile_and_physical_function() {
        let ha = zigbee_devices::Endpoint {
            id: 1,
            profile: 0x0104,
            servers: &[6, 8],
            clients: &[],
        };
        assert!(is_outlet(&ha, 0x010b));
        assert!(is_outlet(&ha, 0x0051));
        assert!(!is_outlet(&ha, 0x0101));
        assert!(!is_outlet(&ha, 0x0003));
        assert!(!is_outlet(&ha, 0x0110));
        let zll = zigbee_devices::Endpoint {
            profile: 0xc05e,
            ..ha
        };
        assert!(is_outlet(&zll, 0x0110));
        assert!(!is_outlet(&zll, 0x010b));
        let client = zigbee_devices::Endpoint {
            servers: &[],
            clients: &[6, 8],
            ..ha
        };
        assert!(!is_outlet(&client, 0x010b));
    }
}
