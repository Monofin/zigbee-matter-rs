//! Battery readings without inferring chemistry or replacement from percentage.
use crate::model::{View, path};
use power::ClusterHandler as _;
use rs_matter::{
    dm::{ArrayAttributeRead, Cluster, ReadContext, clusters::decl::power_source as power},
    error::{Error, ErrorCode},
    tlv::{Nullable, TLVBuilderParent, ToTLVArrayBuilder, ToTLVBuilder, Utf8StrBuilder},
    with,
};
use std::{collections::BTreeMap, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimaryCell {
    /// The source reports charge but does not identify its physical battery.
    Unspecified,
    Aa,
    Aaa,
    C,
    D,
    Cr2,
    Cr123a,
}
impl PrimaryCell {
    fn description(self) -> &'static str {
        match self {
            Self::Unspecified => "Battery",
            Self::Aa => "AA primary cell",
            Self::Aaa => "AAA primary cell",
            Self::C => "C primary cell",
            Self::D => "D primary cell",
            Self::Cr2 => "CR2 primary lithium cell",
            Self::Cr123a => "CR123A primary lithium cell",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub cell: PrimaryCell,
    pub quantity: u8,
    pub voltage: bool,
    pub percentage: bool,
}
impl Battery {
    /// Percentage and a charge-level indication do not establish cell chemistry,
    /// quantity, replaceability or a replacement-needed alarm.
    pub const fn reported_percentage() -> Self {
        Self {
            cell: PrimaryCell::Unspecified,
            quantity: 0,
            voltage: false,
            percentage: true,
        }
    }
    pub fn valid(self) -> bool {
        (match self.cell {
            PrimaryCell::Unspecified => self.quantity == 0,
            _ => (1..=254).contains(&self.quantity),
        }) && (self.voltage || self.percentage)
    }
    pub(crate) fn metadata(self) -> Cluster<'static> {
        fn attributes<const VOLTAGE: bool, const PERCENT: bool>(
            a: &rs_matter::dm::Attribute,
            r: u16,
            f: u32,
        ) -> bool {
            (PowerSource::CLUSTER.with_attrs)(a, r, f)
                && (a.id != power::AttributeId::BatVoltage as u32 || VOLTAGE)
                && (a.id != power::AttributeId::BatPercentRemaining as u32 || PERCENT)
                && (f & power::Feature::REPLACEABLE.bits() != 0 || !matches!(a.id, 0x13..=0x19))
        }
        let features = power::Feature::BATTERY.bits()
            | if self.cell == PrimaryCell::Unspecified {
                0
            } else {
                power::Feature::REPLACEABLE.bits()
            };
        PowerSource::CLUSTER.with_features(features).with_attrs(
            match (self.voltage, self.percentage) {
                (true, true) => attributes::<true, true>,
                (true, false) => attributes::<true, false>,
                (false, true) => attributes::<false, true>,
                (false, false) => attributes::<false, false>,
            },
        )
    }
}

pub(crate) struct PowerSource<'a> {
    pub view: Rc<View>,
    pub batteries: &'a BTreeMap<u16, Battery>,
}
impl PowerSource<'_> {
    fn battery(&self, ctx: impl ReadContext) -> Result<Battery, Error> {
        self.batteries
            .get(&ctx.attr().endpoint_id)
            .copied()
            .ok_or(ErrorCode::InvalidState.into())
    }
    fn value(&self, ctx: impl ReadContext) -> Result<i64, Error> {
        self.view
            .values
            .borrow()
            .get(&path(&ctx))
            .copied()
            .ok_or(ErrorCode::InvalidState.into())
    }
}
impl power::ClusterHandler for PowerSource<'_> {
    const CLUSTER: Cluster<'static> = power::FULL_CLUSTER
        .with_features(power::Feature::BATTERY.bits() | power::Feature::REPLACEABLE.bits())
        .with_attrs(with!(required; power::AttributeId::BatVoltage | power::AttributeId::BatPercentRemaining |
            power::AttributeId::BatChargeLevel | power::AttributeId::BatReplacementNeeded |
            power::AttributeId::BatReplaceability | power::AttributeId::BatReplacementDescription |
            power::AttributeId::BatCommonDesignation | power::AttributeId::BatQuantity))
        .with_cmds(with!()).with_events(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    fn status(&self, _: impl ReadContext) -> Result<power::PowerSourceStatusEnum, Error> {
        // A battery report does not prove whether that source is currently supplying power.
        Ok(power::PowerSourceStatusEnum::Unspecified)
    }
    fn order(&self, _: impl ReadContext) -> Result<u8, Error> {
        Ok(0)
    }
    fn description<P: TLVBuilderParent>(
        &self,
        _: impl ReadContext,
        out: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(out.set("Battery")?)
    }
    fn bat_voltage(&self, ctx: impl ReadContext) -> Result<Nullable<u32>, Error> {
        self.view.read(ctx)
    }
    fn bat_percent_remaining(&self, ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        self.view.read(ctx)
    }
    fn bat_charge_level(&self, ctx: impl ReadContext) -> Result<power::BatChargeLevelEnum, Error> {
        Ok(match self.value(ctx)? {
            0 => power::BatChargeLevelEnum::OK,
            1 => power::BatChargeLevelEnum::Warning,
            2 => power::BatChargeLevelEnum::Critical,
            _ => return Err(ErrorCode::InvalidState.into()),
        })
    }
    fn bat_replacement_needed(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(self.value(ctx)? != 0)
    }
    fn bat_replaceability(
        &self,
        ctx: impl ReadContext,
    ) -> Result<power::BatReplaceabilityEnum, Error> {
        Ok(match self.battery(ctx)?.cell {
            PrimaryCell::Unspecified => power::BatReplaceabilityEnum::Unspecified,
            _ => power::BatReplaceabilityEnum::UserReplaceable,
        })
    }
    fn bat_replacement_description<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        out: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(out.set(self.battery(ctx)?.cell.description())?)
    }
    fn bat_common_designation(
        &self,
        ctx: impl ReadContext,
    ) -> Result<power::BatCommonDesignationEnum, Error> {
        Ok(match self.battery(ctx)?.cell {
            PrimaryCell::Unspecified => power::BatCommonDesignationEnum::Unspecified,
            PrimaryCell::Aa => power::BatCommonDesignationEnum::AA,
            PrimaryCell::Aaa => power::BatCommonDesignationEnum::AAA,
            PrimaryCell::C => power::BatCommonDesignationEnum::C,
            PrimaryCell::D => power::BatCommonDesignationEnum::D,
            PrimaryCell::Cr2 => power::BatCommonDesignationEnum::CR2,
            PrimaryCell::Cr123a => power::BatCommonDesignationEnum::CR123A,
        })
    }
    fn bat_quantity(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.battery(ctx)?.quantity)
    }
    fn endpoint_list<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        out: ArrayAttributeRead<ToTLVArrayBuilder<P, u16>, ToTLVBuilder<P, u16>>,
    ) -> Result<P, Error> {
        let ep = ctx.attr().endpoint_id;
        match out {
            ArrayAttributeRead::ReadAll(out) => Ok(out.push(&ep)?.end()?),
            ArrayAttributeRead::ReadOne(0, out) => Ok(out.set(&ep)?),
            ArrayAttributeRead::ReadOne(_, _) => Err(ErrorCode::ConstraintError.into()),
            ArrayAttributeRead::ReadNone(out) => Ok(out.end()?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unspecified_battery_does_not_advertise_replaceable_cell_metadata() {
        let battery = Battery::reported_percentage();
        assert!(battery.valid());
        let metadata = battery.metadata();
        assert_eq!(metadata.feature_map, power::Feature::BATTERY.bits());
        for attribute in metadata.attributes {
            let visible = (metadata.with_attrs)(attribute, metadata.revision, metadata.feature_map);
            if matches!(attribute.id, 0x13..=0x19 | 11) {
                assert!(!visible);
            }
            if matches!(attribute.id, 12 | 14 | 15 | 16) {
                assert!(visible);
            }
        }
        assert!(
            !Battery {
                quantity: 1,
                ..battery
            }
            .valid()
        );
    }
}
