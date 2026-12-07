# Colour controls and dimmable outlets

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

Scenes use the nine standard Color Control extension fields, including explicit defaults for unsupported fields. Recall acts only on the selected colour mode and confirms the active coordinates, mode and transition timer from its own physical readback. A CT-only endpoint uses the invariant mode 2, without requiring a nonexistent physical mode read. Missing values, malformed tuples and unknown confirmation cannot be treated as successful restoration. Scene records are fabric-scoped and persist across restart.

Ordinary `StoreScene` captures the exact confirmed hue privately beside the standard nine-field tuple. Recall uses an ordinary Hue/Saturation command and verifies the resulting hue, saturation, mode and timer. The supplement is bounded, fabric-scoped, copied and persisted with the scene; replacing a record with `AddScene` discards the old supplement. `ViewScene` never publishes an invented `CurrentHue` scene field or translates ordinary hue into a device-specific enhanced gamut index.

Revision 9 still cannot transfer an exact ordinary-hue scene through a `ViewScene`/`AddScene` round trip to a different bridge: its standard fields omit ordinary `CurrentHue`. An incoming mode-0 tuple without this bridge's private capture is rejected before any physical command. This is a wire-format limitation, distinct from exact local capture/recall, and is not described as interoperable scene export. The future `CurrentHue-scenable` refinement is outside the pinned schema.

References used for the implementation:

- [Matter 1.4.2 Application Cluster specification](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf), sections 1.4.7.3, 1.4.7.5, 1.4.9.2.6, 3.2.7.1 and 3.2.7.12: scene fields, value encodings and enhanced hue semantics.
- [Released Matter device catalogue](https://github.com/project-chip/connectedhomeip/blob/v1.5.0.1/src/app/zap-templates/zcl/data-model/chip/matter-devices.xml): Extended Color Light and Dimmable Plug-in Unit requirements.
- [Matter 1.6 Color Control schema](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.6/clusters/ColorControl.xml): revision 9 feature and scene metadata.
- Shared Zigbee codecs remain pinned by the workspace dependency revision; no MQTT runtime is imported.

`qualification/color_fixtures.py` exercises the Matter front end with two independent commissioning fabrics and a deterministic serial peer. It includes controls, unsolicited reports, invalid sentinels, refusal, missing confirmation, per-fabric scenes, restart and dimmable plug Lighting services. These are software qualification cases, not evidence that a particular physical lamp or Apple Home build has been tested; the aggregate qualification report records which cases have actually run.

`qualification/ordinary_hue_scenes.py` adds exact ordinary-hue capture and recall on both fabrics, restart and copy, replacement cleanup, duplicate-field handling, legal scene zero in a nonzero group and missing confirmation. It is a software qualification fixture, with execution status recorded by the aggregate run.
