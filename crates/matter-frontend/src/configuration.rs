//! Optional diagnostic access to reviewed settings and measurements.
//! This API is not a substitute for a usable standard consumer projection.
//! This namespace uses the development attestation VID, not an assigned product VID.
use crate::{Kind, Operation, model::View, power::dispatch};
use rs_matter::{
    attributes,
    dm::{
        Access, AsyncHandler, Attribute, Cluster, Command, InvokeContext, InvokeReply,
        MatchContext, Quality, ReadContext, ReadReply, Reply,
    },
    error::{Error, ErrorCode},
};
use std::{collections::BTreeMap, rc::Rc};

pub const CLUSTER_ID: u32 = 0xfff1_fc00;
/// IDs and units are API, independent of the physical device's datapoint IDs.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub name: &'static str,
    /// Integer wire units per unit of the reviewed device property.
    pub scale: i64,
    pub writable: bool,
    /// Action-only fields have no reported state and are never readable attributes.
    pub action: bool,
}
macro_rules! field {
    ($name:literal, $scale:literal, $write:literal) => {
        Field {
            name: $name,
            scale: $scale,
            writable: $write,
            action: false,
        }
    };
}
pub const FIELDS: &[Field] = &[
    field!("temperature_unit", 1, true), // 0: celsius=0, fahrenheit=1
    field!("battery_state", 1, false),   // 1: low=0, medium=1, high=2
    field!("battery", 1, false),         // 2: percent
    field!("target_distance", 1000, false), // 3: millimetres
    field!("radar_sensitivity", 1, true), // 4: device sensitivity 0..9
    field!("maximum_range", 1000, true), // 5: millimetres
    field!("minimum_range", 1000, true), // 6: millimetres
    field!("fading_time", 1000, true),   // 7: milliseconds
    field!("detection_delay", 1000, true), // 8: milliseconds
    field!("power_on_behavior", 1, true), // 9: off=0, on=1, previous=2
    field!("backlight_mode", 1, true),   // 10: off=0, on=1
    field!("current", 1000, false),      // 11: milliamps; no assumed RMS/active semantics
    field!("voltage", 1000, false),      // 12: millivolts; no assumed RMS semantics
    field!("countdown", 1, true),        // 13: seconds
    field!("child_lock", 1, true),       // 14: unlocked=0, locked=1
    field!("position", 1, true),         // 15: percent open, not Matter percent closed
    field!("motor_speed", 1, true),      // 16: device speed units 0..255
    Field {
        name: "state",
        scale: 1,
        writable: true,
        action: true,
    }, // 17: CLOSE=0, OPEN=1, STOP=2
    Field {
        name: "reverse_direction",
        scale: 1,
        writable: true,
        action: true,
    }, // 18: false=0, true=1
];
pub fn field(id: u32) -> Option<&'static Field> {
    FIELDS.get(id as usize)
}
pub fn enabled(mask: u32, id: u32) -> bool {
    id < FIELDS.len() as u32 && mask & (1 << id) != 0
}
const fn attr(id: u32) -> Attribute {
    Attribute::new(id, Access::RV, Quality::NONE)
}
const CLUSTER: Cluster<'static> = Cluster::new(
    CLUSTER_ID,
    1,
    0,
    attributes!(
        attr(0),
        attr(1),
        attr(2),
        attr(3),
        attr(4),
        attr(5),
        attr(6),
        attr(7),
        attr(8),
        attr(9),
        attr(10),
        attr(11),
        attr(12),
        attr(13),
        attr(14),
        attr(15),
        attr(16)
    ),
    &[Command::new(0, None, Access::WM)],
    &[],
    |a, _, mask| Attribute::is_system_attr(a.id) || enabled(mask, a.id),
    |_, _, _| true,
    |_, _, _| false,
);
pub fn metadata(mask: u32) -> Cluster<'static> {
    CLUSTER.with_features(mask)
}
pub(crate) struct Configuration<'a> {
    pub view: Rc<View>,
    pub kinds: &'a BTreeMap<u16, Kind>,
    pub requests: crate::Commands,
}
impl AsyncHandler for Configuration<'_> {
    async fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), Error> {
        if let Some(writer) = reply.with_dataver(self.view.measurement_version.get())? {
            if ctx.attr().is_system() {
                ctx.attr()
                    .cluster(ctx.metadata(), |cluster| cluster.read(ctx.attr(), writer))
            } else {
                writer.set(self.view.read::<i64>(ctx)?)
            }
        } else {
            Ok(())
        }
    }
    async fn invoke(&self, ctx: impl InvokeContext, _: impl InvokeReply) -> Result<(), Error> {
        if ctx.cmd().cmd_id != 0 {
            return Err(ErrorCode::CommandNotFound.into());
        }
        let endpoint = ctx.cmd().endpoint_id;
        let id = ctx.data().structure()?.find_ctx(0)?.u32()?;
        let value = ctx.data().structure()?.find_ctx(1)?.i64()?;
        let Some(Kind::DeviceConfiguration(mask)) = self.kinds.get(&endpoint) else {
            return Err(ErrorCode::InvalidState.into());
        };
        if !enabled(*mask, id) || !field(id).is_some_and(|f| f.writable) {
            return Err(ErrorCode::ConstraintError.into());
        }
        dispatch(
            &self.requests,
            endpoint,
            Operation::Configure { field: id, value },
        )
        .await
    }
    fn bump_dataver(&self, _: impl MatchContext) {
        self.view.measurement_version.changed();
    }
}
