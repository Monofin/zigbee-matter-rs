# Standard-interface qualification

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, so they are evidence for
> the Zigbee side only. The suite was ported to the current bridge on 2 January
> 2027 and covers the Matter side
> ([how to run it](../README.md#qualifying-a-migration)).

The device profiles supply meaning, units, ranges, choices and wire encoding.
The frontend exposes standard Matter clusters where those meanings fit. Its
Mode Select, radar, battery and electrical measurement handlers are reusable
without a Tuya or MQTT dependency. See the [field ledger](TUYA-DATAPOINTS.md)
and [cover semantics](TUYA-COVERS.md) for the exact profiles and remaining limits.

## Verified baseline

The 2026-12-05 Linux qualification passed 201 workspace Rust tests, 18 Python
qualification tests, the release build and prebuilt-container executable check, and the complete
native suite on both fabrics before and after restart. HA 2026.11.3 passed the
consumer checks on both captured phases, with identical entity identities and
control conversions. Cargo-deny accepted the locked dependency graph; its normal
dependency tree contains no MQTT library. These results apply to the boundaries
and limitations described below, not to untested hardware or client UIs.

The separate Groups capacity/persistence regression also passed at the configured
five-fabric limit. Independent source review corrected descriptor admission,
partial-read invalidation, transition reporting and protocol-specific climate
limits before the final aggregate run. The reviewed executable was packaged with
the Dockerfile's `prebuilt` target; the public source package was subsequently built with the default
Docker target and its quickstart configuration was validated offline. Existing compiler and dependency-duplication warnings remain.

## Native protocol boundary

`qualification/runtime_trial.sh` runs the packaged bridge with a pseudo-terminal
Ember peer and two independent native Matter controller fabrics on an isolated
Docker network. It repeats the suite after restarting the bridge with its
persisted identity and fabric storage. The inventory contains 78 synthetic Matter
endpoints representing 47 Zigbee peers, including the
standard Tuya projections and existing device families.

The extended standard ports exercise:

- Ordinary and enhanced hue/saturation, XY and colour temperature; capability
  subsets and correct descriptors; dimmable sockets' Lighting services; actual
  readback, report coalescing and transition completion.
- Combined lift/tilt commands and independent observations, quantized targets,
  unavailable motion, refusal and lost acknowledgements without replay.
- Six electrical quantities, separate A/B/C phase identities, imported/exported
  energy, correlated scaling, invalid operands and independent notifications.
- Heating, cooling and automatic changeover; occupied/unoccupied setpoints,
  coupled limits, calibration, relay/demand reports and safe partial failure.
- All standard discrete fan sequences including Auto, confirmed manual mode and
  percentage intent, with no invented speed telemetry in Auto.

The standard Tuya cases cover:

- Mode Select labels, values, bounds and confirmed control; physical indicator
  ON/OFF; no cached equal-value confirmation or repeated mutation.
- Radar sensitivity and whole-second hold time, reported limits, fractional
  values, independent setting validity and malformed/out-of-profile input.
- Battery percentage and charge indication, independent measurement age,
  unspecified battery details, voltage units and instrument metadata.
- Electrical notification coalescing without delaying reads or retaining a
  stale sample in a timer callback.
- Both reviewed cover manufacturers, target versus arrival, physical position
  during a lost acknowledgement, configuration aliases, and no fabricated stop.
- One startup read-all query per supported mains peer, fresh reply-driven
  settings, an isolated missing reply and no periodic query loop.
- Refused admission preserving membership, same-address rejoin and quiet leave
  retiring observations, and sibling traffic restoring liveness without
  restoring old settings or cover inference.

Rust regressions also exercise retirement ordering, consumed protocol callbacks,
inventory-bounded bookkeeping, duplicate observer registration, receiver cleanup
and unrelated identity churn. The suite retains private controller logs and
transport ledgers; these are not release artifacts.

## Home Assistant consumer boundary

At the end of each phase, `capture_ha_inputs.py` records two actual native
controller attribute snapshots. `ha_standard_trial.sh` feeds those snapshots
into the installed Home Assistant **2026.11.3** Matter integration with network
access disabled. The real node parser, discovery schemas, entity classes and
control methods run; only the Matter client's transport boundary is recorded.

The standard harness discovers 34 entities and checks 25 outgoing requests. It
verifies the Tuya mode, radar, battery, indicator and cover mappings as well as
colour, dimmable outlets, combined lift/tilt, climate and fan controls. It checks
actual entity methods, state conversion and stable identities across captured
updates. HA's successful SystemMode write updates its local cached mode; a refused
RPC preserves the previous value. Native tests separately execute the operations
through the bridge to the synthetic Zigbee peer, including refused and missing
responses without replaying the physical mutation.

The separate `ha_typed_meters.py` harness discovers 18 quantity, direction and
phase entities, checks their units and state classes, and applies both captured
snapshots. Their results are compared for identity stability across restart. Two additional
sparse-colour descriptor variants use deliberately derived metadata to exercise
HA's discovery and control code; those variants are not native-captured devices.

Run the consumer check against each retained capture:

```sh
qualification/ha_standard_trial.sh /private/trial/ha-standard-commission.json
qualification/ha_standard_trial.sh /private/trial/ha-standard-restore.json
```

This is not a full HA websocket/UI test or an Apple Home UI trial. The physical
devices' radio behavior and firmware variants still need hardware qualification.

## Known consumer and conformance limits

HA 2026.11.3 ignores the radar's `HoldTimeLimits` when choosing its number entity's
range. It offers 1–65534 seconds while this profile advertises 1–1500. The bridge
rejects out-of-range writes before a radio mutation.

The cover consumer test uses actual DP 3 arrival observations. It does not
establish that HA or Apple Home handles initially unknown mandatory motion and
configuration attributes correctly. HA's cover implementation requires a known
OperationalStatus; an accepted command alone cannot truthfully supply it.
Similarly, the soil profile does not report a battery-replacement-needed alarm.
Successful percentage display does not establish complete Power Source
conformance.

Radar distance/range and detection-delay controls, the delayed-toggle timer,
unclassified electrical current and uncalibrated motor speed remain the
specific gaps in the field ledger. Their development cluster is diagnostic
access, not evidence that ordinary HA or Apple clients can use them.

A standard Scene has no field for ordinary mode-0 hue. The bridge keeps it beside
a scene it stores itself; one a controller writes field by field has only the
saturation for such a light. Enhanced-hue, XY and CT scenes are exact. The [colour guide](colour-controls.md) explains the distinction. Legacy bare
On/Off light/outlet profiles, including the Tuya indicator projections, still
lack evidence for every mandatory Lighting service. Existing basic controls
are preserved; the new ports' stricter admission is not global device-type
conformance.

HA exposes the main climate modes/setpoints, calibration and heating demand,
but no unoccupied-setpoint controls or cooling-demand entity in the pinned
release. Auto fan control does not supply physical speed information absent from
Zigbee. See [climate limits](STANDARD-CLIMATE.md) and
[combined-cover motion limits](COMBINED-COVERS.md) before a physical trial.
