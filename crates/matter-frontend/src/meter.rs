//! Electrical Sensor with endpoint-local power topology. Accuracy is a property
//! of the measuring instrument and must be supplied from its calibration.
use crate::{Kind, model::View};
use rs_matter::{
    dm::{
        ArrayAttributeRead, Attribute, Cluster, ReadContext,
        clusters::decl::{
            electrical_energy_measurement as energy, electrical_power_measurement as power,
            globals::{
                MeasurementAccuracyStructArrayBuilder, MeasurementAccuracyStructBuilder,
                MeasurementTypeEnum,
            },
            power_topology as topology,
        },
    },
    error::{Error, ErrorCode},
    tlv::{Nullable, NullableBuilder, TLVBuilderParent},
    with,
};
use std::{collections::BTreeMap, rc::Rc};

/// Physically distinct quantities stay distinct in both metadata and samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ElectricalQuantity {
    Voltage,
    ActiveCurrent,
    ActivePower,
    ReactivePower,
    ApparentPower,
    RmsVoltage,
    RmsCurrent,
    Frequency,
    /// Signed hundredths of a percent, -10000 through 10000.
    PowerFactor,
}
impl ElectricalQuantity {
    pub fn attribute(self) -> u32 {
        match self {
            Self::Voltage => 4,
            Self::ActiveCurrent => 5,
            Self::ActivePower => 8,
            Self::ReactivePower => 9,
            Self::ApparentPower => 10,
            Self::RmsVoltage => 11,
            Self::RmsCurrent => 12,
            Self::Frequency => 14,
            Self::PowerFactor => 17,
        }
    }
}
/// The physical supply being measured. AC remains the default for existing
/// manifests; DC must be explicit and cannot acquire AC-only quantities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerMode {
    #[default]
    Ac,
    Dc,
}
impl PowerMode {
    pub fn permits(self, quantity: ElectricalQuantity) -> bool {
        self == Self::Ac
            || matches!(
                quantity,
                ElectricalQuantity::Voltage
                    | ElectricalQuantity::ActiveCurrent
                    | ElectricalQuantity::ActivePower
            )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ElectricalMeasurement {
    pub quantity: ElectricalQuantity,
    pub accuracy: Accuracy,
    #[serde(default)]
    pub power_mode: PowerMode,
}
pub type Calibrations = BTreeMap<u16, BTreeMap<(u32, u32), Accuracy>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Accuracy {
    pub minimum: i64,
    pub maximum: i64,
    /// Absolute maximum error in the same units (mW, mVAR, mVA, mWh, mV,
    /// mA, mHz or hundredths of a percent) over the whole range.
    pub fixed_max: u64,
}
impl Accuracy {
    pub fn valid(self) -> bool {
        self.minimum >= -(1i64 << 62)
            && self.maximum <= 1i64 << 62
            && self.minimum < self.maximum
            && self.fixed_max < 1u64 << 62
    }
    pub fn contains(self, v: i64) -> bool {
        (self.minimum..=self.maximum).contains(&v)
    }
    pub(crate) fn write<P: TLVBuilderParent>(
        self,
        ty: MeasurementTypeEnum,
        b: MeasurementAccuracyStructBuilder<P>,
    ) -> Result<P, Error> {
        b.measurement_type(ty)?
            .measured(true)?
            .min_measured_value(self.minimum)?
            .max_measured_value(self.maximum)?
            .accuracy_ranges()?
            .push()?
            .range_min(self.minimum)?
            .range_max(self.maximum)?
            .percent_max(None)?
            .percent_min(None)?
            .percent_typical(None)?
            .fixed_max(Some(self.fixed_max))?
            .fixed_min(None)?
            .fixed_typical(None)?
            .end()?
            .end()?
            .end()
    }
}
pub(crate) struct Electrical<'a> {
    pub view: Rc<View>,
    pub meters: &'a Calibrations,
    pub kinds: &'a BTreeMap<u16, Kind>,
    pub voltages: &'a BTreeMap<u16, Accuracy>,
    pub power_modes: &'a BTreeMap<u16, PowerMode>,
}
impl Electrical<'_> {
    fn power_calibrations(
        &self,
        endpoint: u16,
    ) -> impl Iterator<Item = (MeasurementTypeEnum, Accuracy)> {
        let entries = self.meters.get(&endpoint);
        let lookup = |attr| entries.and_then(|row| row.get(&(0x90, attr))).copied();
        let watts = lookup(8).or_else(|| match self.kinds.get(&endpoint) {
            Some(Kind::AcActivePower(a)) => Some(*a),
            _ => None,
        });
        [
            (MeasurementTypeEnum::ActivePower, watts),
            (
                MeasurementTypeEnum::Voltage,
                lookup(4).or_else(|| self.voltages.get(&endpoint).copied()),
            ),
            (MeasurementTypeEnum::ActiveCurrent, lookup(5)),
            (MeasurementTypeEnum::ReactivePower, lookup(9)),
            (MeasurementTypeEnum::ApparentPower, lookup(10)),
            (MeasurementTypeEnum::RMSVoltage, lookup(11)),
            (MeasurementTypeEnum::RMSCurrent, lookup(12)),
            (MeasurementTypeEnum::Frequency, lookup(14)),
            (MeasurementTypeEnum::PowerFactor, lookup(17)),
        ]
        .into_iter()
        .filter_map(|(ty, accuracy)| Some((ty, accuracy?)))
    }
    fn calibration(&self, ctx: impl ReadContext) -> Result<Accuracy, Error> {
        let path = ctx.attr();
        if let Some(c) = self.meters.get(&path.endpoint_id).and_then(|row| {
            row.iter()
                .find(|((cluster, _), _)| *cluster == path.cluster_id)
                .map(|(_, a)| a)
        }) {
            return Ok(*c);
        }
        match self.kinds.get(&path.endpoint_id) {
            Some(
                Kind::AcActivePower(c)
                | Kind::CumulativeImportedEnergy(c)
                | Kind::CumulativeExportedEnergy(c),
            ) => Ok(*c),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
}
impl topology::ClusterHandler for Electrical<'_> {
    const CLUSTER: Cluster<'static> = topology::FULL_CLUSTER
        .with_features(topology::Feature::TREE_TOPOLOGY.bits())
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
}
impl power::ClusterHandler for Electrical<'_> {
    const CLUSTER: Cluster<'static> = power::FULL_CLUSTER
        .with_features(power::Feature::ALTERNATING_CURRENT.bits())
        .with_events(with!())
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    fn power_mode(&self, ctx: impl ReadContext) -> Result<power::PowerModeEnum, Error> {
        Ok(
            match self
                .power_modes
                .get(&ctx.attr().endpoint_id)
                .copied()
                .unwrap_or_default()
            {
                PowerMode::Ac => power::PowerModeEnum::AC,
                PowerMode::Dc => power::PowerModeEnum::DC,
            },
        )
    }
    fn number_of_measurement_types(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.power_calibrations(ctx.attr().endpoint_id).count() as u8)
    }
    fn voltage(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn active_current(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn active_power(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn rms_voltage(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn rms_current(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn frequency(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn power_factor(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn reactive_power(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn apparent_power(&self, ctx: impl ReadContext) -> Result<Nullable<i64>, Error> {
        self.view.read(ctx)
    }
    fn accuracy<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        b: ArrayAttributeRead<
            MeasurementAccuracyStructArrayBuilder<P>,
            MeasurementAccuracyStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        let mut quantities = self.power_calibrations(ctx.attr().endpoint_id);
        match b {
            ArrayAttributeRead::ReadAll(mut a) => {
                for (ty, calibration) in quantities {
                    a = calibration.write(ty, a.push()?)?;
                }
                a.end()
            }
            ArrayAttributeRead::ReadOne(index, e) => {
                let (ty, cal) = quantities
                    .nth(index as usize)
                    .ok_or(ErrorCode::ConstraintError)?;
                cal.write(ty, e)
            }
            ArrayAttributeRead::ReadNone(a) => a.end(),
        }
    }
}

/// Voltage is optional and independently calibrated; it is not RMSVoltage.
pub(crate) fn voltage_metadata() -> Cluster<'static> {
    <Electrical as power::ClusterHandler>::CLUSTER
        .with_attrs(with!(required; power::AttributeId::Voltage))
}
impl energy::ClusterHandler for Electrical<'_> {
    const CLUSTER: Cluster<'static> = energy::FULL_CLUSTER
        .with_features(
            energy::Feature::IMPORTED_ENERGY.bits() | energy::Feature::CUMULATIVE_ENERGY.bits(),
        )
        .with_events(with!(energy::EventId::CumulativeEnergyMeasured))
        .with_attrs(with!(required;energy::AttributeId::CumulativeEnergyImported))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    fn accuracy<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        b: MeasurementAccuracyStructBuilder<P>,
    ) -> Result<P, Error> {
        self.calibration(ctx)?
            .write(MeasurementTypeEnum::ElectricalEnergy, b)
    }
    fn cumulative_energy_imported<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        b: NullableBuilder<P, energy::EnergyMeasurementStructBuilder<P>>,
    ) -> Result<P, Error> {
        self.energy(ctx, b)
    }
    fn cumulative_energy_exported<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        b: NullableBuilder<P, energy::EnergyMeasurementStructBuilder<P>>,
    ) -> Result<P, Error> {
        self.energy(ctx, b)
    }
}
impl Electrical<'_> {
    fn energy<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        b: NullableBuilder<P, energy::EnergyMeasurementStructBuilder<P>>,
    ) -> Result<P, Error> {
        let path = crate::model::path(&ctx);
        let Some(&value) = self.view.values.borrow().get(&path) else {
            return Ok(b.null()?);
        };
        let (_, stamp) = self
            .view
            .energy_seconds
            .borrow()
            .get(&(path.0, path.2))
            .copied()
            .ok_or(ErrorCode::InvalidState)?;
        b.non_null()?
            .energy(value)?
            .start_timestamp(None)?
            .end_timestamp(Some(stamp))?
            .start_systime(None)?
            .end_systime(None)?
            .apparent_energy(None)?
            .reactive_energy(None)?
            .end()
    }
}

/// Timestamp the bridge's snapshot when the correlated Zigbee read completed.
pub(crate) fn publish_snapshot(
    ctx: &impl rs_matter::dm::HandlerContext,
    ep: u16,
    attr: u32,
    value: i64,
    received: std::time::Instant,
) -> Result<u32, Error> {
    use rs_matter::{
        dm::EVENT_DATA_TAG,
        im::EventPriority,
        tlv::{TLVTag, TLVWrite},
    };
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let stamp = SystemTime::now()
        .checked_sub(received.elapsed())
        .and_then(|t| {
            t.duration_since(UNIX_EPOCH + Duration::from_secs(946684800))
                .ok()
        })
        .and_then(|s| u32::try_from(s.as_secs()).ok())
        .ok_or(ErrorCode::InvalidState)?;
    ctx.emit_event(
        ep,
        energy::FULL_CLUSTER.id,
        energy::EventId::CumulativeEnergyMeasured as _,
        EventPriority::Info,
        |mut w| {
            w.start_struct(&EVENT_DATA_TAG)?;
            w.start_struct(&TLVTag::Context(if attr == 1 { 0 } else { 1 }))?;
            w.i64(&TLVTag::Context(0), value)?;
            w.u32(&TLVTag::Context(2), stamp)?;
            w.end_container()?;
            Ok(w.end_container()?)
        },
    )?;
    Ok(stamp)
}

pub(crate) fn attributes(
    cluster: u32,
    quantities: &BTreeMap<(u32, u32), Accuracy>,
    voltage: bool,
) -> Vec<Attribute> {
    let base = metadata(cluster).expect("electrical cluster");
    base.attributes
        .iter()
        .filter(|a| {
            if a.id >= 0xfff8
                || matches!(a.id, 0..=2 | 8) && cluster == 0x90
                || a.id == 0 && cluster == 0x91
            {
                return true;
            }
            quantities.contains_key(&(cluster, a.id)) || cluster == 0x90 && a.id == 4 && voltage
        })
        .cloned()
        .collect()
}
pub(crate) fn with_attributes<'a>(
    cluster: u32,
    attrs: &'a [Attribute],
    quantities: &BTreeMap<(u32, u32), Accuracy>,
    power_mode: PowerMode,
) -> Cluster<'a> {
    let mut meta = metadata(cluster).expect("electrical cluster");
    meta.attributes = attrs;
    meta.with_attrs = |_, _, _| true;
    if cluster == 0x90 {
        meta.feature_map = match power_mode {
            PowerMode::Ac => power::Feature::ALTERNATING_CURRENT.bits(),
            PowerMode::Dc => power::Feature::DIRECT_CURRENT.bits(),
        };
    }
    if cluster == 0x91 {
        meta.feature_map = energy::Feature::CUMULATIVE_ENERGY.bits()
            | if quantities.contains_key(&(0x91, 1)) {
                energy::Feature::IMPORTED_ENERGY.bits()
            } else {
                0
            }
            | if quantities.contains_key(&(0x91, 2)) {
                energy::Feature::EXPORTED_ENERGY.bits()
            } else {
                0
            };
    }
    meta
}

pub(crate) fn metadata(id: u32) -> Option<Cluster<'static>> {
    Some(match id {
        0x90 => <Electrical as power::ClusterHandler>::CLUSTER,
        0x91 => <Electrical as energy::ClusterHandler>::CLUSTER,
        0x9c => <Electrical as topology::ClusterHandler>::CLUSTER,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_metadata_advertises_only_its_measured_quantities() {
        let a = Accuracy {
            minimum: -1_000_000,
            maximum: 1_000_000,
            fixed_max: 1,
        };
        let quantities = [(4, a), (5, a), (8, a)]
            .map(|(attr, a)| ((0x90, attr), a))
            .into_iter()
            .collect();
        let attrs = attributes(0x90, &quantities, false);
        let meta = with_attributes(0x90, &attrs, &quantities, PowerMode::Dc);
        assert_eq!(meta.feature_map, power::Feature::DIRECT_CURRENT.bits());
        assert_eq!(
            meta.attributes
                .iter()
                .filter(|a| a.id < 0xfff8)
                .map(|a| a.id)
                .collect::<Vec<_>>(),
            [0, 1, 2, 4, 5, 8]
        );
        assert!(PowerMode::Dc.permits(ElectricalQuantity::ActiveCurrent));
        assert!(!PowerMode::Dc.permits(ElectricalQuantity::RmsCurrent));
        assert_eq!(PowerMode::default(), PowerMode::Ac);
    }

    #[test]
    fn voltage_does_not_advertise_unmeasured_current_or_rms_quantities() {
        let metadata = voltage_metadata();
        for attribute in metadata.attributes {
            let visible = (metadata.with_attrs)(attribute, metadata.revision, metadata.feature_map);
            if matches!(attribute.id, 4 | 8) {
                assert!(visible);
            }
            if matches!(attribute.id, 5..=7 | 11..=13) {
                assert!(!visible);
            }
        }
        assert_eq!(
            metadata.feature_map,
            power::Feature::ALTERNATING_CURRENT.bits()
        );
    }
}
