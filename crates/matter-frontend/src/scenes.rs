//! Scene projection for physical Zigbee lights. Stored scene values are Matter
//! values; recall uses the same correlated command/readback path as an invoke.
use crate::{
    ColorCommand, Kind, LevelAction, LevelCommand,
    model::View,
    power::{Operation, PowerCommand, dispatch_revision_scoped},
    scenes_core::{AttributeValuePairPush, SceneClusters, SceneProgress},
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
    ) -> Result<Operation, Error> {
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
                let level = avp.value_unsigned_8()?.ok_or(ErrorCode::ConstraintError)?;
                if level == u8::MAX {
                    return Err(ErrorCode::ConstraintError.into());
                }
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
        Ok(operation)
    }
    fn color_plan(
        &self,
        ep: u16,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        transition_ms: u32,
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
        color_plan(kind, fields, transition_ms)
    }
    fn targets(
        &self,
        ep: u16,
        cluster: u32,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
    ) -> Result<BTreeMap<u32, i64>, Error> {
        if cluster == 0x300 {
            return Ok(self.color_plan(ep, avps, 0)?.1);
        }
        avps.iter()
            .map(|avp| {
                let avp = avp?;
                Ok((avp.attribute_id()?, expected(&avp)?))
            })
            .collect()
    }
}

impl SceneClusters for LightingScenes<'_> {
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
            6 | 8 => Some(attribute_id == 0),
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
            parent = efs
                .attribute_value_list()?
                .push_u8(
                    attr,
                    u8::try_from(value).map_err(|_| ErrorCode::InvalidState)?,
                )?
                .end()?
                .end()?;
        }
        Ok(parent)
    }

    fn validate(
        &self,
        ep: EndptId,
        cluster: ClusterId,
        avps: &TLVArray<'_, AttributeValuePairStruct<'_>>,
        transition_ms: u32,
    ) -> Result<(), Error> {
        if !self.supports(ep, cluster) {
            return Ok(());
        }
        if cluster == 0x300 {
            self.color_plan(ep, avps, transition_ms)?;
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
    ) -> Result<bool, Error> {
        if !self.supports(ep, cluster) {
            return Ok(false);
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
        for (attr, expected) in self.targets(ep, cluster, avps)? {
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
    ) -> Result<SceneProgress, Error> {
        if !self.supports(ep, cluster) {
            return Ok(SceneProgress::Invalidated);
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
        for (attr, expected) in self.targets(ep, cluster, avps)? {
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
    ) -> Result<bool, Error> {
        let permit = self.requests.reserve_scene(ep)?;
        self.apply_scoped(ctx, ep, cluster, avps, transition_ms, Some(&permit))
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
    ) -> Result<bool, Error> {
        if !self.supports(ep, cluster) {
            return Ok(false);
        }
        let permit = permit.ok_or(ErrorCode::InvalidState)?;
        if cluster == 0x300 {
            let (command, targets) = self.color_plan(ep, avps, transition_ms)?;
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
            let operation = self.operation(ep, cluster, avp, transition_ms)?;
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
    color_plan(kind, fields.clone(), 0)?;
    Ok(fields)
}

fn color_plan(
    kind: Kind,
    fields: BTreeMap<u32, i64>,
    transition_ms: u32,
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
    let (command, mut targets) = match mode {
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
        // Ordinary CurrentHue is not scenable in ColorControl revision9.
        // Never claim a hue was restored from an unsupported enhanced field.
        _ => return Err(ErrorCode::ConstraintError.into()),
    };
    // CT-only endpoints have a fixed mode; no physical mode read is required.
    if features.hue_saturation || features.xy {
        targets.insert(0x4001, mode);
    }
    Ok((command, targets))
}

fn transition(milliseconds: u32) -> Result<u16, Error> {
    // Zigbee transition fields use deciseconds; 0xffff is reserved.
    u16::try_from(milliseconds.div_ceil(100))
        .ok()
        .filter(|value| *value < u16::MAX)
        .ok_or(ErrorCode::ConstraintError.into())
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
        let (command, targets) = color_plan(kind, color_fields(3), 250).unwrap();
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
        let (command, targets) = color_plan(kind, color_fields(1), 0).unwrap();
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
            color_plan(kind, fields, 0).unwrap().0,
            ColorCommand::XyTo { x: 65279, .. }
        ));
        let mut missing = color_fields(1);
        missing.remove(&0x4004);
        assert!(color_plan(kind, missing, 0).is_err());
        let mut future = color_fields(1);
        future.insert(0, 44);
        assert!(color_plan(kind, future, 0).is_err());
        assert!(
            color_plan(kind, color_fields(0), 0).is_err(),
            "ordinary hue is not a rev9 scene field"
        );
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
        assert_eq!(color_plan(kind, fields, 0).unwrap().1, [(7, 250)].into());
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
