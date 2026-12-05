//! Standard settings for radar occupancy sensors. The physical sensor owns its
//! detection and hold timers; a write waits for the backend's fresh confirmation.
use crate::{Operation, model::View, power::dispatch};
use rs_matter::{
    dm::{
        Cluster, ReadContext, WriteContext,
        clusters::decl::{
            boolean_state_configuration as sensitivity, occupancy_sensing as occupancy,
        },
    },
    error::{Error, ErrorCode},
    tlv::TLVBuilderParent,
    with,
};
use std::{collections::BTreeMap, rc::Rc};

/// Physical capabilities supplied by the backend, in standard Matter units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub sensitivity_levels: u8,
    pub hold_time: Option<HoldLimits>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoldLimits {
    pub minimum: u16,
    pub maximum: u16,
    pub default: u16,
}
impl HoldLimits {
    pub fn valid(self) -> bool {
        self.minimum >= 1
            && self.maximum >= self.minimum.max(10)
            && (self.minimum..=self.maximum).contains(&self.default)
    }
    pub fn contains(self, value: i64) -> bool {
        (i64::from(self.minimum)..=i64::from(self.maximum)).contains(&value)
    }
}
impl Settings {
    pub fn valid(self) -> bool {
        (2..=10).contains(&self.sensitivity_levels) && self.hold_time.is_none_or(HoldLimits::valid)
    }
    pub fn supports_sensitivity(self, value: i64) -> bool {
        (0..i64::from(self.sensitivity_levels)).contains(&value)
    }
    pub(crate) fn occupancy_metadata(self) -> Cluster<'static> {
        use occupancy::ClusterAsyncHandler as _;
        let cluster = Radar::CLUSTER;
        if self.hold_time.is_some() {
            cluster
        } else {
            cluster.with_attrs(with!(required))
        }
    }
}

pub(crate) const SENSITIVITY: Cluster<'static> =
    <Radar<'static> as sensitivity::ClusterAsyncHandler>::CLUSTER;

pub(crate) struct Radar<'a> {
    pub view: Rc<View>,
    pub settings: &'a BTreeMap<u16, Settings>,
    pub requests: crate::Commands,
}
impl Radar<'_> {
    fn value(&self, ctx: impl ReadContext) -> Result<i64, Error> {
        self.view
            .values
            .borrow()
            .get(&crate::model::path(&ctx))
            .copied()
            .ok_or(ErrorCode::InvalidState.into())
    }
    fn settings(&self, ep: u16) -> Result<Settings, Error> {
        self.settings
            .get(&ep)
            .copied()
            .ok_or(ErrorCode::InvalidState.into())
    }
    fn limits(&self, ep: u16) -> Result<HoldLimits, Error> {
        self.settings(ep)?
            .hold_time
            .ok_or(ErrorCode::AttributeNotFound.into())
    }
}

impl sensitivity::ClusterAsyncHandler for Radar<'_> {
    const CLUSTER: Cluster<'static> = sensitivity::FULL_CLUSTER
        .with_features(sensitivity::Feature::SENSITIVITY_LEVEL.bits())
        .with_attrs(with!(required; sensitivity::AttributeId::CurrentSensitivityLevel | sensitivity::AttributeId::SupportedSensitivityLevels))
        .with_cmds(with!()).with_events(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    async fn current_sensitivity_level(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        let settings = self.settings(ctx.attr().endpoint_id)?;
        let value = self.value(ctx)?;
        if !settings.supports_sensitivity(value) {
            return Err(ErrorCode::InvalidState.into());
        }
        Ok(value as u8)
    }
    async fn supported_sensitivity_levels(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.settings(ctx.attr().endpoint_id)?.sensitivity_levels)
    }
    async fn set_current_sensitivity_level(
        &self,
        ctx: impl WriteContext,
        value: u8,
    ) -> Result<(), Error> {
        if !self
            .settings(ctx.attr().endpoint_id)?
            .supports_sensitivity(i64::from(value))
        {
            return Err(ErrorCode::ConstraintError.into());
        }
        dispatch(
            &self.requests,
            ctx.attr().endpoint_id,
            Operation::Sensitivity(value),
        )
        .await
    }
    async fn handle_suppress_alarm(
        &self,
        _: impl rs_matter::dm::InvokeContext,
        _: sensitivity::SuppressAlarmRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_enable_disable_alarm(
        &self,
        _: impl rs_matter::dm::InvokeContext,
        _: sensitivity::EnableDisableAlarmRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

impl occupancy::ClusterAsyncHandler for Radar<'_> {
    const CLUSTER: Cluster<'static> = occupancy::FULL_CLUSTER
        .with_features(occupancy::Feature::RADAR.bits())
        .with_attrs(with!(required; occupancy::AttributeId::HoldTime | occupancy::AttributeId::HoldTimeLimits))
        .with_cmds(with!()).with_events(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    async fn occupancy(&self, ctx: impl ReadContext) -> Result<occupancy::OccupancyBitmap, Error> {
        Ok(if self.value(ctx)? != 0 {
            occupancy::OccupancyBitmap::OCCUPIED
        } else {
            occupancy::OccupancyBitmap::empty()
        })
    }
    async fn occupancy_sensor_type(
        &self,
        _: impl ReadContext,
    ) -> Result<occupancy::OccupancySensorTypeEnum, Error> {
        // Matter's deprecated compatibility value when none of PIR, ultrasonic
        // or physical-contact is supported. FeatureMap remains explicitly RADAR.
        Ok(occupancy::OccupancySensorTypeEnum::PIR)
    }
    async fn occupancy_sensor_type_bitmap(
        &self,
        _: impl ReadContext,
    ) -> Result<occupancy::OccupancySensorTypeBitmap, Error> {
        Ok(occupancy::OccupancySensorTypeBitmap::PIR)
    }
    async fn hold_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        let limits = self.limits(ctx.attr().endpoint_id)?;
        let value = self.value(ctx)?;
        if !limits.contains(value) {
            return Err(ErrorCode::InvalidState.into());
        }
        Ok(value as u16)
    }
    async fn hold_time_limits<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        out: occupancy::HoldTimeLimitsStructBuilder<P>,
    ) -> Result<P, Error> {
        let limits = self.limits(ctx.attr().endpoint_id)?;
        out.hold_time_min(limits.minimum)?
            .hold_time_max(limits.maximum)?
            .hold_time_default(limits.default)?
            .end()
    }
    async fn set_hold_time(&self, ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        if !self
            .limits(ctx.attr().endpoint_id)?
            .contains(i64::from(value))
        {
            return Err(ErrorCode::ConstraintError.into());
        }
        dispatch(
            &self.requests,
            ctx.attr().endpoint_id,
            Operation::HoldTime(value),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn supplied_capabilities_follow_standard_bounds() {
        let limits = HoldLimits {
            minimum: 2,
            maximum: 60,
            default: 5,
        };
        let settings = Settings {
            sensitivity_levels: 3,
            hold_time: Some(limits),
        };
        assert!(settings.valid());
        assert!(settings.supports_sensitivity(2));
        assert!(!settings.supports_sensitivity(3));
        assert!(!settings.supports_sensitivity(-1));
        assert!(limits.contains(60));
        assert!(!limits.contains(1));
        assert!(!limits.contains(61));
        for levels in [0, 1, 11, u8::MAX] {
            assert!(
                !Settings {
                    sensitivity_levels: levels,
                    ..settings
                }
                .valid()
            );
        }
        for invalid in [
            HoldLimits {
                minimum: 0,
                ..limits
            },
            HoldLimits {
                maximum: 9,
                ..limits
            },
            HoldLimits {
                minimum: 61,
                ..limits
            },
            HoldLimits {
                default: 1,
                ..limits
            },
            HoldLimits {
                default: 61,
                ..limits
            },
        ] {
            assert!(
                !Settings {
                    hold_time: Some(invalid),
                    ..settings
                }
                .valid()
            );
        }
        assert!(
            Settings {
                hold_time: None,
                ..settings
            }
            .valid()
        );
    }
    #[test]
    fn metadata_never_claims_pir_timing_or_a_guessed_default() {
        for limits in [
            None,
            Some(HoldLimits {
                minimum: 2,
                maximum: 60,
                default: 5,
            }),
        ] {
            let metadata = Settings {
                sensitivity_levels: 3,
                hold_time: limits,
            }
            .occupancy_metadata();
            assert_eq!(metadata.feature_map, occupancy::Feature::RADAR.bits());
            for attribute in metadata.attributes {
                let included =
                    (metadata.with_attrs)(attribute, metadata.revision, metadata.feature_map);
                match attribute.id {
                    3 | 4 => assert_eq!(included, limits.is_some()),
                    0x10..=0x32 => assert!(!included),
                    _ => (),
                }
            }
        }
        assert_eq!(
            SENSITIVITY.feature_map,
            sensitivity::Feature::SENSITIVITY_LEVEL.bits()
        );
        for attribute in SENSITIVITY.attributes {
            let included =
                (SENSITIVITY.with_attrs)(attribute, SENSITIVITY.revision, SENSITIVITY.feature_map);
            if attribute.id < 0xfff8 {
                assert_eq!(included, attribute.id <= 1);
            }
        }
    }
}
