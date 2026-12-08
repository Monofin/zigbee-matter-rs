//! Identify exactly once. A default response confirms acceptance; the device supplies the timer.
use crate::controls::{command_ack, read_attr};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
};
use std::time::Instant;

fn effect_frame(effect: u8) -> Result<[u8; 5]> {
    ensure!(
        matches!(effect, 0 | 1 | 2 | 0x0b | 0xfe | 0xff),
        "reserved Identify effect"
    );
    Ok([1, 0, 0x40, effect, 0])
}

/// TriggerEffect is separate from IdentifyTime. The physical device owns the
/// effect and its completion; no host callback changes a light after shutdown.
pub(crate) async fn effect(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    effect: u8,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Vec<crate::observed::Observation>> {
    let mut frame = effect_frame(effect)?;
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    command_ack(
        radio, directory, &member, peer, 3, &mut frame, seq, until, other, mutation,
    )
    .await?;
    Ok(Vec::new())
}

pub(crate) async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    seconds: u16,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Vec<crate::observed::Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let started = Instant::now();
    let [lo, hi] = seconds.to_le_bytes();
    command_ack(
        radio,
        directory,
        &member,
        peer,
        3,
        &mut [1, 0, 0, lo, hi],
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let raw = read_attr(
        radio,
        directory,
        &member,
        peer,
        (3, 0, 0x21),
        seq,
        until,
        other,
    )
    .await?;
    let actual = u16::from_le_bytes(raw.value.as_slice().try_into()?);
    let elapsed = u16::try_from(started.elapsed().as_secs().saturating_add(1)).unwrap_or(u16::MAX);
    ensure!(
        actual <= seconds && actual >= seconds.saturating_sub(elapsed),
        "device did not confirm IdentifyTime"
    );
    Ok(vec![crate::observed::Observation::known(
        3,
        0,
        i32::from(actual),
        raw.received,
    )])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_standard_effect_uses_the_identify_command_and_default_variant() {
        for effect in [0, 1, 2, 0x0b, 0xfe, 0xff] {
            assert_eq!(effect_frame(effect).unwrap(), [1, 0, 0x40, effect, 0]);
        }
        for effect in [3, 10, 12, 253] {
            assert!(effect_frame(effect).is_err());
        }
    }
}
