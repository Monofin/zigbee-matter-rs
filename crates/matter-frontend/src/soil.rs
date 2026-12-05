//! Soil moisture is not relative humidity. Keep its own cluster, units and limits.
use crate::{Kind, model::View};
use rs_matter::{
    dm::{
        Cluster, ReadContext,
        clusters::decl::{
            globals::{MeasurementAccuracyStructBuilder, MeasurementTypeEnum},
            soil_measurement as soil,
        },
    },
    error::{Error, ErrorCode},
    tlv::{Nullable, TLVBuilderParent},
    with,
};
use std::{collections::BTreeMap, rc::Rc};
pub(crate) struct Soil<'a> {
    pub view: Rc<View>,
    pub kinds: &'a BTreeMap<u16, Kind>,
}
impl soil::ClusterHandler for Soil<'_> {
    const CLUSTER: Cluster<'static> = soil::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    fn soil_moisture_measured_value(&self, ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        self.view.read(ctx)
    }
    fn soil_moisture_measurement_limits<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        b: MeasurementAccuracyStructBuilder<P>,
    ) -> Result<P, Error> {
        match self.kinds.get(&ctx.attr().endpoint_id) {
            Some(Kind::SoilMoisture(a)) => a.write(MeasurementTypeEnum::SoilMoisture, b),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
}
