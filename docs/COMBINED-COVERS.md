# Lift and tilt on one Window Covering endpoint

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, so they are evidence for
> the Zigbee side only. The suite was ported to the current bridge on 2 January
> 2027 and covers the Matter side
> ([how to run it](../README.md#qualifying-a-migration)).

An interviewed Zigbee `Tilt Blind - Lift and Tilt` (type 8) can expose one
standard Matter Window Covering endpoint with Lift, Tilt, PositionAwareLift
and PositionAwareTilt (FeatureMap `0x17`). Both closed-loop flags, both current
percentage attributes, both percentage commands, Mode and Shade status must
be established by the interview. A product name alone does not enable an axis.

Lift and tilt have independent current and target attributes. The bridge uses
the shared Zigbee cover codec, including the device's whole-percent resolution.
The Matter target reflects the whole percentage actually sent: a request for
15.50% becomes a 16% target, represented as 1600 hundredths. An acknowledgement
establishes that target, while only physical feedback establishes arrival.
Both protocols use percent closed, so changing
the device's motor-direction reversal does not apply a second coordinate inversion.

| Matter operation | Zigbee operation | Affected targets |
| --- | --- | --- |
| GoToLiftPercentage | GoToLiftPercentage (`0x05`) | Lift only |
| GoToTiltPercentage | GoToTiltPercentage (`0x08`) | Tilt only |
| UpOrOpen | Up/Open (`0x00`) | Both, fully open |
| DownOrClose | Down/Close (`0x01`) | Both, fully closed |
| StopMotion | Stop (`0x02`) | Both, from independent current-position reads |

Each operation sends one mutation. Missing acknowledgement does not replay it.
An uncertain operation retires older target/motion inference for the affected
axes, while retaining newer physical reports. A failed position read after Stop
leaves that target unknown; it does not borrow the other axis's value. Restart
and membership retirement clear transient observations and startup reads reacquire
both axes.

There is a protocol information limit. Zigbee Shade Configuration provides one
adjusting flag and one direction flag. On a two-axis motor these cannot identify
whether lift, tilt or both are moving. A not-adjusting report supports Stopped;
an adjusting report leaves the motion unknown to the bridge. Matter
OperationalStatus cannot say so: the Matter node then works it out from each
axis's target and current position. The bridge neither copies global motion into
both axes nor uses the reserved Matter motion encoding as an unknown value. Positions remain
independently readable; a Zigbee null percentage explicitly clears only its own
axis. Full per-axis motion indication needs a reviewed device-specific source.

These decisions follow Matter's [Window Covering command and operational-status
definitions](https://csa-iot.org/wp-content/uploads/2023/10/Matter-1.2-Application-Cluster-Specification.pdf#page=359)
and the [Project CHIP cluster model](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.4.2/clusters/WindowCovering.xml).
The existing single-axis and legacy Tuya projections retain their own semantics.
Legacy Tuya position datapoints do not establish combined-axis capability.

`qualification/combined_cover_fixtures.py` exercises the standard endpoint from
two independent native Matter fabrics, including both axes' subscriptions,
independent commands, open/close/stop, reversal, unknown reports, missing/refused
responses and the suite's restart phase. Synthetic qualification establishes the
implementation's protocol behavior. It does not establish how every Apple Home
or HA release presents an unavailable motion attribute, or replace a physical
combined-motor trial.
