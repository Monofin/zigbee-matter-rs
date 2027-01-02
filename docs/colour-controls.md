# Colour controls and dimmable outlets

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, so they are evidence for
> the Zigbee side only. The suite was ported to the current bridge on 2 January
> 2027 and covers the Matter side
> ([how to run it](../README.md#qualifying-a-migration)).

An interviewed colour endpoint supplies its Zigbee ColorCapabilities. The bridge exposes ordinary hue/saturation, native enhanced hue, XY and colour-temperature features independently. Enhanced hue requires the physical capability bit and ordinary hue/saturation; colour-loop capability is not advertised. Temperature bounds, the level-coupling limit and startup behaviour require evidence from the same endpoint. The mandatory coupling limit is read from the device and invalidates on an unknown report; it is never substituted with the gamut minimum. The CT feature is admitted only with its required physical startup support.

| Interface | Behaviour |
| --- | --- |
| Hue/saturation | All seven ordinary commands use the shared ZCL codecs. |
| Enhanced hue | The four enhanced commands preserve native 16-bit hue, rate and step fields. They are available only on a physically capable endpoint. |
| XY | MoveToColor, MoveColor and StepColor preserve signed rates/steps and the standard coordinate range. |
| State | Coordinates, ordinary mode and enhanced mode come from physical replies/reports. Enhanced mode 3 has ordinary mode 0; an ordinary mode 0 observation alone cannot prove enhanced mode. |
| Transitions | RemainingTime is a physical observation. A zero timer triggers subsequent coordinate and mode reads so a sampled intermediate colour is not labelled final. Reads contain at most six attributes per exchange and retain their actual receipt timestamps. |
| Dimmable outlet | Dimmable Plug-in Unit requires the Lighting features of On/Off and Level Control, including physical startup settings, global scene and timed-off behaviour. Qualification requires physical evidence for those services. CurrentLevel and OnLevel are in 1–254; a zero command target turns output off and the physical level is read back. |

The Extended Color Light device type requires XY and colour temperature. A feature-bearing implementation must not select that descriptor for an HS-only or XY-only endpoint. Feature bits and device types are validated separately.

Scenes use the nine standard Color Control extension fields, including explicit defaults for unsupported fields. Weft stores and recalls them. A recall acts on the stored colour mode, or on XY when the light does not have that mode, and the bridge sends the matching colour command to the light. A colour field set that lacks a field is rejected. Scene records are fabric-scoped and persist across restart.

The standard fields hold `EnhancedCurrentHue` but not ordinary `CurrentHue`. For a light with ordinary hue/saturation and no enhanced hue, StoreScene keeps the hue privately beside the scene, and CopyScene and RecallScene carry it. Controllers do not see it, so a scene that a controller writes with AddScene has no hue for such a light: recalling it restores the saturation and leaves the hue as it is. The same goes for a scene stored before the bridge kept the hue; store it again. A light with both is recalled in the hue mode it was stored in. Scenes in enhanced hue, XY and colour temperature restore their colour.

References used for the implementation:

- [Matter 1.4.2 Application Cluster specification](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf), sections 1.4.7.3, 1.4.7.5, 1.4.9.2.6, 3.2.7.1 and 3.2.7.12: scene fields, value encodings and enhanced hue semantics.
- [Released Matter device catalogue](https://github.com/project-chip/connectedhomeip/blob/v1.5.0.1/src/app/zap-templates/zcl/data-model/chip/matter-devices.xml): Extended Color Light and Dimmable Plug-in Unit requirements.
- [Matter 1.6 Color Control schema](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.6/clusters/ColorControl.xml): revision 9 feature and scene metadata.
- Shared Zigbee codecs remain pinned by the workspace dependency revision; no MQTT runtime is imported.

`qualification/color_fixtures.py` exercises the Matter front end with two independent commissioning fabrics and a deterministic serial peer. It includes controls, unsolicited reports, invalid sentinels, refusal, missing confirmation, per-fabric scenes, restart and dimmable plug Lighting services. These are software qualification cases, not evidence that a particular physical lamp or Apple Home build has been tested; the aggregate qualification report records which cases have actually run.

`qualification/ordinary_hue_scenes.py` tests scenes stored in ordinary hue/saturation.
