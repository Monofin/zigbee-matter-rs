# Readiness and remaining coverage

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, and the suite does not
> run against the current bridge ([why](../README.md#qualifying-a-migration)).
> They still describe the Zigbee side; they are not evidence for the current
> Matter side.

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
| Lights and outlets | Confirmed On/Off, Toggle once, level, HS/enhanced hue/XY/CT and dimmable sockets; required Lighting/Identify services verified from discovery | Weaker legacy command discovery, physical fade/effect qualification and device-specific power-on behaviours |
| Groups and Scenes | Fabric-scoped group membership; 16 scene slots per endpoint, seven per fabric | Hue of ordinary-HS scenes; physical multicast/fade qualification and commissioning power interruption |
| Environment and occupancy | Typed quantities, independent freshness/unknowns, composed environmental endpoints, interviewed occupancy technology and reviewed IAS, IKEA and Aqara PIR inputs | More hardware profiles; do not infer an occupancy technology from a model name |
| Contact and leak | Typed IAS status; durable automatic enrollment and ownership reconciliation | Real sensor enrollment/rejoin qualification and broader IAS device classes |
| Air measurements | Standard typed concentrations and reviewed PM2.5 units | Additional substances, manufacturer encodings, Air Quality summary semantics |
| Covers | Position-aware lift, tilt and combined axes; quantized acknowledged targets, independent feedback and evidenced mode writes | Physical combined-axis qualification, device calibration procedures and wider product types |
| Fans | All standard discrete sequences including Auto; a requested percentage selects a mode, and the confirmed mode is shown | Actual speed in Auto, oscillation, direction and variable-speed hardware need additional evidence |
| Thermostats | Standard heat/cool/Auto, occupied/unoccupied setpoints, bounds, calibration, relay/demand reports and constrained coupled writes | Schedules, valve telemetry, proprietary TRV controls and physical multi-step failure qualification |
| Electrical metering | Six typed electrical quantities, independent A/B/C phases and imported/exported energy with correlated scales and instrument accuracy | Physical instrument/accuracy qualification and counter-reset semantics |
| Battery | Evidenced AA/AAA/C/D/CR2/CR123A sources and reported-percentage sources with unspecified cells; independent measurements | Rechargeable and multiple-source products; replacement-needed information absent from the reviewed Tuya profile |
| Reviewed Tuya datapoints | Soil, radar and socket standard projections; Mode Select settings, indicator light, battery, voltage, sensitivity and whole-second HoldTime; target/arrival-aware legacy cover controls | Physical/Apple Home qualification; reviewed outlets and the diagnostic cluster are [not served on Weft](TUYA-DATAPOINTS.md#not-served-on-weft); cover unknown-motion handling; range, detection delay, ambiguous current, countdown and motor-speed consumer mappings remain open. [Field ledger](TUYA-DATAPOINTS.md) |
| Alarms, valves, locks, pumps and barriers | IAS smoke and CO zones, On/Off water valves, Door Lock lock/unlock, pumps and barriers, as the [device table](../README.md#device-ports) describes | Lock codes and users, other appliance functions and physical qualification |
| Buttons | Reviewed TS0041, SNZB-01P and SOMRIG completed gestures, delivered as events rather than persistent state | Other command/report encodings, release timing, binding-controller roles |

A feature may be deliberately withheld even when a device is from a supported
family. For example, a generic On/Off interview is insufficient evidence for
native global scenes and timed-off semantics. Such a device can use the existing
basic control path, but that does not establish complete Lighting conformance.

## Shared services before a house trial

| Priority | Work | Acceptance evidence |
| --- | --- | --- |
| Implemented subset; physical qualification pending | Standard Time server and owned-request default responses | Pure codec/DST tests, interleaved serial requests, cancellation and two-fabric integration; other ZCL servers remain separate |
| Implemented; physical qualification pending | Reviewed Tuya time, gateway status, MCU version and report acknowledgement | Shared profile codecs, serial address-reuse tests and two-fabric integration; qualify an affected physical family before migration |
| Implemented for reviewed inputs and controls | Membership invalidation retires projected state, pending reads, timers and queued control intents; bounded address discovery recovers unattributed reports | Serial fixtures cover table eviction, verified proxy replies, ordering, leave/rejoin and same-short reassignment. Household sleepy-device response is a live qualification item. |
| Implemented and exercised on a disposable instance | Strict fabric and startup state loading, write-failure shutdown, shared-lock backup validation | An additional commissioner fails at both credential-write boundaries. Both previous fabrics must reconnect after each restart. Electrical power removal during filesystem writeback is a separate hardware test. |
| Implemented with bounded queues | Concurrent controller commands and radio events | The queue refuses excess admissions with Busy. Compare accepted concurrent commands from two fabrics against actual serial mutations. A house-scale RF latency distribution still requires a house trace. |
| Implemented for live and offline inventory and bounded admission | Explicit interview opens and closes pairing; export, preview, apply, rename, change and endpoint retirement, served live by a running bridge | The CLI validates complete interviews, reserves endpoint IDs under the radio owner’s lock, preserves tombstones and performs atomic manifest replacement. Explicit admission also binds reviewed clusters and reads back reporting configuration for evidenced attributes. A silent device ends that setup pass. [Inventory](INVENTORY.md) and [admission reporting](REPORTING-ADMISSION.md) |
| Operator rehearsal, followed by attended commissioning | Named endpoint inventory, durable identities and IAS allocation import; checked transfer of the single radio | Test stop, launch failure and timeout with stand-ins. Only a walk-through with the actual controllers can verify household automations and replacement entities. |
| Implemented and exercised on an isolated coordinator | Approved publisher OTA image delivery | The packaged bridge served a 193-byte fixture byte for byte over the Zigbee serial peer, including an interrupted transfer, offset retry, durable completion and rejection of a changed digest. Physical installation requires a device and its publisher image. [Operator procedure](OTA.md) |
| Implemented; physical qualification pending | Operator-managed Zigbee group and binding administration | One offline `--zigbee-admin` operation per run, authorized by completed interviews, rechecked against the live descriptor and confirmed by readback without retransmission. Serial tests cover both EZSP versions, paging, stale unbind and membership change. Separate from consumer endpoint projections. [Administration](ZIGBEE-ADMIN.md) |
| Later breadth | Additional device configurations | Shared backend services with explicit authorization and transaction ownership |

The session dispatcher runs IAS, [Time and Tuya services](PROTOCOL-SERVICES.md)
before application filtering and reply correlation. OTA queries receive a compatibility-checked offer when the operator has approved a matching publisher image. Otherwise the response is no image. The general ZCL server remains separate. Reusing a catalogue profile does not automatically implement its
Matter datapoint projections.

Alarm panels, warning devices, appliance-specific functions,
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

The unattended restore qualification stops the disposable coordinator, copies
its complete state to a new directory and restarts over that copy. Two existing
controllers reconnect using their previous credentials. The overload test spans
two controllers and eight endpoint commands per burst. The Zigbee owner keeps a
bounded admission queue, which is an implementation capacity choice.

On/Off, Level Control and Color Control commands to lamps and outlets are
pipelined: each runs as its own transaction, the radio loop sends its frames as
soon as they are ready and routes each correlated response back to it, so
commands to different devices are in flight together. A device still receives
its commands in the order they arrived: a later request for a device with a
command in flight waits for it. A controller's own command is answered as soon
as the radio has sent it, because Apple Home switches a room one accessory at a
time and waits for each answer before sending the next: answering on the
device's acknowledgement added every light's mesh round trip to the room's total
(about 2.2 s for eight Lounge lights on Daniels, with two lights near 0.7 s
each). The device's acknowledgement and readback still follow, and the readback
is reported as attribute state, so a light that ignores the command shows its
real state again. Scene recall keeps waiting for its confirmed readback. Toggle no longer
reads the state before sending, so it reports whatever state the device reads
back. Other requests (settings, Tuya datapoints, covers, climate, Identify and
emulated Lighting) still run one at a time; pipelined commands keep going while
one of those waits for its device, including while it discovers a device's
network address. An address discovery no longer holds the radio loop: the
answer is matched as frames arrive and handed to the command waiting for it, so
the first command to a quiet device after a restart delays only itself.

At startup the bridge reads how many unicasts awaiting acknowledgement and
broadcasts the adapter holds (a Sonoff Dongle-M reports 128 and 30) and logs it.
Pipelined commands keep within three quarters of the unicasts and a quarter of
the broadcast table; a command over the limit stays queued until a frame on the
air is answered or its command gives up, and since a controller is answered
only once its command is sent, the controller waits too. On the
Garrus bench a Toggle is answered in about 58 ms instead of 160 ms. Measure latency on the real mesh
before using the bench timings to set a household automation budget.

To measure it, read the `latency` lines of the log. They are on by default; a
`RUST_LOG` of your own replaces the default filter, so include `latency=info` in
it. The main ones:

- `frame to IEEE ep E cluster C: sent after N us in the queue, …` and
  `frame to IEEE ep E cluster C: delivered after N us`: one Zigbee frame's wait
  for a send slot, and the time until the device acknowledged it.
- `Matter messages to fab F node N: …`: messages to a controller that had to be
  resent or were given up on. The hourly `stats` lines summarise how long
  acknowledgements took.
- `command ep Operation: queued N us, sent after N us, done after N us`: time in
  the admission queue (including any wait behind an earlier command to the same
  device), from dequeue to the first mutating Zigbee frame, and from dequeue to
  the confirmed result.
- `command ep Operation: answered on send after N us`: a pipelined controller
  command, from dequeue to the radio sending it, when the controller is answered.
