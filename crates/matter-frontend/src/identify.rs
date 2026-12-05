//! Present the identification method verified for a particular physical endpoint.
use crate::{Operation, Sample, Samples, power::dispatch};
use rs_matter::{
    dm::{
        Cluster, Dataver, HandlerContext, InvokeContext, ReadContext, WriteContext,
        clusters::decl::identify as id,
    },
    error::{Error, ErrorCode},
    with,
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presentation {
    LightOutput,
    VisibleIndicator,
    AudibleBeep,
    Display,
    Actuator,
}

impl From<Presentation> for id::IdentifyTypeEnum {
    fn from(method: Presentation) -> Self {
        match method {
            Presentation::LightOutput => Self::LightOutput,
            Presentation::VisibleIndicator => Self::VisibleIndicator,
            Presentation::AudibleBeep => Self::AudibleBeep,
            Presentation::Display => Self::Display,
            Presentation::Actuator => Self::Actuator,
        }
    }
}

pub(crate) struct Identify<'a> {
    pub methods: &'a BTreeMap<u16, Presentation>,
    pub input: watch::Receiver<Samples>,
    pub requests: crate::Commands,
    pub version: Dataver,
    pub freshness: Duration,
}

fn remaining(sample: &Sample, now: Instant, freshness: Duration) -> Option<u16> {
    let age = now.saturating_duration_since(sample.received);
    let seconds = u16::try_from(sample.value?).ok()?;
    // A stale sample gives no evidence of a later identification by another controller.
    (age < freshness)
        .then(|| seconds.saturating_sub(u16::try_from(age.as_secs()).unwrap_or(u16::MAX)))
}

impl id::ClusterAsyncHandler for Identify<'_> {
    const CLUSTER: Cluster<'static> = id::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!(id::CommandId::Identify));
    fn dataver(&self) -> u32 {
        self.version.get()
    }
    fn dataver_changed(&self) {
        self.version.changed();
    }
    async fn identify_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.input
            .borrow()
            .get(&(ctx.attr().endpoint_id, 3, 0))
            .and_then(|s| remaining(s, Instant::now(), self.freshness))
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn identify_type(&self, ctx: impl ReadContext) -> Result<id::IdentifyTypeEnum, Error> {
        self.methods
            .get(&ctx.attr().endpoint_id)
            .copied()
            .map(Into::into)
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn set_identify_time(&self, ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        dispatch(
            &self.requests,
            ctx.attr().endpoint_id,
            Operation::Identify(value),
        )
        .await
    }
    async fn handle_identify(
        &self,
        ctx: impl InvokeContext,
        request: id::IdentifyRequest<'_>,
    ) -> Result<(), Error> {
        dispatch(
            &self.requests,
            ctx.cmd().endpoint_id,
            Operation::Identify(request.identify_time()?),
        )
        .await
    }
    async fn handle_trigger_effect(
        &self,
        ctx: impl InvokeContext,
        request: id::TriggerEffectRequest<'_>,
    ) -> Result<(), Error> {
        let effect = request.effect_identifier()? as u8;
        // The released cluster defines only the default variant. Decode it so
        // malformed enum values cannot silently become a valid effect.
        request.effect_variant()?;
        dispatch(
            &self.requests,
            ctx.cmd().endpoint_id,
            Operation::IdentifyEffect(effect),
        )
        .await
    }
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        let mut rx = self.input.clone();
        let mut previous = BTreeMap::new();
        loop {
            let now = Instant::now();
            let mut next = None::<Instant>;
            {
                let samples = rx.borrow_and_update();
                for &ep in self.methods.keys() {
                    let current = samples.get(&(ep, 3, 0)).and_then(|sample| {
                        let value = remaining(sample, now, self.freshness)?;
                        let expires = sample.received + self.freshness;
                        let change = if value == 0 {
                            expires
                        } else {
                            expires.min(
                                sample.received
                                    + Duration::from_secs((now - sample.received).as_secs() + 1),
                            )
                        };
                        next = Some(next.map_or(change, |d| d.min(change)));
                        Some(value)
                    });
                    if previous.insert(ep, current).flatten() != current {
                        self.version.changed();
                        ctx.notify_attr_changed(ep, 3, 0);
                    }
                }
            }
            let tick = async {
                match next {
                    Some(t) => tokio::time::sleep_until(t.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! { result=rx.changed()=>result.map_err(|_| ErrorCode::InvalidState)?, _=tick=>() }
        }
    }
}
