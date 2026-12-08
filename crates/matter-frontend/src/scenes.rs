//! Scene projection for physical Zigbee lights. Stored scene values are Matter
//! values; recall uses the same correlated command/readback path as an invoke.
use crate::{
    ColorCommand, Kind, LevelAction, LevelCommand,
    model::View,
    power::{Operation, PowerCommand, dispatch_revision_scoped},
    scenes_core::{AttributeValuePairPush, SceneClusters, SceneData, SceneProgress},
};
use rs_matter::{
    dm::clusters::decl::scenes_management::{
        AttributeValuePairStruct, ExtensionFieldSetStructBuilder,
    },
    dm::{AttrId, ClusterId, EndptId, HandlerContext},
    error::{Error, ErrorCode},
    tlv::{TLVArray, TLVBuilderParent, TLVTag},
};
use std::{collections::BTreeMap, rc::Rc};

pub(crate) struct LightingScenes<'a> {
    pub view: Rc<View>,
    pub requests: crate::Commands,
    pub kinds: &'a BTreeMap<u16, Kind>,
}

impl LightingScenes<'_> {
    fn sample(&self, ep: u16, cluster: u32, attr: u32) -> Result<i64, Error> {
        self.view
            .values
            .borrow()
            .get(&(ep, cluster, attr))
            .copied()
            .ok_or(ErrorCode::InvalidState.into())
    }
    fn supports(&self, ep: u16, cluster: u32) -> bool {
        match (self.kinds.get(&ep), cluster) {
            (
                Some(
                    Kind::OnOffLight
                    | Kind::DimmableLight
                    | Kind::ColorTemperatureLight(_)
                    | Kind::ExtendedColorLight(_)
                    | Kind::DimmableOutlet
                    | Kind::Outlet,
                ),
                6,
            ) => true,
            (
                Some(
                    Kind::DimmableLight
                    | Kind::DimmableOutlet
                    | Kind::ColorTemperatureLight(_)
                    | Kind::ExtendedColorLight(_),
                ),
                8,
            ) => true,
            (Some(Kind::ColorTemperatureLight(_) | Kind::ExtendedColorLight(_)), 0x300) => true,
            _ => false,
        }
    }
    fn operation(
        &self,
        ep: u16,
        cluster: u32,
        avp: AttributeValuePairStruct<'_>,
        transition_ms: u32,
    ) -> Result<Option<Operation>, Error> {
        let fields = [
            avp.value_unsigned_8()?.is_some(),
            avp.value_signed_8()?.is_some(),
            avp.value_unsigned_16()?.is_some(),
            avp.value_signed_16()?.is_some(),
            avp.value_unsigned_32()?.is_some(),
            avp.value_signed_32()?.is_some(),
            avp.value_unsigned_64()?.is_some(),
            avp.value_signed_64()?.is_some(),
        ];
        if fields.iter().filter(|present| **present).count() != 1 {
            return Err(ErrorCode::ConstraintError.into());
        }
        let operation = match (cluster, avp.attribute_id()?) {
            (6, 0) => match avp.value_unsigned_8()?.ok_or(ErrorCode::ConstraintError)? {
                0 => Operation::Power(PowerCommand::Off),
                1 => Operation::Power(PowerCommand::On),
                _ => return Err(ErrorCode::ConstraintError.into()),
            },
            (8, 0) => {
                let Some(level) = scene_level(avp.value_unsigned_8()?)? else {
                    return Ok(None);
                };
                Operation::Level(LevelCommand::Action {
                    action: LevelAction::To {
                        level,
                        transition: Some(transition(transition_ms)?),
                    },
                    with_on_off: false,
                    mask: 1,
                    overrides: 1,
                })
            }
            (8, 4) => {
                // No bridged lighting kind implements the FQ feature. The
                // standard scene field still exists, but cannot drive output.
                avp.value_unsigned_16()?.ok_or(ErrorCode::ConstraintError)?;
                return Ok(None);
            }
            (0x300, 7) => {
                let mireds = avp.value_unsigned_16()?.ok_or(ErrorCode::ConstraintError)?;
                let limits = match self.kinds.get(&ep) {
                    Some(Kind::ColorTemperatureLight(limits)) => *limits,
                    Some(Kind::ExtendedColorLight(features)) => {
                        features.temperature.ok_or(ErrorCode::ConstraintError)?
                    }
                    _ => return Err(ErrorCode::InvalidState.into()),
                };
                if !(limits.min_mireds..=limits.max_mireds).contains(&mireds) {
                    return Err(ErrorCode::ConstraintError.into());
                }
                Operation::Color(ColorCommand::To {
                    mireds,
                    time: transition(transition_ms)?,
                    mask: 1,
                    overrides: 1,
                })
            }
            _ => return Err(ErrorCode::ConstraintError.into()),
        };
        Ok(Some(operation))
    }
    fn color_plan(
        &self,
        ep: u16,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        transition_ms: u32,
        data: &[u8],
    ) -> Result<(ColorCommand, BTreeMap<u32, i64>), Error> {
        let kind = *self.kinds.get(&ep).ok_or(ErrorCode::InvalidState)?;
        let mut fields = BTreeMap::new();
        for avp in avps.iter() {
            let avp = avp?;
            let id = avp.attribute_id()?;
            let typed = match id {
                1 | 0x4001 | 0x4002 | 0x4003 => avp.value_unsigned_8()?.map(i64::from),
                3 | 4 | 7 | 0x4000 | 0x4004 => avp.value_unsigned_16()?.map(i64::from),
                _ => return Err(ErrorCode::ConstraintError.into()),
            }
            .ok_or(ErrorCode::ConstraintError)?;
            let count = [
                avp.value_unsigned_8()?.is_some(),
                avp.value_signed_8()?.is_some(),
                avp.value_unsigned_16()?.is_some(),
                avp.value_signed_16()?.is_some(),
                avp.value_unsigned_32()?.is_some(),
                avp.value_signed_32()?.is_some(),
                avp.value_unsigned_64()?.is_some(),
                avp.value_signed_64()?.is_some(),
            ]
            .into_iter()
            .filter(|v| *v)
            .count();
            if count != 1 || fields.insert(id, typed).is_some() {
                return Err(ErrorCode::ConstraintError.into());
            }
        }
        color_plan(kind, fields, transition_ms, ordinary_hue(data)?)
    }
    fn targets(
        &self,
        ep: u16,
        cluster: u32,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        data: &[u8],
    ) -> Result<BTreeMap<u32, i64>, Error> {
        if cluster == 0x300 {
            return Ok(self.color_plan(ep, avps, 0, data)?.1);
        }
        let mut targets = BTreeMap::new();
        for avp in avps.iter() {
            let avp = avp?;
            let attr = avp.attribute_id()?;
            if cluster == 8 && attr == 4 {
                continue;
            }
            if cluster == 8 && attr == 0 && scene_level(avp.value_unsigned_8()?)?.is_none() {
                continue;
            }
            targets.insert(attr, expected(&avp)?);
        }
        Ok(targets)
    }
}

impl SceneClusters for LightingScenes<'_> {
    async fn settled(&self, ep: EndptId) {
        if let Some(revision) = self.requests.settled(ep).await {
            let _ = self
                .view
                .projected
                .subscribe()
                .wait_for(|projected| *projected >= revision)
                .await;
        }
    }
    fn capture_data(&self, ep: EndptId) -> Result<SceneData, Error> {
        let mut data = SceneData::new();
        if self.supports(ep, 0x300)
            && self.kinds[&ep].color().is_some_and(|f| f.hue_saturation)
            && self.sample(ep, 0x300, 0x4001)? == 0
        {
            let hue = u8::try_from(self.sample(ep, 0x300, 0)?)
                .ok()
                .filter(|h| *h < 255)
                .ok_or(ErrorCode::InvalidState)?;
            data.extend_from_slice(&[1, hue])
                .map_err(|_| ErrorCode::NoSpace)?;
        }
        Ok(data)
    }
    fn reserve(&self, ep: EndptId) -> Result<Option<crate::CommandPermit>, Error> {
        Ok(Some(self.requests.reserve_scene(ep)?))
    }
    fn changes(
        &self,
    ) -> Option<(
        tokio::sync::watch::Receiver<u64>,
        tokio::sync::watch::Receiver<u64>,
    )> {
        Some((self.view.projected.subscribe(), self.requests.changes()))
    }

    fn check_scenable(&self, cluster_id: ClusterId, attribute_id: AttrId) -> Option<bool> {
        match cluster_id {
            6 => Some(attribute_id == 0),
            8 => Some(matches!(attribute_id, 0 | 4)),
            0x300 => Some(SCENE_COLOR_ATTRIBUTES.contains(&attribute_id)),
            _ => None,
        }
    }

    fn capture<P: TLVBuilderParent>(&self, ep: EndptId, mut parent: P) -> Result<P, Error> {
        // Revision6 and later require the full nine-field extension. Values
        // for unsupported features are present with their specified defaults;
        // an implemented but unknown physical value is never replaced by one.
        if self.supports(ep, 0x300) {
            let fields = capture_color(self.kinds[&ep], |attr| self.sample(ep, 0x300, attr))?;
            let efs = ExtensionFieldSetStructBuilder::new(parent, &TLVTag::Anonymous)?
                .cluster_id(0x300)?;
            let mut avps = efs.attribute_value_list()?;
            for attr in SCENE_COLOR_ATTRIBUTES {
                let value = fields[&attr];
                avps = if matches!(attr, 1 | 0x4001 | 0x4002 | 0x4003) {
                    avps.push_u8(attr, value.try_into().map_err(|_| ErrorCode::InvalidState)?)?
                } else {
                    avps.push_u16(attr, value.try_into().map_err(|_| ErrorCode::InvalidState)?)?
                };
            }
            parent = avps.end()?.end()?;
        }
        // Set level while off, then restore the captured power.
        for (cluster, attr) in [(8, 0), (6, 0)] {
            if !self.supports(ep, cluster) {
                continue;
            }
            let value = self.sample(ep, cluster, attr)?;
            if (cluster == 6 && !(0..=1).contains(&value))
                || (cluster == 8 && !(1..=254).contains(&value))
            {
                return Err(ErrorCode::InvalidState.into());
            }
            let efs = ExtensionFieldSetStructBuilder::new(parent, &TLVTag::Anonymous)?
                .cluster_id(cluster)?;
            let mut avps = efs.attribute_value_list()?.push_u8(
                attr,
                u8::try_from(value).map_err(|_| ErrorCode::InvalidState)?,
            )?;
            if cluster == 8 {
                // Level 1.6.6.1 includes CurrentFrequency even without FQ.
                // Zero is its undefined value, never a physical measurement.
                avps = avps.push_u16(4, 0)?;
            }
            parent = avps.end()?.end()?;
        }
        Ok(parent)
    }

    fn validate(
        &self,
        ep: EndptId,
        cluster: ClusterId,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        transition_ms: u32,
        data: &[u8],
    ) -> Result<(), Error> {
        if !self.supports(ep, cluster) {
            return Ok(());
        }
        if cluster == 0x300 {
            self.color_plan(ep, avps, transition_ms, data)?;
            return Ok(());
        }
        let mut attributes = std::collections::BTreeSet::new();
        for avp in avps.iter() {
            let avp = avp?;
            if !attributes.insert(avp.attribute_id()?) {
                return Err(ErrorCode::ConstraintError.into());
            }
            self.operation(ep, cluster, avp, transition_ms)?;
        }
        Ok(())
    }

    fn matches_current(
        &self,
        ep: EndptId,
        cluster: ClusterId,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        data: &[u8],
    ) -> Result<bool, Error> {
        if !self.supports(ep, cluster) {
            return Ok(false);
        }
        let targets = self.targets(ep, cluster, avps, data)?;
        if targets.is_empty() {
            return Ok(true);
        }
        if let Some(attr) = match cluster {
            8 => Some(1),
            0x300 => Some(2),
            _ => None,
        } {
            if self.view.values.borrow().get(&(ep, cluster, attr)).copied() != Some(0) {
                return Ok(false);
            }
        }
        for (attr, expected) in targets {
            if self.view.values.borrow().get(&(ep, cluster, attr)).copied() != Some(expected) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn progress(
        &self,
        ep: EndptId,
        cluster: ClusterId,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        data: &[u8],
    ) -> Result<SceneProgress, Error> {
        if !self.supports(ep, cluster) {
            return Ok(SceneProgress::Invalidated);
        }
        let targets = self.targets(ep, cluster, avps, data)?;
        if targets.is_empty() {
            return Ok(SceneProgress::Complete);
        }
        let values = self.view.values.borrow();
        let remaining = match cluster {
            8 | 0x300 => match values
                .get(&(ep, cluster, if cluster == 8 { 1 } else { 2 }))
                .copied()
            {
                Some(v) if (0..i64::from(u16::MAX)).contains(&v) => v,
                _ => return Ok(SceneProgress::Invalidated),
            },
            _ => 0,
        };
        for (attr, expected) in targets {
            let Some(actual) = values.get(&(ep, cluster, attr)) else {
                return Ok(SceneProgress::Invalidated);
            };
            if *actual != expected && remaining == 0 {
                return Ok(SceneProgress::Invalidated);
            }
        }
        Ok(if remaining > 0 {
            SceneProgress::Transitioning
        } else {
            SceneProgress::Complete
        })
    }

    async fn apply<C: HandlerContext>(
        &self,
        ctx: &C,
        ep: EndptId,
        cluster: ClusterId,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        transition_ms: u32,
        data: &[u8],
    ) -> Result<bool, Error> {
        let permit = self.requests.reserve_scene(ep)?;
        self.apply_scoped(ctx, ep, cluster, avps, transition_ms, Some(&permit), data)
            .await
    }
    async fn apply_scoped<C: HandlerContext>(
        &self,
        _ctx: &C,
        ep: EndptId,
        cluster: ClusterId,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        transition_ms: u32,
        permit: Option<&crate::CommandPermit>,
        data: &[u8],
    ) -> Result<bool, Error> {
        if !self.supports(ep, cluster) {
            return Ok(false);
        }
        let permit = permit.ok_or(ErrorCode::InvalidState)?;
        if cluster == 0x300 {
            let (command, targets) = self.color_plan(ep, avps, transition_ms, data)?;
            let receipt = dispatch_revision_scoped(
                &self.requests,
                ep,
                Operation::Color(command),
                &self.view.projected,
                permit,
            )
            .await?;
            for (attr, target) in targets {
                confirm_receipt(&receipt.confirmed, (ep, cluster, attr), target)?;
            }
            return Ok(true);
        }
        for avp in avps.iter() {
            let avp = avp?;
            let path = (ep, cluster, avp.attribute_id()?);
            let expected = expected(&avp)?;
            let Some(operation) = self.operation(ep, cluster, avp, transition_ms)? else {
                continue;
            };
            let receipt = dispatch_revision_scoped(
                &self.requests,
                ep,
                operation,
                &self.view.projected,
                permit,
            )
            .await?;
            // An incomplete receipt is an uncertain result, even when its
            // sampled current value happens to equal the target. Never claim
            // acceptance based on an absent/unknown transition timer, and never
            // resend a mutation to obtain a more convenient response.
            confirm_receipt(&receipt.confirmed, path, expected)?;
        }
        Ok(true)
    }
}

const SCENE_COLOR_ATTRIBUTES: [u32; 9] = [3, 4, 0x4000, 1, 0x4002, 0x4003, 0x4004, 7, 0x4001];

fn color_features(kind: Kind) -> Result<crate::ColorFeatures, Error> {
    kind.color().ok_or(ErrorCode::ConstraintError.into())
}

fn capture_color(
    kind: Kind,
    mut sample: impl FnMut(u32) -> Result<i64, Error>,
) -> Result<BTreeMap<u32, i64>, Error> {
    let features = color_features(kind)?;
    let mode = if !features.hue_saturation && !features.xy {
        2
    } else {
        sample(0x4001)?
    };
    let fields: BTreeMap<u32, i64> = [
        (3, if features.xy { sample(3)? } else { 0 }),
        (4, if features.xy { sample(4)? } else { 0 }),
        (
            0x4000,
            if features.enhanced_hue {
                sample(0x4000)?
            } else {
                65535
            },
        ),
        (
            1,
            if features.hue_saturation {
                sample(1)?
            } else {
                255
            },
        ),
        (0x4002, 0),
        (0x4003, 0),
        (0x4004, 0),
        (
            7,
            if features.temperature.is_some() {
                sample(7)?
            } else {
                65535
            },
        ),
        (0x4001, mode),
    ]
    .into();
    for (&attr, &value) in &fields {
        let valid = match attr {
            3 | 4 => (0..=0xfeff).contains(&value),
            1 => !features.hue_saturation || (0..=254).contains(&value),
            7 => features.temperature.is_none_or(|l| {
                (i64::from(l.min_mireds)..=i64::from(l.max_mireds)).contains(&value)
            }),
            0x4000 => (0..=65535).contains(&value),
            _ => true,
        };
        if !valid {
            return Err(ErrorCode::InvalidState.into());
        }
    }
    let hue = if mode == 0 && features.hue_saturation {
        Some(
            u8::try_from(sample(0)?)
                .ok()
                .filter(|h| *h < 255)
                .ok_or(ErrorCode::InvalidState)?,
        )
    } else {
        None
    };
    color_plan(kind, fields.clone(), 0, hue)?;
    Ok(fields)
}

fn color_plan(
    kind: Kind,
    fields: BTreeMap<u32, i64>,
    transition_ms: u32,
    ordinary_hue: Option<u8>,
) -> Result<(ColorCommand, BTreeMap<u32, i64>), Error> {
    let features = color_features(kind)?;
    if fields.len() != SCENE_COLOR_ATTRIBUTES.len()
        || SCENE_COLOR_ATTRIBUTES
            .iter()
            .any(|attr| !fields.contains_key(attr))
    {
        return Err(ErrorCode::ConstraintError.into());
    }
    let get = |attr| fields[&attr];
    // Unsupported feature fields are required on the wire but ignored. Bounds
    // of supported, non-nullable scene values are saturated by Matter rules.
    let time = transition(transition_ms)?;
    let mode = get(0x4001).clamp(0, 3);
    if ordinary_hue.is_some() && (mode != 0 || !features.hue_saturation) {
        return Err(ErrorCode::ConstraintError.into());
    }
    let (command, mut targets) = match mode {
        0 if features.hue_saturation => {
            let hue = ordinary_hue
                .filter(|h| *h < 255)
                .ok_or(ErrorCode::ConstraintError)?;
            let saturation = get(1).clamp(0, 254);
            (
                ColorCommand::HueSaturation {
                    hue,
                    saturation: saturation as u8,
                    time,
                    mask: 1,
                    overrides: 1,
                },
                BTreeMap::from([(0, i64::from(hue)), (1, saturation)]),
            )
        }
        3 if features.enhanced_hue => {
            let hue = get(0x4000);
            let saturation = get(1).clamp(0, 254);
            if !(0..=65535).contains(&hue) {
                return Err(ErrorCode::ConstraintError.into());
            }
            (
                ColorCommand::EnhancedHueSaturation {
                    hue: hue as u16,
                    saturation: saturation as u8,
                    time,
                    mask: 1,
                    overrides: 1,
                },
                BTreeMap::from([(0x4000, hue), (1, saturation)]),
            )
        }
        1 if features.xy => {
            let x = get(3).clamp(0, 0xfeff);
            let y = get(4).clamp(0, 0xfeff);
            (
                ColorCommand::XyTo {
                    x: x as u16,
                    y: y as u16,
                    time,
                    mask: 1,
                    overrides: 1,
                },
                BTreeMap::from([(3, x), (4, y)]),
            )
        }
        2 if features.temperature.is_some() => {
            let limits = features.temperature.unwrap();
            let mireds = get(7).clamp(i64::from(limits.min_mireds), i64::from(limits.max_mireds));
            (
                ColorCommand::To {
                    mireds: mireds as u16,
                    time,
                    mask: 1,
                    overrides: 1,
                },
                BTreeMap::from([(7, mireds)]),
            )
        }
        // Unknown or unsupported modes cannot restore a physical colour.
        _ => return Err(ErrorCode::ConstraintError.into()),
    };
    // CT-only endpoints have a fixed mode; no physical mode read is required.
    if features.hue_saturation || features.xy {
        targets.insert(0x4001, mode);
    }
    Ok((command, targets))
}

/// Versioned implementation state for StoreScene's ordinary-hue capture.
/// Released Color Control has no CurrentHue EFS field. Preserve the physical
/// hue privately instead of inventing a conversion to the native enhanced gamut.
fn ordinary_hue(data: &[u8]) -> Result<Option<u8>, Error> {
    match data {
        [] => Ok(None),
        [1, hue @ 0..=254] => Ok(Some(*hue)),
        _ => Err(ErrorCode::ConstraintError.into()),
    }
}

fn transition(milliseconds: u32) -> Result<u16, Error> {
    // Zigbee transition fields use deciseconds; 0xffff is reserved.
    u16::try_from(milliseconds.div_ceil(100))
        .ok()
        .filter(|value| *value < u16::MAX)
        .ok_or(ErrorCode::ConstraintError.into())
}

fn scene_level(value: Option<u8>) -> Result<Option<u8>, Error> {
    // Scenes 1.4.7.3.2 interprets out-of-range nullable values as null.
    // Level 1.6.6.1 requires null scene targets to be ignored, not clamped
    // or sent to the lamp. LT CurrentLevel has the range 1..=254.
    let value = value.ok_or(ErrorCode::ConstraintError)?;
    Ok((1..=254).contains(&value).then_some(value))
}

fn expected(avp: &AttributeValuePairStruct<'_>) -> Result<i64, Error> {
    avp.value_unsigned_8()?
        .map(i64::from)
        .or(avp.value_unsigned_16()?.map(i64::from))
        .ok_or(ErrorCode::ConstraintError.into())
}

/// Require one correlated receipt, not a mixture of cache and later reports.
fn confirm_receipt(
    values: &[(crate::AttributePath, Option<i64>)],
    path: crate::AttributePath,
    target: i64,
) -> Result<(), Error> {
    let value = values
        .iter()
        .find(|(p, _)| *p == path)
        .and_then(|(_, v)| *v)
        .ok_or(ErrorCode::Failure)?;
    let remaining_attr = match path.1 {
        8 => Some(1),
        0x300 => Some(2),
        _ => None,
    };
    let remaining = if let Some(attr) = remaining_attr {
        values
            .iter()
            .find(|(p, _)| *p == (path.0, path.1, attr))
            .and_then(|(_, v)| *v)
            .filter(|v| (0..i64::from(u16::MAX)).contains(v))
            .ok_or(ErrorCode::Failure)?
    } else {
        0
    };
    if remaining == 0 && value != target {
        return Err(ErrorCode::Failure.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nullable_level_scene_values_are_ignored_without_inventing_a_target() {
        assert_eq!(scene_level(Some(0)).unwrap(), None);
        assert_eq!(scene_level(Some(255)).unwrap(), None);
        for level in 1..=254 {
            assert_eq!(scene_level(Some(level)).unwrap(), Some(level));
        }
        assert!(
            scene_level(None).is_err(),
            "wrong AVP type remains malformed"
        );
    }
    fn full_color() -> Kind {
        Kind::ExtendedColorLight(crate::ColorFeatures {
            hue_saturation: true,
            enhanced_hue: true,
            xy: true,
            temperature: Some(crate::ColorLimits {
                min_mireds: 153,
                max_mireds: 500,
            }),
            startup_temperature: false,
        })
    }
    fn color_fields(mode: i64) -> BTreeMap<u32, i64> {
        [
            (3, 10000),
            (4, 20000),
            (0x4000, 11264),
            (1, 88),
            (0x4002, 0),
            (0x4003, 0),
            (0x4004, 0),
            (7, 300),
            (0x4001, mode),
        ]
        .into()
    }
    #[test]
    fn colour_scene_uses_standard_fields_and_only_replays_the_active_colour() {
        let kind = full_color();
        let (command, targets) = color_plan(kind, color_fields(3), 250, None).unwrap();
        assert!(matches!(
            command,
            ColorCommand::EnhancedHueSaturation {
                hue: 11264,
                saturation: 88,
                time: 3,
                ..
            }
        ));
        assert_eq!(targets, [(0x4000, 11264), (1, 88), (0x4001, 3)].into());
        let (command, targets) = color_plan(kind, color_fields(1), 0, None).unwrap();
        assert!(matches!(
            command,
            ColorCommand::XyTo {
                x: 10000,
                y: 20000,
                ..
            }
        ));
        assert_eq!(targets.len(), 3);
        let mut fields = color_fields(1);
        fields.insert(3, 65535);
        assert!(matches!(
            color_plan(kind, fields, 0, None).unwrap().0,
            ColorCommand::XyTo { x: 65279, .. }
        ));
        let mut missing = color_fields(1);
        missing.remove(&0x4004);
        assert!(color_plan(kind, missing, 0, None).is_err());
        let mut future = color_fields(1);
        future.insert(0, 44);
        assert!(color_plan(kind, future, 0, None).is_err());
        assert!(
            color_plan(kind, color_fields(0), 0, None).is_err(),
            "ordinary hue is not a rev9 scene field"
        );
    }
    #[test]
    fn ordinary_hue_scene_uses_exact_capture_without_enhanced_conversion() {
        for enhanced in [false, true] {
            let mut features = full_color().color().unwrap();
            features.enhanced_hue = enhanced;
            let kind = Kind::ExtendedColorLight(features);
            let fields = capture_color(kind, |attr| {
                Ok(match attr {
                    0 => 213,
                    0x4001 => 0,
                    0x4000 => 1024, // Deliberately unrelated native gamut index.
                    1 => 88,
                    3 | 4 => 20000,
                    7 => 250,
                    _ => panic!("unexpected scene sample {attr:#x}"),
                })
            })
            .unwrap();
            assert!(!fields.contains_key(&0));
            let (command, targets) = color_plan(kind, fields.clone(), 100, Some(213)).unwrap();
            assert!(matches!(
                command,
                ColorCommand::HueSaturation {
                    hue: 213,
                    saturation: 88,
                    time: 1,
                    ..
                }
            ));
            assert_eq!(targets, [(0, 213), (1, 88), (0x4001, 0)].into());
            assert!(color_plan(kind, fields, 0, None).is_err());
        }
        assert_eq!(ordinary_hue(&[1, 213]).unwrap(), Some(213));
        for malformed in [&[1, 255][..], &[2, 42], &[1], &[1, 42, 0]] {
            assert!(ordinary_hue(malformed).is_err());
        }
        assert!(
            capture_color(full_color(), |attr| Ok(match attr {
                0 => -1,
                0x4001 => 0,
                7 => 250,
                _ => 10,
            }))
            .is_err()
        );
        assert!(color_plan(full_color(), color_fields(1), 0, Some(42)).is_err());
    }

    #[test]
    fn temperature_only_scene_has_all_nine_fields_without_a_physical_mode_read() {
        let features = crate::ColorFeatures {
            hue_saturation: false,
            enhanced_hue: false,
            xy: false,
            temperature: Some(crate::ColorLimits {
                min_mireds: 153,
                max_mireds: 500,
            }),
            startup_temperature: false,
        };
        let kind = Kind::ExtendedColorLight(features);
        let fields = capture_color(kind, |attr| {
            assert_eq!(attr, 7);
            Ok(250)
        })
        .unwrap();
        assert_eq!(fields.len(), 9);
        assert_eq!(fields[&0x4000], 65535);
        assert_eq!(fields[&1], 255);
        assert_eq!(fields[&0x4001], 2);
        assert_eq!(
            color_plan(kind, fields, 0, None).unwrap().1,
            [(7, 250)].into()
        );
        assert!(capture_color(kind, |_| Err(ErrorCode::InvalidState.into())).is_err());
    }
    #[test]
    fn equal_current_does_not_hide_missing_unknown_or_contradictory_completion() {
        for (cluster, timer) in [(8, 1), (0x300, 2)] {
            let path = (20, cluster, if cluster == 8 { 0 } else { 7 });
            for remaining in [None, Some(None), Some(Some(65535))] {
                let mut receipt = vec![(path, Some(120))];
                if let Some(remaining) = remaining {
                    receipt.push(((20, cluster, timer), remaining));
                }
                assert!(confirm_receipt(&receipt, path, 120).is_err());
            }
            assert!(
                confirm_receipt(
                    &[(path, Some(90)), ((20, cluster, timer), Some(0))],
                    path,
                    120
                )
                .is_err()
            );
            assert!(
                confirm_receipt(&[(path, None), ((20, cluster, timer), Some(4))], path, 120)
                    .is_err()
            );
            assert!(
                confirm_receipt(
                    &[(path, Some(90)), ((20, cluster, timer), Some(4))],
                    path,
                    120
                )
                .is_ok()
            );
            assert!(
                confirm_receipt(
                    &[(path, Some(120)), ((20, cluster, timer), Some(0))],
                    path,
                    120
                )
                .is_ok()
            );
        }
        assert!(confirm_receipt(&[((20, 6, 0), Some(1))], (20, 6, 0), 1).is_ok());
    }
}
