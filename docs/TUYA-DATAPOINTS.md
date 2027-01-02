# Reviewed Tuya datapoint ports

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, and the suite does not
> run against the current bridge ([why](../README.md#qualifying-a-migration)).
> They still describe the Zigbee side; they are not evidence for the current
> Matter side.

The bridge imports `zigbee-devices::tuya::household::Device` from the locked
shared library. That library owns manufacturer matching, DP numbers, wire types,
scaling, alternate report commands and write encodings. `src/tuya.rs` translates
its decoded values into typed Matter observations and manages report-confirmed
controls. No MQTT client, topic or discovery payload is involved.

A completed interview must match the configured IEEE address and endpoint.
The manufacturer, model, HA profile and EF00 server must select a reviewed device;
TS0601 by itself is not a match. `--describe` distinguishes standard projections,
development-API-only functions and unmapped fields. A development cluster path
is not a consumer integration. A standard projection is not, by itself, proof of
Apple Home or Home Assistant interoperability.

## Not served on Weft

Two kinds of endpoint described in this guide are refused when the bridge starts,
because the Matter side does not serve them since the move to Weft. The reviewed
decoders and the control code for them are still there.

- **Reviewed Tuya outlets**: `state` of the metered switch, and `state_left` and
  `state_right` of the double socket. Matter requires an outlet to have the OnOff
  Lighting feature, and the bridge does not provide it for a Tuya datapoint.
- **The diagnostic cluster** `0xFFF1FC00` (`device_configuration`), described under
  [Additional configuration and diagnostic functions](#additional-configuration-and-diagnostic-functions).

The other projections in the table below are served: power, energy, voltage and the
Mode Select settings of the same devices included.

## Implemented functions

| Reviewed family | Property | Matter representation |
| --- | --- | --- |
| Soil sensor | `battery`, `battery_state` | Power Source percentage and advisory charge level, on the temperature and moisture endpoints; cell chemistry remains unspecified |
| Soil sensor | `temperature_unit` | Mode Select: display Celsius/Fahrenheit; measured temperature remains Celsius |
| Soil sensor | `temperature` | Temperature Measurement, signed centidegrees Celsius |
| Soil sensor | `soil_moisture` | Soil Measurement (0x0430), whole percent; configured instrument limits and accuracy |
| Radar | `presence` | Occupancy Sensing with the Radar feature |
| Radar | `radar_sensitivity` | Boolean State Configuration, 0–9, co-located with occupancy |
| Radar | `fading_time` | Occupancy HoldTime, whole seconds 1–1500; requires an evidenced default |
| Radar | `illuminance` | Illuminance Measurement; lux converted to the standard logarithmic value |
| Both metered families | `power_on_behavior` | Mode Select: off/on/previous, without claiming unsupported OnOff Lighting commands |
| Both metered families | `backlight_mode` | Mode Select indicator setting with reviewed OFF/ON choices |
| Both metered families | `voltage` | Electrical Power Measurement Voltage in mV, with independent calibration and co-located ActivePower |
| Double socket | `child_lock` | Mode Select: unlocked/locked; does not pretend to be a door lock or outlet |
| Legacy covers | `position`, open/close/stop, reversal | Standard Window Covering controls; target and arrival kept separate; [limitations](TUYA-COVERS.md) |
| Metered switch | `state` | On/Off outlet with confirmed control; [not served on Weft](#not-served-on-weft) |
| Metered switch | `power` | Electrical Power Measurement, mW; configured accuracy |
| Double socket | `state_left`, `state_right` | Two independently identified On/Off endpoints; [not served on Weft](#not-served-on-weft) |
| Double socket | `power`, `energy` | Shared Electrical Power/Energy Measurement, mW/mWh; configured accuracy |

The source profiles cover `_TZE284_oitavov2`, `_TZE204_qasjif9e`,
`_TZE200_gbagoilo`, `_TZE284_xnwxmj8z` and `_TZE284_lq0ffndf`.
The same reviewed decoder handles ordinary and allowed alternate report forms.
An invalid multi-DP frame is rejected as a whole. A valid report updates only the
properties it actually contains; sibling measurements retain their own age.
Values outside the configured Matter instrument range become unknown.

The Radar feature is the authoritative modality. Matter specifies PIR values for
the deprecated legacy sensor-type fields when none of PIR, ultrasonic or contact
is supported; those compatibility values do not change the advertised Radar feature.
See the [Occupancy Sensing specification](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf).

## Configuration and identity

Add a reviewed property selector to a source in the private manifest:

```json
{
  "ieee": "112233445566005a",
  "endpoint": 1,
  "matter_endpoint": 100,
  "kind": "outlet",
  "interview": "socket-interview.jsonl",
  "tuya": {"property": "state_left"}
}
```

For the other socket use `state_right` and a different Matter endpoint. Shared
power and energy can share an electrical endpoint, but must not be assigned to
both relay endpoints as if each had its own meter. The bridge rejects duplicate
physical properties and incompatible channel composition. Standard-cluster and
Tuya observation paths cannot both own the same Matter endpoint.

Measurement examples for `kind` are `temperature`, `illuminance`,
`{"occupancy":"radar"}`, and
`{"soil_moisture":{"minimum":0,"maximum":100,"fixed_max":5}}`.
The last values illustrate configuration only: obtain the actual accuracy from
instrument documentation or calibration. Power and energy use their existing
`ac_active_power` and `cumulative_imported_energy` accuracy objects, in mW/mWh.
No accuracy is inferred from a socket's maximum load.

The endpoint identity ledger records left/right as part of the physical identity.
A channel cannot be swapped beneath an existing Matter endpoint. Adding channel
identities upgrades that ledger to version 2; version-1 installations without
channel identities remain readable. For rollback to an older executable, restore
its complete saved instance directory, including its original identity ledger.

## Control and confirmation

For ON and OFF the bridge sends one absolute DP write, then one read-all request.
Tuya's documented `TY_DATA_QUERY` command is 0x03 with no ZCL payload; it asks the
MCU to report its current data. It is enabled here only for the reviewed mains
outlet families. See [Tuya's Zigbee Generic Interfaces](https://developer.tuya.com/en/docs/iot/tuya-zigbee-universal-docking-access-standard?id=K9ik6zvofpzql).

Success requires a fresh matching property report from the same verified device
and membership. A Zigbee acknowledgement alone is insufficient. A lost write
report can therefore recover through the read-all response. If both are lost,
the command fails without resending the mutation. Reports received before the
operation cannot confirm it, and a sibling relay's report cannot confirm it.

These profiles have no native Toggle. The bridge first queries current state,
waits for a fresh report, then sends one absolute opposite-state write and confirms
it. It never uses imported or expired state. This is a read/modify/write operation;
an independent physical controller can race it. If the device does not answer the
query, Toggle fails without making a state-changing write. The query path needs
physical qualification on each firmware before migration.

There is no periodic query loop, new settling sleep or optimistic target-state
publication. Unrelated reports continue through the shared session while an
operation waits. Ordinary source freshness applies independently to each value.

## Additional configuration and diagnostic functions

**The current bridge refuses this endpoint kind** ([not served on Weft](#not-served-on-weft)).
This section records its design.

The full diagnostic interface is the typed development cluster `0xFFF1FC00`,
revision 1, on a dedicated Bridged Node endpoint. Its fields use the development/test VID, matching
this prototype's attestation; these are not assigned production identifiers.
This is a custom Matter API, **not an automatic Apple Home tile or HA entity**.
Controllers need this cluster's schema to expose its settings and diagnostics.
Standard device controls above remain available to ordinary Matter controllers.

One `configuration` source per physical device exposes all its reviewed extra
fields. For example, the double socket uses:

```json
{
  "ieee": "112233445566005a",
  "endpoint": 1,
  "matter_endpoint": 120,
  "kind": {"device_configuration": 24064},
  "interview": "socket-interview.jsonl",
  "tuya": {"property": "configuration"}
}
```

The mask is the sum of `1 << field_id` for supported fields: soil `7`, radar `504`,
metered switch `15872`, double socket `24064`, legacy cover `491520`. Startup rejects
a mask that differs from the exact reviewed profile. Configuration has its own
durable component identity, separate from the socket's left/right relay channels.

| Field / attribute ID | Property | Integer units / enum | Access |
| --- | --- | --- | --- |
| 0 | `temperature_unit` | 0 Celsius, 1 Fahrenheit | report + set |
| 1 | `battery_state` | 0 low, 1 medium, 2 high | report |
| 2 | `battery` | percent | report |
| 3 | `target_distance` | millimetres | report |
| 4 | `radar_sensitivity` | device units, 0–9 | report + set |
| 5, 6 | `maximum_range`, `minimum_range` | millimetres | report + set |
| 7, 8 | `fading_time`, `detection_delay` | milliseconds | report + set |
| 9 | `power_on_behavior` | 0 off, 1 on, 2 previous | report + set |
| 10 | `backlight_mode` | 0 off, 1 on | report + set |
| 11, 12 | `current`, `voltage` | milliamps, millivolts | report |
| 13 | `countdown` | seconds | report + set |
| 14 | `child_lock` | 0 unlocked, 1 locked | report + set |
| 15 | `position` | percent **open**, 0–100 | report + set |
| 16 | `motor_speed` | device units, 0–255 | report + set |
| 17 | cover action | 0 close, 1 open, 2 stop | command only |
| 18 | `reverse_direction` | 0 false, 1 true | command only |

Read attributes are nullable signed 64-bit integers and start unknown after
restart. Measurements and transient values retain independent freshness;
confirmed persistent settings remain known for the current device membership.
The AttributeList includes only fields readable
on this profile, plus the global attributes. FeatureMap bit N advertises field N;
command-only fields 17 and 18 have bits but no readable attributes.

`SetField`, command 0, takes a structure containing context tag 0 `field` (uint32)
and tag 1 `value` (int64). It requires **Manage** privilege. Read-only, unsupported,
out-of-range, invalid-enum and unrepresentable settings are rejected before a
radio mutation. The shared reviewed profile owns range validation and wire
encoding. Its advertised UI step is not silently turned into a new wire constraint.
Both fabrics observe the same physical state; their access grants remain separate.
[The native qualification client](../qualification/configuration_cluster.py)
provides the development schema.

For ordinary settings, success requires a fresh matching property report from
the same current membership after one write. There is no optimistic update, retry,
periodic polling or stale equal-value confirmation. Failure can mean the write
was applied but its confirmation was lost; do not treat it as proof of no change.
A cover position request requires the device's DP 3 arrival report; a DP 2 target
echo cannot confirm it. It may time out before a slow motor reaches its target; the requested
movement is not automatically repeated or reversed.

A valid report refreshes physical reachability for every projection of that
device without refreshing sibling values. A leave or accepted rejoin retires
the old membership's observations and cover inference, even when no further
application report arrives. A refused admission preserves existing membership.
Older queued reports cannot revive retired state. An uncertain submitted write
invalidates its affected setting views, while preserving newer physical reports.

On startup, each supported metered-switch or double-socket peer receives one
read-all query through the coordinator's ordinary work queue, including peers
represented only by settings. This does not query sleepy sensors, radar or
covers. Responses enter the normal observation path; a lost response leaves the
missing state unknown without starting a retry loop.

The legacy cover action and reversal commands request and require a correlated
successful ZCL Default Response. That confirms command acceptance only. Neither
command creates a fabricated position, direction, movement or stopped observation.
Both `_TZE200_rddyvrci` and `_TZE200_cowvfni3` use their own reviewed action enums.
The old shared decoder's low-byte position mask is guarded: an oversized position
cannot become a plausible 0–100 reading or confirm a pending command.

The following fields still have no qualified standard consumer projection:

| Field | Remaining constraint |
| --- | --- |
| `target_distance`, `minimum_range`, `maximum_range` | The reviewed Matter/HA interfaces do not provide equivalent general distance/range attributes for this radar. |
| `detection_delay` | The legacy PIR timing attribute would misidentify the radar; no equivalent generic delay control was established. |
| `current` | The reviewed profile reports amperes but does not distinguish RMS from active current. Those are different Matter quantities. |
| `countdown` | This is a delayed toggle, not OnWithTimedOff. Operational State could represent remaining duration, but DP 7's remaining-time, cancellation and restart reporting still need evidence; it would not supply the duration-setting control. |
| `motor_speed` | The reviewed 0–255 scale has no established calibration to the three-level speed in Matter 1.6's provisional closure clusters, which HA 2026.11.3 does not consume. The existing Window Covering path has no equivalent speed control. |

Fractional `fading_time` is exact only in the development API; the standard
HoldTime view cannot represent it. These are explicit remaining consumer gaps,
not functions considered complete because a private schema transports them.
The [MG-ZG01W reference](https://www.zigbee2mqtt.io/devices/MG-ZG01W.html)
describes the countdown's delayed-toggle behavior. The
[reported motor-speed behavior](https://github.com/Koenkk/zigbee2mqtt/issues/17438)
also illustrates why accepting a setting is insufficient evidence of its effect.

## Standard setting endpoints

The MQTT bridge's `Feature::Select`, `StringBinary`, `Number` and sensor mapping
provided semantic references: choices, units, bounds and command direction. The
Matter frontend imports none of the MQTT client, discovery or topic code.
`modes::Definition` is a backend-independent description and ordered list of
choices. The Tuya adapter derives those choices from the shared reviewed profile.
The order is part of the mode identity and is never alphabetically sorted.

Use a separate endpoint with `kind: "mode_select"` and a `tuya.property` of
`temperature_unit`, `power_on_behavior`, `child_lock` or `backlight_mode`.
The indicator setting exposes the reviewed `OFF`/`ON` choices; it does not
claim to be a luminaire with global-scene, timed-off or startup-lighting services.
Its component identity prevents silently exchanging settings under an existing
Matter endpoint.

Earlier prototypes exposed `backlight_mode` as `on_off_light`. That configuration
now fails with an actionable migration error, rather than silently changing an
existing accessory. For a commissioned installation, allocate a fresh unused
endpoint ID for the Mode Select setting, reassign its controller automations, and
retire the old tile. The identity ledger retains the old ID as reserved and
records presentation in version 4; versions 2/3 identify old backlight components
as the previous light presentation. Reusing that ID as Mode Select is rejected.
Back up the manifest and endpoint ledger before deliberately migrating. An
uncommissioned fresh instance can use Mode Select directly.

Home Assistant consumption is qualified separately from native Matter command
coverage. Apple Home's UI support for generic Mode Select remains unverified;
this mapping does not claim to preserve an Apple light tile.

The radar's existing `presence` endpoint automatically acquires its standard
sensitivity configuration. To expose HoldTime, additionally set
`tuya.radar_hold_time_default` to the documented or measured whole-second default
for that installed firmware. Without that evidence HoldTime is omitted. The
bridge does not substitute an arbitrary default.
The frontend accepts a backend-supplied sensitivity-level count and optional
HoldTime limits. The Tuya adapter supplies this profile's ten levels and
1–1500-second standard range; those device-specific choices are not frontend policy.

Voltage is a second source on the same Matter endpoint as power:
`kind: {"ac_voltage": {"minimum": 0, "maximum": 260000, "fixed_max": 1000}}`,
`tuya.property: "voltage"`. These illustrative limits are in millivolts; replace
them with instrument evidence. Voltage alone is rejected because the standard
requires an ActivePower accuracy entry. Voltage and power values can update
immediately, while subscription readiness is coalesced to the standard's
one-second minimum interval. No delayed task retains a previous controller.

The soil temperature and moisture endpoints automatically include battery observations.
Reported percentage is converted to half-percent units. Low charge becomes a
Warning; medium/high become nominal. No critical threshold, cell chemistry,
replaceability or replacement-needed alarm is invented. Unknown mandatory alarm
readback remains an interoperability/conformance limitation.

HA's native Matter source supports these Mode Select controls, standard battery
and voltage attributes, and the radar settings. Its sensitivity UI uses 1–10
while the protocol uses 0–9. HA 2026.11.3 currently ignores HoldTimeLimits and
permits 1–65534 seconds in its UI; this bridge rejects values outside 1–1500 before
any radio write. Apple Home's presentation of secondary configuration controls
has not been observed.

Sources: [HA Mode Select](https://github.com/home-assistant/core/blob/dev/homeassistant/components/matter/select.py),
[HA numeric settings](https://github.com/home-assistant/core/blob/dev/homeassistant/components/matter/number.py),
[HA sensors](https://github.com/home-assistant/core/blob/dev/homeassistant/components/matter/sensor.py),
and the [Matter application specification](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf).


## Qualification

Pure tests cover unit conversion, exact-profile selection, wrong-kind rejection,
malformed-batch atomicity, separate channels and durable channel identity.
The native two-fabric serial suite exercises reports, ON/OFF/Toggle, a lost write
report, complete reply loss, recovery, soil subscriptions, per-property freshness
and restart. Configuration qualification exercises every reviewed extra field,
both legacy cover enums, numeric/enum/read-only rejection, View/Operate denial
and Manage acceptance, and lost confirmation without a second mutation.
Its instrument metadata and peers are synthetic. It does not certify
RF behavior or substitute for a physical device trial.
