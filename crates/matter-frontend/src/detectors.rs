//! Each detector keeps its physical semantics at the Matter boundary.
use crate::model::View;
use rs_matter::{
    dm::{
        Cluster, ReadContext,
        clusters::decl::{boolean_state, occupancy_sensing as occupancy},
    },
    error::{Error, ErrorCode},
    with,
};
use std::rc::Rc;

pub(crate) struct BooleanState(pub Rc<View>);
pub(crate) struct Occupancy<'a>(
    pub Rc<View>,
    pub &'a std::collections::BTreeMap<u16, crate::Kind>,
);
impl Occupancy<'_> {
    fn technology(&self, ctx: impl ReadContext) -> Result<Technology, Error> {
        match self.1.get(&ctx.attr().endpoint_id) {
            Some(crate::Kind::Occupancy(t)) => Ok(*t),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
}

fn observed(view: &View, ctx: impl ReadContext) -> Result<bool, Error> {
    view.values
        .borrow()
        .get(&crate::model::path(&ctx))
        .map(|v| *v != 0)
        .ok_or(ErrorCode::InvalidState.into())
}

impl boolean_state::ClusterHandler for BooleanState {
    const CLUSTER: Cluster<'static> = boolean_state::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.0.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.0.measurement_version.changed();
    }
    fn state_value(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        observed(&self.0, ctx)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Technology {
    Radar,
    Pir,
    Ultrasonic,
    PirAndUltrasonic,
    PhysicalContact,
}

use occupancy::Feature;
pub(crate) const PIR: u32 = Feature::PASSIVE_INFRARED.bits();
pub(crate) const ULTRASONIC: u32 = Feature::ULTRASONIC.bits();
pub(crate) const COMBINED: u32 = PIR | ULTRASONIC;
pub(crate) const CONTACT: u32 = Feature::PHYSICAL_CONTACT.bits();

impl occupancy::ClusterHandler for Occupancy<'_> {
    const CLUSTER: Cluster<'static> = occupancy::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.0.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.0.measurement_version.changed();
    }
    fn occupancy(&self, ctx: impl ReadContext) -> Result<occupancy::OccupancyBitmap, Error> {
        Ok(if observed(&self.0, ctx)? {
            occupancy::OccupancyBitmap::OCCUPIED
        } else {
            occupancy::OccupancyBitmap::empty()
        })
    }
    fn occupancy_sensor_type(
        &self,
        ctx: impl ReadContext,
    ) -> Result<occupancy::OccupancySensorTypeEnum, Error> {
        use occupancy::OccupancySensorTypeEnum as T;
        Ok(match self.technology(ctx)? {
            Technology::Radar | Technology::Pir => T::PIR,
            Technology::Ultrasonic => T::Ultrasonic,
            Technology::PirAndUltrasonic => T::PIRAndUltrasonic,
            Technology::PhysicalContact => T::PhysicalContact,
        })
    }
    fn occupancy_sensor_type_bitmap(
        &self,
        ctx: impl ReadContext,
    ) -> Result<occupancy::OccupancySensorTypeBitmap, Error> {
        use occupancy::OccupancySensorTypeBitmap as B;
        Ok(match self.technology(ctx)? {
            Technology::Radar | Technology::Pir => B::PIR,
            Technology::Ultrasonic => B::ULTRASONIC,
            Technology::PirAndUltrasonic => B::PIR | B::ULTRASONIC,
            Technology::PhysicalContact => B::PHYSICAL_CONTACT,
        })
    }
}
