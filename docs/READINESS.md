# Readiness and remaining coverage

The target is a reusable Zigbee backend and a reusable Matter frontend with a
small typed translation layer. Neither an upstream catalogue match nor an
advertised Matter attribute proves that a device works. Keep four separate
questions visible when adding a port:

1. Is there an appropriate standard Matter representation?
2. Does the interview establish the required physical function and semantics?
3. Do commands and observations travel through the implemented runtime?
4. What evidence qualifies that path: unit test, simulated peer, or hardware?

## Implemented families

The main [device table](../README.md#device-ports) describes the supported subsets.
The qualification suite uses independent native Matter controllers and a
pseudo-terminal Zigbee peer. This exercises real commissioning, encrypted
commands, subscriptions, fabric isolation and restart; it does not reproduce RF
loss, every device quirk or controller UI behaviour.

| Family | Implemented boundary | Remaining breadth |
| --- | --- | --- |
| Lights and outlets | Confirmed On/Off, Toggle once, level, HS/enhanced hue/XY/CT and dimmable sockets; required Lighting/Identify services verified from discovery | Ordinary-HS scenes, weaker legacy command discovery, physical fade/effect qualification and device-specific power-on behaviours |
| Groups and Scenes | Fabric-scoped membership and storage; command/readback-based recall, transition tracking and supersession | Physical multicast/fade qualification and commissioning power interruption |
| Environment and occupancy | Typed quantities, independent freshness/unknowns, composed environmental endpoints and evidenced occupancy technology | More hardware profiles; do not infer an occupancy technology from a model name |
| Contact and leak | Typed IAS status; durable automatic enrollment and ownership reconciliation | Real sensor enrollment/rejoin qualification and broader IAS device classes |
| Air measurements | Standard typed concentrations and reviewed PM2.5 units | Additional substances, manufacturer encodings, Air Quality summary semantics |
| Covers | Position-aware lift, tilt and combined axes; quantized acknowledged targets, independent feedback and evidenced mode writes | Physical combined-axis qualification, device calibration procedures and wider product types |
| Fans | All standard discrete sequences including Auto; confirmed mode and retained requested manual percentage | Actual speed in Auto, oscillation, direction and variable-speed hardware need additional evidence |
| Thermostats | Standard heat/cool/Auto, occupied/unoccupied setpoints, bounds, calibration, relay/demand reports and constrained coupled writes | Schedules, valve telemetry, proprietary TRV controls and physical multi-step failure qualification |
| Electrical metering | Six typed electrical quantities, independent A/B/C phases and imported/exported energy with correlated scales and instrument accuracy | Physical instrument/accuracy qualification and counter-reset semantics |
| Battery | Evidenced CR2/CR123A sources and reported-percentage sources with unspecified cells; independent measurements | Rechargeable and multiple-source products; replacement-needed information absent from the reviewed Tuya profile |
| Reviewed Tuya datapoints | Soil, radar and socket standard projections; Mode Select settings, indicator light, battery, voltage, sensitivity and whole-second HoldTime; target/arrival-aware legacy cover controls | Physical/Apple Home qualification; cover mandatory readback and unknown-motion handling; range, detection delay, ambiguous current, countdown and motor-speed consumer mappings remain open. Development API transport is not completion. [Field ledger](TUYA-DATAPOINTS.md) |
| Buttons | Reviewed TS0041 gestures, delivered as events rather than persistent state | Other command/report encodings, release timing, binding-controller roles |

A feature may be deliberately withheld even when a device is from a supported
family. For example, a generic On/Off interview is insufficient evidence for
native global scenes and timed-off semantics. Such a device can use the existing
basic control path, but that does not establish complete Lighting conformance.

## Shared services before a house trial

| Priority | Work | Acceptance evidence |
| --- | --- | --- |
| Implemented subset; physical qualification pending | Standard Time server and owned-request default responses | Pure codec/DST tests, interleaved serial requests, cancellation and two-fabric integration; other ZCL servers remain separate |
| Implemented; physical qualification pending | Reviewed Tuya time, gateway status, MCU version and report acknowledgement | Shared profile codecs, serial address-reuse tests and two-fabric integration; qualify an affected physical family before migration |
| Required | Lifecycle invalidation of all projected state, pending work and configuration caches | Leave/rejoin and short-address reuse during reads; reset cannot revive previous membership's state |
| Required | Commissioning/fabric persistence failure qualification | Failure at each multi-key boundary, restart recovery, no silent loss or success acknowledgement on storage failure |
| Required | Load, queue saturation and shutdown | Many simultaneous commands/events; bounded memory and latency; explicit Busy rather than hidden unbounded queues; no post-shutdown radio sends |
| Required | Admission and inventory management | Open/close pairing, interview/configure/bind the device, allocate durable endpoints, remove safely and reconcile after restart without editing live identities |
| Required | Migration and rollback rehearsal | Stable physical/Matter identity, two fabrics, subscription recovery and HA automation mapping before retiring existing entities |
| Later breadth | OTA server, binding/group administration and device configuration | Shared backend services with explicit authorization and transaction ownership; separate from consumer endpoint projections |

The session dispatcher runs IAS, [Time and Tuya services](PROTOCOL-SERVICES.md)
before application filtering and reply correlation. OTA and a general ZCL server
remain separate. Reusing a catalogue profile does not automatically implement its
Matter datapoint projections.

Door locks, alarm panels, pumps, warning devices, appliance-specific functions,
Green Power and non-home-automation Zigbee profiles need separate port designs.
Their presence in the catalogue is not a runtime support claim. The external
heating controller is intentionally outside this work.

## Evidence and release discipline

Freeze source and fixtures together before running the aggregate suite. Retain
the source hashes, image identifier, dependency report and private controller
logs. Never include network keys, pairing credentials or household inventories
in a release or its test artifacts. A passing simulated suite is necessary
engineering evidence, not certification or a substitute for a bounded physical
trial.

The later dashboard should expose the same distinctions clearly: device
identity, current confirmed state, reachability and actionable diagnostics first;
protocol detail on demand. A visual theme must not obscure unknown state,
unconfirmed control or a partial implementation. Visual design is deferred until
the runtime contract is settled.
