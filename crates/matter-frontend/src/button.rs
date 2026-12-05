//! A controller sees completed actions over the Matter event path. No gesture
//! is stored in the measurement snapshot or replayed on a new subscription.
use rs_matter::{
    dm::{Cluster, Dataver, EVENT_DATA_TAG, HandlerContext, ReadContext, clusters::decl::switch},
    error::{Error, ErrorCode},
    im::EventPriority,
    tlv::{TLVTag, TLVWrite},
    with,
};
use tokio::sync::{Mutex, mpsc};

#[derive(Clone, Copy, Debug)]
pub enum Gesture {
    Single,
    Double,
    Hold,
}
pub struct Switch {
    pub events: Mutex<mpsc::Receiver<(u16, Gesture)>>,
    pub version: Dataver,
}
impl switch::ClusterHandler for Switch {
    const CLUSTER: Cluster<'static> = switch::FULL_CLUSTER
        .with_features(
            (switch::Feature::MOMENTARY_SWITCH.bits()
                | switch::Feature::MOMENTARY_SWITCH_MULTI_PRESS.bits()
                | switch::Feature::ACTION_SWITCH.bits()
                | switch::Feature::MOMENTARY_SWITCH_LONG_PRESS.bits()) as _,
        )
        .with_attrs(with!(required; switch::AttributeId::MultiPressMax))
        .with_cmds(with!())
        .with_events(with!(
            switch::EventId::InitialPress
                | switch::EventId::MultiPressComplete
                | switch::EventId::LongPress
                | switch::EventId::LongRelease
        ));
    fn dataver(&self) -> u32 {
        self.version.get()
    }
    fn dataver_changed(&self) {
        self.version.changed();
    }
    fn number_of_positions(&self, _: impl ReadContext) -> Result<u8, Error> {
        Ok(2)
    }
    fn current_position(&self, _: impl ReadContext) -> Result<u8, Error> {
        Ok(0)
    }
    fn multi_press_max(&self, _: impl ReadContext) -> Result<u8, Error> {
        Ok(2)
    }
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        let mut rx = self.events.lock().await;
        while let Some((ep, gesture)) = rx.recv().await {
            let id = Self::CLUSTER.id;
            let priority = EventPriority::Info;
            ctx.emit_u32_event(ep, id, switch::EventId::InitialPress as _, priority, 1)?;
            match gesture {
                Gesture::Single | Gesture::Double => {
                    let count = if matches!(gesture, Gesture::Double) {
                        2
                    } else {
                        1
                    };
                    ctx.emit_event(
                        ep,
                        id,
                        switch::EventId::MultiPressComplete as _,
                        priority,
                        |mut event| {
                            event.start_struct(&EVENT_DATA_TAG)?;
                            event.u8(&TLVTag::Context(0), 1)?;
                            event.u8(&TLVTag::Context(1), count)?;
                            Ok(event.end_container()?)
                        },
                    )?;
                }
                Gesture::Hold => {
                    ctx.emit_u32_event(ep, id, switch::EventId::LongPress as _, priority, 1)?;
                    // The backend supplies a completed gesture, not physical edge timestamps.
                    ctx.emit_u32_event(ep, id, switch::EventId::LongRelease as _, priority, 1)?;
                }
            }
        }
        Err(ErrorCode::InvalidState.into())
    }
}
