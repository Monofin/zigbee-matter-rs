//! A discrete operating setting, independent of the backend's protocol.
use crate::{
    Operation,
    model::{View, path},
    power::dispatch,
};
use rs_matter::{
    dm::{
        ArrayAttributeRead, Cluster, InvokeContext, ReadContext,
        clusters::decl::mode_select as modes,
    },
    error::{Error, ErrorCode},
    tlv::{Nullable, TLVBuilderParent, Utf8StrBuilder},
    with,
};
use std::{collections::BTreeMap, rc::Rc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    pub description: String,
    /// Stable mode numbers are positions in this list, never alphabetic sorting.
    pub labels: Vec<String>,
}
impl Definition {
    pub fn valid(&self) -> bool {
        !self.description.is_empty()
            && self.description.len() <= 64
            && (2..=255).contains(&self.labels.len())
            && self.labels.iter().all(|s| !s.is_empty() && s.len() <= 64)
            && self
                .labels
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == self.labels.len()
    }
    fn write<P: TLVBuilderParent>(
        &self,
        index: usize,
        out: modes::ModeOptionStructBuilder<P>,
    ) -> Result<P, Error> {
        let label = self.labels.get(index).ok_or(ErrorCode::ConstraintError)?;
        out.label(label.as_str())?
            .mode(index as u8)?
            .semantic_tags()?
            .end()?
            .end()
    }
}

pub(crate) struct Modes<'a> {
    pub view: Rc<View>,
    pub definitions: &'a BTreeMap<u16, Definition>,
    pub requests: crate::Commands,
}
impl Modes<'_> {
    fn definition(&self, endpoint: u16) -> Result<&Definition, Error> {
        self.definitions
            .get(&endpoint)
            .ok_or(ErrorCode::InvalidState.into())
    }
}
impl modes::ClusterAsyncHandler for Modes<'_> {
    const CLUSTER: Cluster<'static> = modes::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!(modes::CommandId::ChangeToMode))
        .with_events(with!());
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    async fn description<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        out: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(out.set(&self.definition(ctx.attr().endpoint_id)?.description)?)
    }
    async fn standard_namespace(&self, _: impl ReadContext) -> Result<Nullable<u16>, Error> {
        // The labels describe this device's setting; no unassigned semantic tags.
        Ok(Nullable::none())
    }
    async fn supported_modes<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        out: ArrayAttributeRead<
            modes::ModeOptionStructArrayBuilder<P>,
            modes::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        let definition = self.definition(ctx.attr().endpoint_id)?;
        match out {
            ArrayAttributeRead::ReadAll(mut a) => {
                for i in 0..definition.labels.len() {
                    a = definition.write(i, a.push()?)?;
                }
                a.end()
            }
            ArrayAttributeRead::ReadOne(i, a) => definition.write(i as usize, a),
            ArrayAttributeRead::ReadNone(a) => a.end(),
        }
    }
    async fn current_mode(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        let definition = self.definition(ctx.attr().endpoint_id)?;
        let value = self
            .view
            .values
            .borrow()
            .get(&path(&ctx))
            .copied()
            .ok_or(ErrorCode::InvalidState)?;
        let value = u8::try_from(value).map_err(|_| ErrorCode::InvalidState)?;
        if usize::from(value) >= definition.labels.len() {
            return Err(ErrorCode::InvalidState.into());
        }
        Ok(value)
    }
    async fn handle_change_to_mode(
        &self,
        ctx: impl InvokeContext,
        request: modes::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        let endpoint = ctx.cmd().endpoint_id;
        let value = request.new_mode()?;
        if usize::from(value) >= self.definition(endpoint)?.labels.len() {
            return Err(ErrorCode::ConstraintError.into());
        }
        dispatch(&self.requests, endpoint, Operation::SelectMode(value)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mode_labels_are_bounded_unique_and_preserve_identity() {
        let mut d = Definition {
            description: "Startup behaviour".into(),
            labels: vec!["Off".into(), "On".into(), "Previous".into()],
        };
        assert!(d.valid());
        d.labels.push("On".into());
        assert!(!d.valid());
        d.labels = vec!["Only one".into()];
        assert!(!d.valid());
    }
}
