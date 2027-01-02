# Lighting services qualification

The Groups and Scenes Management additions are bench-qualified services. They
are not a claim that every mandatory behaviour of each Matter lighting device
type is complete, and are not approval for a house cutover.

## Implemented

- Fabric-scoped group membership, key-map integration, Identify-gated membership,
  durable membership, and removal scoped to the requesting fabric.
- Weft, the Matter stack, owns the group and scene tables and stores them with
  the rest of the node's state ([scene storage](SCENE-STORAGE.md)).
- Removing a group removes its scenes, so adding it again cannot bring them back.
- Scenes hold OnOff, CurrentLevel and colour for the supported light profiles.
  Outlets use OnOff. Scenes have names.
- A recall sends the device the matching ordinary commands in order, colour and
  level before On. A scene reserves its first command queue slot before
  superseding an earlier recall; a full queue returns Busy.
- The current scene is tracked separately for each endpoint and fabric. Any other
  change of state ends its SceneValid, and no scene is valid after a restart.
- 16 scene slots per endpoint, of which one fabric can use seven.
- Scenes belong to their fabric and are removed with it.

## Evidence and remaining work

> The bridge moved to [Weft](https://github.com/Monofin/weft) on 19 December
> 2026. The native two-fabric runs mentioned below were made on the earlier
> Matter stack. The suite was ported to the current bridge on 2 January 2027
> ([how to run it](../README.md#qualifying-a-migration)).

On the earlier stack, two independent native Matter controllers exercised
membership, Identify, fabric isolation, scene capture/recall, physical
command/readback, persistence failure, and restart/restore against a synthetic
serial coordinator. Encrypted Matter multicast was exercised with six members on
one fabric and two on another. This needs repeating on Weft. Weft's own tests
cover its Groups and Scenes servers.

The node holds up to 4,000 group memberships across its endpoints, of which one
fabric can use half, and eight group key sets per fabric including the identity
protection key set.

The scene projection covers OnOff, level, enhanced hue, XY and colour
temperature, and the ordinary hue of a light without enhanced hue in scenes it
stores itself; see [colour-controls.md](colour-controls.md).

The following light-profile gaps remain distinct from Groups and Scenes:

| Area | Remaining work |
| --- | --- |
| OnOff Lighting feature | Implemented for evidence-qualified physical servers: GlobalSceneControl, OnTime, OffWaitTime, StartUpOnOff, OffWithEffect, OnWithRecallGlobalScene and OnWithTimedOff. Two native Matter fabrics qualify NoFade, global-scene recall and physical timed-off against the synthetic serial coordinator, including bridge restart. Delayed effect completion remains unqualified. No host task executes a delayed Off. |
| Level Lighting feature | StartUpCurrentLevel is implemented with exact write/readback confirmation, including minimum-level value zero and the nullable previous-value setting. Lighting metadata requires sampled attributes, discovered commands and write-access evidence; older profiles do not advertise this feature. Two native fabrics qualify startup writes, direct configuration reads, explicit read failure, restart and subscription behaviour against the synthetic serial coordinator. |
| CT coupling | Qualify the Level Options coupling behaviour against the physical colour-temperature implementation, including bulbs lacking corresponding Zigbee functionality. |
| Long transitions | A scene transition may be up to 60,000 seconds in Matter, but the Zigbee field ends at 6,553.4 seconds, so a longer one is shortened to that. Qualify physical fades. |
| Identify | Exposed only for a configured, supported physical source. Audit mandatory device-type requirements for sources without Identify support before claiming those profiles conform. |
| Removal and restart | Qualify operational-fabric removal end to end as well as command-level isolation; test power loss at each persistence boundary, beyond injected pre-rename failures. |

The feature requirements were checked against the connectedhomeip
[OnOff data model](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.4/clusters/OnOff.xml)
and [Level Control data model](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.4/clusters/LevelControl.xml).
Those reference documents are not copied into this repository.

## Physical lighting ownership

This describes a lamp whose interview establishes these services. For the others,
see [bridge-emulated Lighting services](EMULATED-LIGHTING.md).

The physical Zigbee server owns its global scene, timed-off state machine and
nonvolatile startup settings. The bridge forwards the equivalent command once
and collects correlated attributes. Restarting the bridge does not execute
startup settings or reissue timer commands. Scheduled work only reads the device
at a deadline derived from its observed timers; shutdown drops that read work
with the radio session. Countdown attributes can be represented from fresh
physical observations and their ages, but their reaching zero never creates an
invented OnOff transition.

The complete profile requires typed samples for the OnOff lighting attributes,
received-command discovery for the six commands, and writable-access discovery
for its three writable attributes. Dimmable profiles also require the level
startup attribute, its write access and the eight basic level commands. A
simple descriptor or successful On command alone does not satisfy this gate.
Startup configuration reads obtain a new correlated physical readback, including
after restart or device reset; they do not treat expired measurements or old
session values as authoritative configuration. These reads do not cancel scene
continuations.

Both Level Options bits are passed through while preserving unrelated physical
flags; actual colour-temperature coupling remains a separate physical test.

## Lighting qualification boundaries

The native two-fabric trial on the earlier stack covered `OffWithEffect` NoFade, physical global-scene
capture/recall, timed-off and off-wait behaviour without a host Off command,
nullable startup settings and restoration after a bridge restart. A refused
configuration read fails rather than returning an old confirmed value, and a
startup subscription does not create a repeated read/notify cycle. Deterministic
level and colour-temperature fixtures finish a fade between the position and
RemainingTime reads; the terminal position is reread after confirmed timer zero.

Delayed `OffWithEffect` variants are validated and dispatched once, but their
final Off observation is not yet qualified. An immediate read can precede the
physical effect's completion. The completion path needs a device report or
read-only reconciliation supported by actual physical timer evidence; it must
not invent state or schedule a host Off command. These synthetic tests also do
not establish that a real lamp commits startup settings to nonvolatile memory
across loss of power. Physical bulb qualification remains necessary.
