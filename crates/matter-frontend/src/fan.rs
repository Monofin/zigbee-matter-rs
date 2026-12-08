//! Standard Zigbee fan sequences projected through Matter mode/percent controls.
//! Percent ranges use the pinned Matter implementation's standard helpers.
use crate::{Kind, Operation, Samples, power::dispatch};
use rs_matter::{
    dm::{
        Cluster, Dataver, HandlerContext, InvokeContext, LifecycleOp, ReadContext, WriteContext,
        clusters::{
            app::fan_control::{mode_of_percent, percent_of_mode},
            decl::fan_control as fan,
        },
    },
    error::{Error, ErrorCode},
    persist::{Persist, VENDOR_KEYS_START},
    tlv::Nullable,
    with,
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, watch};

const INTENTS_KEY: u16 = VENDOR_KEYS_START + 2;

pub(crate) fn load_intents(
    kv: impl rs_matter::persist::KvBlobStoreAccess,
) -> Result<BTreeMap<u16, u8>, Error> {
    Ok(Persist::strict(kv)
        .load(INTENTS_KEY, |buf| {
            if buf.first() != Some(&1) || (buf.len() - 1) % 3 != 0 {
                return Err(ErrorCode::InvalidData.into());
            }
            let mut values = BTreeMap::new();
            for entry in buf[1..].chunks_exact(3) {
                let ep = u16::from_le_bytes([entry[0], entry[1]]);
                if entry[2] > 100 || values.insert(ep, entry[2]).is_some() {
                    return Err(ErrorCode::InvalidData.into());
                }
            }
            Ok(values)
        })?
        .unwrap_or_default())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FanSequence {
    LowMediumHigh,
    LowHigh,
    LowMediumHighAuto,
    LowHighAuto,
    OnAuto,
}
impl FanSequence {
    pub fn wire(self) -> u8 {
        match self {
            Self::LowMediumHigh => 0,
            Self::LowHigh => 1,
            Self::LowMediumHighAuto => 2,
            Self::LowHighAuto => 3,
            Self::OnAuto => 4,
        }
    }
    pub fn valid_mode(self, mode: u8) -> bool {
        matches!(mode, 0 | 3)
            || (mode == 1 && self != Self::OnAuto)
            || (mode == 2 && matches!(self, Self::LowMediumHigh | Self::LowMediumHighAuto))
            || (mode == 5 && self.auto())
    }
    pub fn auto(self) -> bool {
        matches!(
            self,
            Self::LowMediumHighAuto | Self::LowHighAuto | Self::OnAuto
        )
    }
    /// Zigbee's Off/On/Auto uses mode 4 where Matter uses the High mode.
    pub fn from_wire(self, value: u8) -> Option<u8> {
        let value = if self == Self::OnAuto {
            match value {
                0 => 0,
                4 => 3,
                5 => 5,
                _ => return None,
            }
        } else {
            value
        };
        self.valid_mode(value).then_some(value)
    }
    pub fn to_wire(self, value: u8) -> Option<u8> {
        self.valid_mode(value)
            .then_some(if self == Self::OnAuto && value == 3 {
                4
            } else {
                value
            })
    }
    pub(crate) fn metadata(self) -> Cluster<'static> {
        <Fan<'static> as fan::ClusterAsyncHandler>::CLUSTER.with_features(if self.auto() {
            fan::Feature::AUTO.bits()
        } else {
            0
        })
    }
    fn matter(self) -> fan::FanModeSequenceEnum {
        match self {
            Self::LowMediumHigh => fan::FanModeSequenceEnum::OffLowMedHigh,
            Self::LowHigh => fan::FanModeSequenceEnum::OffLowHigh,
            Self::LowMediumHighAuto => fan::FanModeSequenceEnum::OffLowMedHighAuto,
            Self::LowHighAuto => fan::FanModeSequenceEnum::OffLowHighAuto,
            Self::OnAuto => fan::FanModeSequenceEnum::OffHighAuto,
        }
    }
    pub fn mode(self, percent: u8) -> u8 {
        mode_of_percent(self.matter(), percent) as u8
    }
    fn percent(self, mode: u8) -> Result<u8, Error> {
        percent_of_mode(self.matter(), mode_enum(mode)?).ok_or(ErrorCode::InvalidState.into())
    }
}
fn mode_enum(mode: u8) -> Result<fan::FanModeEnum, Error> {
    Ok(match mode {
        0 => fan::FanModeEnum::Off,
        1 => fan::FanModeEnum::Low,
        2 => fan::FanModeEnum::Medium,
        3 => fan::FanModeEnum::High,
        5 => fan::FanModeEnum::Auto,
        _ => return Err(ErrorCode::InvalidState.into()),
    })
}

pub(crate) struct Fan<'a> {
    pub kinds: &'a BTreeMap<u16, Kind>,
    pub input: watch::Receiver<Samples>,
    pub requests: crate::Commands,
    pub freshness: Duration,
    pub version: Dataver,
    pub intents: RefCell<BTreeMap<u16, u8>>,
    pub writing: Mutex<()>,
}
impl Fan<'_> {
    fn sequence(&self, ep: u16) -> Result<FanSequence, Error> {
        match self.kinds.get(&ep) {
            Some(Kind::Fan(seq)) => Ok(*seq),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
    fn observed(&self, ep: u16) -> Result<(u8, Option<u8>), Error> {
        let seq = self.sequence(ep)?;
        let input = self.input.borrow();
        let mode = crate::validity::value(
            (ep, 0x202, 0),
            &input,
            self.kinds,
            Instant::now(),
            self.freshness,
        )
        .and_then(|v| u8::try_from(v).ok())
        .filter(|m| seq.valid_mode(*m))
        .ok_or(ErrorCode::InvalidState)?;
        if mode == 5 {
            return Ok((mode, None));
        }
        let percent = self
            .intents
            .borrow()
            .get(&ep)
            .copied()
            .filter(|p| seq.mode(*p) == mode)
            .unwrap_or(seq.percent(mode)?);
        Ok((mode, Some(percent)))
    }
    fn save(&self, ctx: &impl HandlerContext, values: &BTreeMap<u16, u8>) -> Result<(), Error> {
        Persist::strict(ctx.kv()).store(INTENTS_KEY, |buf| {
            let size = 1 + values.len() * 3;
            if size > buf.len() {
                return Err(ErrorCode::BufferTooSmall.into());
            }
            buf[0] = 1;
            for (entry, (&ep, &percent)) in buf[1..size].chunks_exact_mut(3).zip(values) {
                entry[..2].copy_from_slice(&ep.to_le_bytes());
                entry[2] = percent;
            }
            Ok(Some(size))
        })
    }
    async fn set(&self, ctx: impl WriteContext, percent: u8) -> Result<(), Error> {
        if percent > 100 {
            return Err(ErrorCode::ConstraintError.into());
        }
        let ep = ctx.attr().endpoint_id;
        let mode = self.sequence(ep)?.mode(percent);
        self.set_mode(ctx, mode, Some(percent)).await
    }
    async fn set_mode(
        &self,
        ctx: impl WriteContext,
        mode: u8,
        percent: Option<u8>,
    ) -> Result<(), Error> {
        let ep = ctx.attr().endpoint_id;
        let _writing = self.writing.try_lock().map_err(|_| ErrorCode::Busy)?;
        dispatch(&self.requests, ep, Operation::Fan(mode)).await?;
        // An interleaved external change must not be overwritten by an older receipt.
        if self.observed(ep)?.0 != mode {
            return Err(ErrorCode::Failure.into());
        }
        let mut next = self.intents.borrow().clone();
        if let Some(percent) = percent {
            next.insert(ep, percent);
        } else {
            next.remove(&ep);
        }
        self.save(&ctx, &next)?;
        *self.intents.borrow_mut() = next;
        self.version.changed();
        ctx.notify_cluster_changed(ep, 0x202);
        Ok(())
    }
}
impl fan::ClusterAsyncHandler for Fan<'_> {
    const CLUSTER: Cluster<'static> = fan::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.version.get()
    }
    fn dataver_changed(&self) {
        self.version.changed();
    }
    fn lifecycle(&self, ctx: impl HandlerContext, op: LifecycleOp) -> Result<(), Error> {
        match op {
            LifecycleOp::Startup => {
                *self.intents.borrow_mut() = load_intents(ctx.kv())?;
            }
            LifecycleOp::FactoryReset => {
                Persist::strict(ctx.kv()).remove(INTENTS_KEY)?;
                self.intents.borrow_mut().clear();
            }
            _ => (),
        }
        Ok(())
    }
    async fn fan_mode(&self, ctx: impl ReadContext) -> Result<fan::FanModeEnum, Error> {
        mode_enum(self.observed(ctx.attr().endpoint_id)?.0)
    }
    async fn fan_mode_sequence(
        &self,
        ctx: impl ReadContext,
    ) -> Result<fan::FanModeSequenceEnum, Error> {
        Ok(self.sequence(ctx.attr().endpoint_id)?.matter())
    }
    async fn percent_setting(&self, ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        Ok(Nullable::new(self.observed(ctx.attr().endpoint_id)?.1))
    }
    async fn percent_current(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        // The selected range is physically confirmed. Retain the percentage
        // within that range, as Matter requires once the mode has been reached.
        // Auto supplies no operating-speed evidence and remains unavailable.
        self.observed(ctx.attr().endpoint_id)?
            .1
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn set_fan_mode(
        &self,
        ctx: impl WriteContext,
        value: fan::FanModeEnum,
    ) -> Result<(), Error> {
        let seq = self.sequence(ctx.attr().endpoint_id)?;
        let mode = match value {
            fan::FanModeEnum::On => 3,
            fan::FanModeEnum::Smart => {
                if seq.auto() {
                    5
                } else {
                    3
                }
            }
            other => other as u8,
        };
        if !seq.valid_mode(mode) {
            return Err(ErrorCode::ConstraintError.into());
        }
        let percent = if mode == 5 {
            None
        } else {
            Some(seq.percent(mode)?)
        };
        self.set_mode(ctx, mode, percent).await
    }
    async fn set_percent_setting(
        &self,
        ctx: impl WriteContext,
        value: Nullable<u8>,
    ) -> Result<(), Error> {
        match value.into_option() {
            Some(value) => self.set(ctx, value).await,
            None if self.observed(ctx.attr().endpoint_id)?.0 == 5 => Ok(()),
            None => Err(ErrorCode::InvalidInState.into()),
        }
    }
    async fn handle_step(
        &self,
        _: impl InvokeContext,
        _: fan::StepRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        let mut rx = self.input.clone();
        let mut previous = BTreeMap::new();
        loop {
            let now = Instant::now();
            let expiry = {
                let input = rx.borrow_and_update();
                input
                    .iter()
                    .filter(|((ep, cl, attr), _)| {
                        *cl == 0x202
                            && *attr == 0
                            && matches!(self.kinds.get(ep), Some(Kind::Fan(_)))
                    })
                    .filter_map(|(&path, s)| {
                        crate::validity::deadline(path, s, &input, self.kinds, now, self.freshness)
                    })
                    .min()
            };
            {
                // A readback can arrive while set() is awaiting dispatch. Reconcile only
                // after that write has committed its intent, using the newest sample.
                let _writing = self.writing.lock().await;
                for (&ep, kind) in self.kinds {
                    if !matches!(kind, Kind::Fan(_)) {
                        continue;
                    }
                    let current = self.observed(ep).ok();
                    if let Some((mode, _)) = current {
                        let seq = self.sequence(ep)?;
                        let mut next = self.intents.borrow().clone();
                        if next
                            .get(&ep)
                            .is_some_and(|percent| seq.mode(*percent) != mode)
                        {
                            next.remove(&ep);
                            self.save(&ctx, &next)?;
                            *self.intents.borrow_mut() = next;
                        }
                    }
                    if previous.insert(ep, current) != Some(current) {
                        self.version.changed();
                        ctx.notify_cluster_changed(ep, 0x202);
                    }
                }
            }
            let tick = async {
                match expiry {
                    Some(t) => tokio::time::sleep_until(t.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! { r=rx.changed()=>r.map_err(|_|ErrorCode::InvalidState)?, _=tick=>() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn percent_ranges_are_complete_and_preserve_the_supported_modes() {
        for sequence in [FanSequence::LowMediumHigh, FanSequence::LowHigh] {
            let mut last = 0;
            for percent in 0..=100 {
                let mode = sequence.mode(percent);
                assert!(sequence.valid_mode(mode));
                assert!(mode >= last);
                assert_eq!(mode == 0, percent == 0);
                last = mode;
            }
            for mode in 0..=3 {
                if sequence.valid_mode(mode) {
                    assert_eq!(sequence.mode(sequence.percent(mode).unwrap()), mode);
                }
            }
        }
    }
}
