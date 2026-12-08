# Lighting services qualification

The Groups and Scenes Management additions are bench-qualified services. They
are not a claim that every mandatory behaviour of each Matter lighting device
type is complete, and are not approval for a house cutover.

## Implemented

- Fabric-scoped group membership, key-map integration, Identify-gated membership,
  durable membership, and removal scoped to the requesting fabric.
- Associated scenes are deleted durably before group membership is removed, so
  removing and re-adding a group cannot resurrect them. This is ordered, not
  multi-key atomic: if the later membership write fails, the group remains but
  its scenes are already gone. The command returns an error.
- Strict group persistence errors, with the original in-memory membership and
  name restored if storage rejects a mutation. No success response is returned
  for failed storage.
- Fabric- and endpoint-scoped scenes, including stored OnOff, CurrentLevel and
  colour temperature for the supported light profiles. Outlets use OnOff.
- Scenes are staged, persisted, then published in memory. Persistence failures
  do not expose partial copy, store, or removal operations.
- Recall validates all field sets and the effective transition before the first
  radio command. Scene validity follows correlated device readback and frontend
  projection acknowledgement. A final comparison with confirmed state prevents
  an unfinished transition or concurrent change from being labelled valid.
- A scene reserves its first command queue slot before superseding an earlier
  recall. A full queue returns Busy and preserves the earlier pending completion.
  Every cloned scene permit shares that single reservation.
- A timed recall requires both a valid current value and RemainingTime in its
  correlated receipt. An absent/unknown timer returns Failure even if the current
  value happens to equal the target. Background readback can still reconcile
  physical state, but cannot convert that uncertain recall into SceneValid.
- A process restart preserves scene records but clears SceneValid until physical
  state is verified. Current scene bookkeeping is independent for each endpoint
  and each fabric. A changed or expired physical value invalidates the scene.
- 128 scene slots per endpoint, independently allocated across its fabrics,
  with 192-byte field-set capacity and a 32 KiB persistence scratch buffer.
  Each endpoint has a separate durable partition; one endpoint cannot consume
  another's advertised capacity. Worst-case serialization checks the actual
  partition envelope, including private scene capture and fabric generations.
- Scenes belong to a verified fabric identity. A removed fabric or a reused
  FabricIndex cannot recover a previous owner's scenes. Older records without
  a verifiable owner remain in storage for rollback. See [scene storage](SCENE-STORAGE.md).

The adapted Groups and Scenes handlers retain their upstream Apache-2.0 notices;
see `THIRD-PARTY.md` for the pinned source and adaptations.

## Evidence and remaining work

Two independent native Matter controllers exercise membership, Identify, fabric
isolation, scene capture/recall, physical command/readback, persistence failure,
and restart/restore against a synthetic serial coordinator. The qualified
storage error is a failure before atomic file replacement; an operating-system
error after rename but during directory sync can still leave an uncertain
on-disk outcome. Startup must fail visibly if its persisted data cannot be read.

Native encrypted Matter multicast was exercised with six members on one fabric
and two on another, using equal group identifiers and public test epoch keys.
Only the intended fabric members changed; removing one member stopped its later
group commands. This qualifies the encrypted command path on the isolated serial
fixture, not physical-radio multicast performance. The new commission phase
passed; complete restart qualification of this revision remains pending.
The pinned stack defaults to three endpoints **per group**, with upstream size
features only up to five. The local node-core adaptation raises this application
profile to 128 endpoints per group, 32 groups and five key sets per fabric, for
up to five fabrics. Upstream defaults are preserved for other consumers.
The full-capacity serialization test fills every group and key set across all
five fabrics: each fabric requires 15,021 bytes, within the 32 KiB persistence
buffer. The complete fixed-size fabric allocation is 60,408 bytes. The test
also rejects endpoint 129 and group 33 and checks a persisted round trip.
See `vendor/rs-matter-node-core/UPSTREAM.md` in matter-bridge-rs for the exact pinned adaptation.
Scenes have no SceneNames feature. The physical scene projection covers OnOff,
level, ordinary/native-enhanced hue, XY and colour temperature. Ordinary hue is
retained privately with the standard scene tuple; it is not invented as a new
wire field. See [colour-controls.md](colour-controls.md) for the wire export limit.
AddScene canonicalises repeated clusters and attributes using the last occurrence.
Scene zero is legal in nonzero groups. CopyScene can replace an existing record
at capacity; CopyAll keeps earlier successful copies when a later copy exhausts
space, as required by the cluster specification.
Level scenes retain typed null brightness (0 or 255 for these Lighting endpoints)
but ignore it during recall; other scene fields still apply. The standard
CurrentFrequency scene field is present as zero/undefined even though these
endpoints do not implement Frequency. It is ignored on recall and never becomes
a claimed measurement or radio command. Wrongly typed fields still fail complete
scene preflight before any physical mutation.

The following light-profile gaps remain distinct from Groups and Scenes:

| Area | Remaining work |
| --- | --- |
| OnOff Lighting feature | Implemented for evidence-qualified physical servers: GlobalSceneControl, OnTime, OffWaitTime, StartUpOnOff, OffWithEffect, OnWithRecallGlobalScene and OnWithTimedOff. Two native Matter fabrics qualify NoFade, global-scene recall and physical timed-off against the synthetic serial coordinator, including bridge restart. Delayed effect completion remains unqualified. No host task executes a delayed Off. |
| Level Lighting feature | StartUpCurrentLevel is implemented with exact write/readback confirmation, including minimum-level value zero and the nullable previous-value setting. Lighting metadata requires sampled attributes, discovered commands and write-access evidence; older profiles do not advertise this feature. Two native fabrics qualify startup writes, direct configuration reads, explicit read failure, restart and subscription behaviour against the synthetic serial coordinator. |
| CT coupling | Qualify the Level Options coupling behaviour against the physical colour-temperature implementation, including bulbs lacking corresponding Zigbee functionality. |
| Long transitions | Level/CT recall currently rejects transitions that cannot fit the Zigbee decisecond field; no silent truncation or fabricated completion. A confirmed in-progress transition leaves SceneValid false. Completion is event-driven: all relevant values must reach the target with confirmed RemainingTime zero. New endpoint control, scene-table changes, missing state and restart cancel pending validity; they never replay commands. Native qualification pending for this revision. |
| Identify | Exposed only for a configured, supported physical source. Audit mandatory device-type requirements for sources without Identify support before claiming those profiles conform. |
| Removal and restart | Qualify operational-fabric removal end to end as well as command-level isolation; test power loss at each persistence boundary, beyond injected pre-rename failures. |

The feature requirements were checked against the connectedhomeip
[OnOff data model](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.4/clusters/OnOff.xml)
and [Level Control data model](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.4/clusters/LevelControl.xml).
Those reference documents are not copied into this repository.

## Physical lighting ownership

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

The native two-fabric trial covers `OffWithEffect` NoFade, physical global-scene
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
