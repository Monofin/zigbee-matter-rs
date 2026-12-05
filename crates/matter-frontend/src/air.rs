//! Numeric air measurements share the Matter Concentration Measurement base cluster.
//! An overall air-quality rating needs an independent source or a qualified algorithm.
use crate::model::View;
use rs_matter::{
    dm::{
        Cluster, ReadContext,
        clusters::decl::{
            air_quality, carbon_dioxide_concentration_measurement as co2,
            carbon_monoxide_concentration_measurement as co,
            formaldehyde_concentration_measurement as hcho,
            globals::{MeasurementMediumEnum, MeasurementUnitEnum},
            nitrogen_dioxide_concentration_measurement as no2,
            ozone_concentration_measurement as ozone, pm_25_concentration_measurement as pm25,
        },
    },
    error::Error,
    tlv::Nullable,
    with,
};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AirSubstance {
    CarbonMonoxide,
    CarbonDioxide,
    NitrogenDioxide,
    Ozone,
    Formaldehyde,
    Pm25Mass,
}

impl AirSubstance {
    pub(crate) fn metadata(self) -> Cluster<'static> {
        match self {
            Self::CarbonMonoxide => <Concentration as co::ClusterHandler>::CLUSTER,
            Self::CarbonDioxide => <Concentration as co2::ClusterHandler>::CLUSTER,
            Self::NitrogenDioxide => <Concentration as no2::ClusterHandler>::CLUSTER,
            Self::Ozone => <Concentration as ozone::ClusterHandler>::CLUSTER,
            Self::Formaldehyde => <Concentration as hcho::ClusterHandler>::CLUSTER,
            Self::Pm25Mass => <Concentration as pm25::ClusterHandler>::CLUSTER,
        }
    }

    pub fn cluster(self) -> u32 {
        match self {
            Self::CarbonMonoxide => co::FULL_CLUSTER.id,
            Self::CarbonDioxide => co2::FULL_CLUSTER.id,
            Self::NitrogenDioxide => no2::FULL_CLUSTER.id,
            Self::Ozone => ozone::FULL_CLUSTER.id,
            Self::Formaldehyde => hcho::FULL_CLUSTER.id,
            Self::Pm25Mass => pm25::FULL_CLUSTER.id,
        }
    }
}

pub(crate) struct Overall(pub Rc<View>);
impl air_quality::ClusterHandler for Overall {
    const CLUSTER: Cluster<'static> = air_quality::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.0.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.0.measurement_version.changed();
    }
    fn air_quality(&self, _: impl ReadContext) -> Result<air_quality::AirQualityEnum, Error> {
        Ok(air_quality::AirQualityEnum::Unknown)
    }
}

pub(crate) struct Concentration(pub Rc<View>);

macro_rules! concentration {
    ($module:ident, $unit:ident) => {
        impl $module::ClusterHandler for Concentration {
            const CLUSTER: Cluster<'static> = $module::FULL_CLUSTER
                .with_features($module::Feature::NUMERIC_MEASUREMENT.bits())
                .with_attrs(with!(required; $module::AttributeId::MeasuredValue |
                    $module::AttributeId::MinMeasuredValue | $module::AttributeId::MaxMeasuredValue |
                    $module::AttributeId::MeasurementUnit))
                .with_cmds(with!());

            fn dataver(&self) -> u32 { self.0.measurement_version.get() }
            fn dataver_changed(&self) { self.0.measurement_version.changed(); }
            fn measured_value(&self, ctx: impl ReadContext) -> Result<Nullable<f32>, Error> {
                let path = crate::model::path(&ctx);
                let reading = self.0.values.borrow().get(&path)
                    .map(|bits| f32::from_bits(*bits as u32)).filter(|v| v.is_finite());
                Ok(match reading { Some(n) => Nullable::some(n), None => Nullable::none() })
            }
            fn min_measured_value(&self, _: impl ReadContext) -> Result<Nullable<f32>, Error> {
                Ok(Nullable::none())
            }
            fn max_measured_value(&self, _: impl ReadContext) -> Result<Nullable<f32>, Error> {
                Ok(Nullable::none())
            }
            fn measurement_unit(&self, _: impl ReadContext) -> Result<MeasurementUnitEnum, Error> {
                Ok(MeasurementUnitEnum::$unit)
            }
            fn measurement_medium(&self, _: impl ReadContext) -> Result<MeasurementMediumEnum, Error> {
                Ok(MeasurementMediumEnum::Air)
            }
        }
    };
}
concentration!(co, PPM);
concentration!(co2, PPM);
concentration!(no2, PPM);
concentration!(ozone, PPM);
concentration!(hcho, PPM);
concentration!(pm25, UGM3);
