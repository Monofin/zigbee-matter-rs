# Legacy Tuya covers through Window Covering

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, and the suite does not
> run against the current bridge ([why](../README.md#qualifying-a-migration)).
> They still describe the Zigbee side; they are not evidence for the current
> Matter side.

The reviewed `_TZE200_rddyvrci` and `_TZE200_cowvfni3` profiles support a
position-aware lift projection, with the installation's physical cover type in
the manifest. The shared device library still selects the exact manufacturer and
encodes each command. There is no MQTT dependency.

The important distinction is between **DP 2, a requested target**, and **DP 3,
an arrival/current-position report**. The previous shared decoder flattened
both into `position`. The Matter adapter now preserves their different meanings,
including for the development configuration API: a target echo cannot confirm
that a requested position was reached.

This interpretation follows the reviewed [converter's cover handler](https://github.com/Koenkk/zigbee-herdsman-converters/blob/ed29f80014f11cd3234e0e7371d1aace44e08982/src/lib/legacy.ts#L3501)
and its [manufacturer-documentation discussion](https://github.com/Koenkk/zigbee-herdsman-converters/issues/1159#issuecomment-614659802).
Those are protocol references, not proof that every firmware variant emits all
these reports. The converter's three-second stopped-state fallback is not used.

| Device observation or command | Matter behavior |
| --- | --- |
| DP 3 arrival | Current position, target at that position, and stopped status |
| DP 2 target after a known stationary arrival | Target and opening/closing direction; current position is not refreshed |
| DP 2 without a known origin, or a changed target during unobserved travel | Target; direction is unknown |
| Open, close or position command accepted | Requested target; consume the earlier stationary origin; no invented current position or motion |
| Stop command accepted without a fresh arrival | Target and motion become unknown until another physical report |
| DP 1 stop, and no arrival since the last move began | Stopped; current and target position null, as the motor does not say where it stands |
| Quiet interval | A complete stationary arrival remains known for the current membership; moving/uncertain observations expire independently; no fabricated stop |
| Uncertain write after submission | Retire the earlier target/direction inference; preserve physical reports received since admission; never resend the mutation |

A move whose arrival has not been heard stays unfinished, also across a restart
of the bridge: the target is kept, and the position from before the move is not
served as where the motor stands. The motor says that it stopped just after its
arrival; when only that is heard, the move is over and the position is unknown
until the next arrival. The next move from there shows no direction. The motors report an arrival once, and a lost
one is not repeated, so the bridge logs every message from a cover that gives
no position ("Cover: ... sent a message that gives no position"), with the
reason and its bytes.

Percentages are inverted from the device's percent-open convention to Matter's
percent-closed convention. Requests are rounded to the device's whole-percent
resolution, and the reported target reflects that actual representable value.
The two manufacturers retain their distinct Open/Close/Stop enum encodings.
A malformed multi-DP report is rejected atomically, including out-of-range
positions that the legacy decoder could otherwise truncate into valid values,
and a known position DP with the wrong wire datatype.
Controls through the optional development configuration interface update the
same standard cover view: position, action and reversal aliases cannot leave
an old stopped state visible through the other interface.

Command acknowledgements and uncertain outcomes are ordered at admission.
A physical report received during the transaction remains newer evidence even
if processing delivers it after the acknowledgement or timeout. Queued reports
from before admission cannot restore the motor's old stationary origin.

Motor-direction reversal is a single device command. Other Mode bits are
unsupported and must be rejected; they cannot be silently discarded. A command
acknowledgement does not establish a readback of the direction setting. The
adapter therefore does not invent `Mode` or `ConfigStatus` values, including
whether the mechanism uses an encoder or a timer.

Qualification must distinguish working standard controls from full consumer
interoperability. The native fixture covers both fabrics, both manufacturers,
arrival versus target, rejected and lost acknowledgements, expiry, recovery and
exactly one write per command. Home Assistant's cover schema requires Type,
OperationalStatus and current position; these become available after a DP 3
arrival. The actual HA 2026.11.3 consumer discovers the captured arrival-backed
cover without Mode or ConfigStatus. Its unknown-state behavior is a limitation:
omitting OperationalStatus prevents discovery, while providing raw `None` makes
its client parser substitute zero (Stopped), including after Opening. The
offline `qualification/ha_tuya_unknown.py` harness checks these explicit variants
using the installed discovery and entity classes. The
bridge on Weft always serves OperationalStatus: when the motion is unknown, the
Matter node works it out from the target and the current position. Those variants
therefore describe the earlier Matter stack.

Before an arrival observation, the current position is null. Apple Home's
handling of an initially unknown position and these physical motors'
report behavior still need a real-controller/device trial. This is not a claim
of complete Window Covering conformance or a verified Apple Home migration.
