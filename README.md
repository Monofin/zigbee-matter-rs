# zigbee-matter-rs

A standalone Linux bridge from a local Ember Zigbee coordinator to Matter over Ethernet. One process owns the serial adapter. Each Matter fabric gets independent credentials and subscribes directly to the same devices. The bridge works without an MQTT broker.

The coordinator reuses the Zigbee device catalogue, ZCL codecs and reviewed converter profiles from zigbee-bridge-rs. A catalogue match identifies a candidate. An interviewed endpoint and its supported operations determine which Matter functions can be exposed. The shared [matter-bridge-rs](https://github.com/Monofin/matter-bridge-rs) crate (used here as `matter-frontend`) handles endpoints, subscriptions and fabric storage.

## Quickstart on Linux

The bridge resumes an existing Ember Zigbee network (EZSP 13 or 19). Start with a spare coordinator and one paired temperature sensor whose IEEE address and endpoint you know. The controller needs IPv6 and multicast DNS connectivity to the bridge. This bench build uses Matter development attestation credentials.

```sh
git clone https://github.com/Monofin/zigbee-matter-rs.git
cd zigbee-matter-rs
export MATTER_IMAGE=local/zigbee-matter:bench
docker build -t "$MATTER_IMAGE" .
docker run --rm --read-only --network none "$MATTER_IMAGE" --version
```

Create a private instance outside the checkout. The example generator creates fresh Matter setup credentials and includes one synthetic temperature source so you can validate the installation offline. It refuses to replace an existing manifest.

```sh
export MATTER_STATE="$HOME/.local/share/zigbee-matter/bench"
export MATTER_UID="$(id -u)" MATTER_GID="$(id -g)"
python3 examples/init_temperature.py "$MATTER_STATE"
docker run --rm --read-only --network none --user "$MATTER_UID:$MATTER_GID" \
  --mount "type=bind,src=$MATTER_STATE,dst=/state,readonly" \
  "$MATTER_IMAGE" --check-config /state
```

Expect `Instance configuration valid`. Edit the example network and device values in `$MATTER_STATE/bench.json` using the [configuration guide](docs/CONFIGURATION.md). Check it again with the command above. Stop any other service that owns this bench adapter before starting the bridge.

```sh
ls -l /dev/serial/by-id/
# Replace YOUR_ADAPTER with the listed serial device name.
export ZIGBEE_RADIO=/dev/serial/by-id/YOUR_ADAPTER
export RADIO_GID="$(stat -Lc %g "$ZIGBEE_RADIO")"
docker compose config --quiet
docker compose up -d
docker compose logs --tail=40 matter
```

Look for the verified coordinator channel and the operational fabric count. Then follow [commissioning](#apple-home-first-home-assistant-second). Use `docker compose stop` to release the adapter and `docker compose start` to resume. Save the Compose variables in a private `.env` for later use. The [configuration guide](docs/CONFIGURATION.md) covers interviews, upgrades and backup. A [native Cargo build](#build-and-run-on-linux) is also supported.

Original code is available under **MIT OR Apache-2.0**. See the [upstream notices](THIRD-PARTY.md), [contribution guide](CONTRIBUTING.md) and [current qualification results](docs/TUYA-QUALIFICATION.md).

For Zigbee firmware updates, see the [approved-image catalogue, device approval and cancellation commands](docs/OTA.md).

To add a device to a Zigbee group or change its bindings, see [Zigbee group and binding administration](docs/ZIGBEE-ADMIN.md).

## Device ports

| Function | Current implementation |
| --- | --- |
| Momentary switch | Reviewed Tuya, SONOFF SNZB-01P and both IKEA SOMRIG buttons: single, double and completed hold gestures. SOMRIG holds are delivered on release; early press edges do not create duplicate completed actions. Each key of an IKEA TRÅDFRI on/off switch (`on`, `off`) or remote control (`toggle`, `up`, `down`, `left`, `right`) is its own switch with single and completed hold gestures; give each source the key as `"button"`. See [family boundaries](docs/FAMILY-COVERAGE.md). |
| Environmental measurements | Temperature, humidity, illuminance, pressure and flow have typed report paths, immediate explicit-unknown handling and independent freshness. Multiple environmental functions from the same physical endpoint can share a Matter endpoint. The physical evidence differs by device. |
| Contact and water-leak detectors | IAS Zone type and status must agree with the configured endpoint. A closed contact and a detected leak each report Boolean State true. Status notifications and attribute reports are supported. Automatic enrollment uses durable zone IDs, typed ownership checks and confirmed device readback. Physical IAS hardware qualification remains outstanding. |
| Occupancy sensors | Standard Occupancy Sensing uses the interviewed technology. Reviewed IAS, IKEA timed-command, IKEA VALLHORN and Aqara pulse profiles also expose PIR occupancy. Matter has no vibration sensor, so a reviewed IAS vibration sensor (Tuya TS0210) is `{"occupancy":"physical_contact"}` that clears after `motion_hold_seconds` (default 90). Device-reported clears and inferred expiry retain their respective timing. [Motion sources and timers](docs/CONFIGURATION.md#motion-sensors). |
| Lights and outlets | On, Off and Toggle with Zigbee readback. Interviewed lamps and dimmable sockets add Level Control and physical Lighting services. Colour endpoints expose their evidenced HS, enhanced hue, XY and colour-temperature controls. Device types follow actual capabilities; required startup and coupling behaviour must be evidenced. See [colour controls](docs/colour-controls.md). |
| Window coverings | Interviewed position-aware products expose lift, tilt, or both axes. Targets use the physical device’s resolution, and acknowledged movement remains distinct from observed arrival. See [combined covers](docs/COMBINED-COVERS.md). |
| Air measurements | CO, CO₂, NO₂, ozone and formaldehyde use typed concentration measurements. PM2.5 mass requires a reviewed device and unit. A multi-gas sensor can place several concentrations on one bridged endpoint. |
| Electrical measurements | Active, reactive and apparent power; RMS voltage/current; frequency; and cumulative imported/exported energy. A/B/C phases retain distinct identities. Each quantity requires instrument calibration, with correlated sample and scaling reads. See [typed metering](docs/TYPED-METERING.md). |
| Battery | Every device whose own answers show a battery (Basic PowerSource, or a source 1 level its Power Configuration server holds or reports) gets Power Source on each of its endpoints; evidenced user-replaceable AA/AAA/C/D/CR2/CR123A sources with an installation assertion add replacement details. Voltage, half-percent charge and reported charge warnings preserve independent unknown/freshness semantics. Unreported battery details remain unspecified. See [battery requirements](docs/BATTERY.md) and [Tuya limits](docs/TUYA-DATAPOINTS.md). |
| Fans | All five standard mode sequences, including Auto, use confirmed physical modes. A requested manual percentage is retained within the selected physical speed range. Auto does not invent actual speed. Direction, rocking and wind require device-specific evidence. |
| Thermostats | Evidenced heating, cooling and automatic changeover, occupied/unoccupied setpoints, limits, calibration, relay state and demand. Coupled changes preserve the deadband and confirm each physical write. Schedules and proprietary TRV controls require further profiles. See [standard climate](docs/STANDARD-CLIMATE.md). |
| Identify | An interviewed server and configured physical indication enable timed identification, reads, writes and subscriptions. Discovered TriggerEffect support enables the standard effects; the physical device owns their completion. |

See the [readiness ledger](docs/READINESS.md) for shared-service, lifecycle and migration gates. This project is under bench qualification. The device database includes profiles that have no Matter implementation yet. Use `--describe DATABASE LIGHT_INDEX INTERVIEW` to inspect catalogue candidates and device evidence offline.

Use Python 3.12 or later for the pinned quirk syntax. The offline mapper takes the matching device-type and function inventories exported by zigbee-bridge-rs. To include builder arguments and inherited standard clusters, point it at a local ZHA quirk repository containing the revision named in the inventory. It reads committed Python syntax. Scripts and converters stay unexecuted.

```sh
python3 qualification/catalogue_ports.py /path/to/export/device-type-inventory.json.gz \
  --zha-checkout /path/to/zha-device-handlers \
  --listings definitions.jsonl --functions functions.jsonl \
  --occurrences occurrences.jsonl > device-types.md
```

For the occurrence export, place the checksum-matched `z2m.jsonl` and `deconz.jsonl` beside the two inventories. Each entry identifies its source row and lists category, function index and source location. For ZHA, the function signature and declaration locate the class or builder step.

The function ledger records the source signature, proposed Matter cluster and member IDs, access evidence and unresolved details. The definition ledger links those signatures to selectors, endpoint roles and exact-identity leads from other sources. Its strongest-evidence category applies to the best-supported function only. The mapper checks the source revisions and row identities. To verify the bundled target-name index against the Rust stack’s own CSA input, pass `--matter-idl` with its locked `controller-clusters-V1.6.0.0.matter` file.

Detector sources use a completed interview file in the private manifest. Set `kind` to `"contact"`, `"water_leak"` or an object such as `{"occupancy":"ultrasonic"}`. A missing type observation or conflicting type blocks that mapping. After expiry the endpoint reports unreachable. A fresh clear or occupied report restores it. For fixtures, `qualification/detector_fixtures.py PRIVATE_SIM_STATE` adds six synthetic endpoints to the serial simulator’s manifest. The two-controller qualification checks the new endpoints when present.

Explicit new-device interviews reconcile [Zigbee reporting and bindings](docs/REPORTING-ADMISSION.md). Ordinary startup preserves existing bindings.

### Configuring the new functions

A function uses the stable `matter_endpoint` and the source’s Zigbee endpoint and interview. Use `--describe` to find eligible lighting, cover and concentration functions. For example, a closed-loop roller shade uses `"kind":{"position_aware_cover":"roller_shade"}`. A measurement on an air monitor uses `"kind":{"air":"carbon_dioxide"}`. Give additional gases on the same physical endpoint the same Matter endpoint. Their measured values and freshness remain independent.

Set `identify` only after confirming how that particular device identifies itself. The supported values are `light_output`, `visible_indicator`, `audible_beep`, `display` and `actuator`. The source interview must also show a physical Identify server. For a meter, supply the documented minimum, maximum and maximum absolute error in mW or mWh. The maximum load printed on a socket gives no measurement accuracy. To keep a metered outlet’s existing identity, give its On/Off, power and energy entries the same physical and Matter endpoints. Each measured quantity keeps its own calibration.

The runtime qualifies individual functions. Groups and Scenes are implemented alongside the control paths; [their qualification and limits](docs/lighting-services.md) are explicit. Native Lighting services are enabled only when the interview establishes their commands, typed attributes and access; basic controls alone do not establish complete Lighting conformance. Arbitrary manufacturer-specific actions still require reviewed mappings. Ordinary HS scene restoration has a specific standard-schema limitation described in the colour guide; working colour controls do not imply that every scene mode is supported. An endpoint with multiple Zigbee functions still needs a reviewed composition for its intended HA and Apple Home identity.

## Reviewed Tuya datapoints

Reviewed soil, radar, metered-switch and dual-socket profiles now project their
supported measurements and controls directly into Matter. Socket actions use
fresh report confirmation and Tuya read-all queries without replaying mutations.
Soil moisture has its own Soil Measurement cluster; radar advertises its actual
modality. Reviewed proprietary settings also map to standard Mode Select,
On/Off indicator lights, battery/voltage measurements and radar configuration.
Legacy covers distinguish requested targets from arrived positions. The
[Tuya field ledger](docs/TUYA-DATAPOINTS.md) distinguishes these standard mappings,
consumer qualification and the remaining development-only functions. A custom
Matter schema alone does not create an Apple Home tile or HA entity.
The [qualification guide](docs/TUYA-QUALIFICATION.md) describes the native
two-fabric tests, HA consumer checks and their practical limits.

## Zigbee protocol services

The standalone session serves standard ZCL Time and reviewed Tuya MCU time,
gateway-status, version and report-acknowledgement services. These reuse the
shared device codecs without an MQTT dependency. Configure the IANA timezone
explicitly (UTC by default); Tuya Internet status is an explicit policy, not
inferred from Matter connectivity. See [protocol services](docs/PROTOCOL-SERVICES.md)
for configuration, profile selection and qualification limits.

## Build and run on Linux

Build the Linux executable from its locked workspace.

```sh
cargo build --release --locked
umask 077
target/release/zigbee-matter /path/to/private-instance
```

Give the process exclusive access to the coordinator and a private directory (mode 0700) containing `bench.json` (mode 0600). Its fields are:

| Fields | Values |
| --- | --- |
| `port`, `baud`, `hardware_flow` | Serial device path, baud rate and hardware flow control setting for the adapter. |
| `channel`, `pan`, `extended_pan` | Existing coordinator channel, numeric PAN ID and eight extended PAN bytes in adapter order. Startup verifies the network identity. |
| `sensor_ieee`, `endpoint` | Zigbee IEEE address as a hexadecimal string without a prefix, and numeric source endpoint. Keep these stable for the life of the exposed endpoint. |
| `instance_id`, `matter_port` | A random 32-character hexadecimal instance ID and the UDP listening port. Allocate a distinct port for each instance on the same IP. |
| `passcode`, `discriminator` | A privately generated, valid Matter setup PIN and a random 12-bit discriminator. Generate the onboarding QR from the matching values and the test VID/PID, with on-network discovery enabled. |
| `freshness_seconds` | Maximum age of a source temperature report, in seconds (1 through 86400). Select this for the sensor's reporting interval. |

Endpoint identities are recorded in `endpoint-identities.json` before opening the radio. Removed endpoints stay reserved: assigning their number to a different physical device is refused. Adding functions to the same physical endpoint remains supported. Keep this ledger with the fabric backup.

For an existing commissioned instance created before the ledger was introduced, stop its process, back up its complete state, and verify the original source manifest. Then run `zigbee-matter --adopt-identity /path/to/private-instance` once. This offline operation records the verified manifest without opening the radio. It cannot reconstruct a lost historical mapping; do not adopt an edited or unverified manifest. A corrupt ledger or an existing conflicting mapping is refused.

Retain the entire private directory across restarts. Its fabric store contains operational credentials. Each additional bridge instance needs its own directory, identity, commissioned source network and radio. This build uses development attestation credentials for interoperability testing.

## Container deployment

From the repository root:

```sh
docker build -t local/zigbee-matter:pilot .
docker run --rm --network none local/zigbee-matter:pilot --version
```

Use `compose.yaml` with the following environment. Set the manifest's serial path to `/dev/zigbee` inside the container.

| Variable | Value |
| --- | --- |
| `MATTER_IMAGE` | The qualified local tag or image digest |
| `MATTER_STATE` | Absolute path to the private instance directory |
| `MATTER_UID`, `MATTER_GID` | Numeric owner and group of that directory |
| `ZIGBEE_RADIO` | Stable host path under `/dev/serial/by-id/` |
| `RADIO_GID` | Numeric group of the serial device |

Check the manifest offline with `docker run --rm --network none --read-only --user "$MATTER_UID:$MATTER_GID" -v "$MATTER_STATE:/state:ro" "$MATTER_IMAGE" --check-config /state`. This validates settings without accessing the radio or writing fabric state. Validate the deployment with `docker compose -f compose.yaml config --quiet`. Use `up -d` only when the instance has exclusive ownership of its commissioned radio. The runtime uses host networking for IPv6 and mDNS. Back up the private instance directory with the process stopped and preserve its permissions. Concurrent copies of a commissioned instance would advertise the same identity.

Provide household names using the manifest’s `endpoint_labels` map. Both fabrics can read the names and a controller with Manage access can rename an endpoint. The stable endpoint identity survives a rename. Use the [inventory commands](docs/INVENTORY.md) to preview, add, rename, change or retire reviewed functions, live while the bridge runs or offline.

## Qualifying a migration

The two-fabric serial suite exercises typed sensors, lights, covers and meters. It sends reads, writes and commands from independent Matter controllers, injects Zigbee reports over a pseudo-terminal, and repeats after restarting the same bridge. On Linux, set `BRIDGE_IMAGE` to the built image, `CONTROLLER_VENV` to a native Project CHIP Python environment and `PAA_DIR` to its development attestation trust directory. Run `qualification/runtime_trial.sh`. The script creates a private instance and internal IPv6 network and releases the containers, network and serial fixture on exit. Diagnostics stay in its private trial directory. The TS0041 and BF 263 also have physical bench evidence. Match the qualification method to the specific function before migration. Start with one known sensor on an isolated mesh. Check reads and change subscriptions from both controllers, re-read after a restart and observe a real report after a period of silence. A restarted bridge exposes an unknown measurement until the next valid physical report.

For each household function record the physical device and endpoint, Matter endpoint and cluster, current HA entity and device IDs, and consumers in HA, Apple Home and any local automation services. Move read-only consumers before actuators. Rebind automation device triggers and scene actions explicitly. Move one owner of each action at a time, verify a physical event through to the action, then withdraw the corresponding legacy export. Restore that export and the saved automation references if the replacement fails. Leave heating on its existing source until its consumer can distinguish a fresh physical measurement with the same value from a replayed Matter snapshot. Also qualify joins, rejoins, writable clusters, and rollback with the actual network backup before a household radio handover.

The qualification fixtures in `qualification/` use synthetic identities and run on an isolated Linux network. `ember_pty.py DIR` publishes the test slave path in `DIR/tty` and accepts source-short-address and signed centidegree pairs on `DIR/reports`. `controllers.py commission` commissions two independent Project CHIP controllers, reads both fabric views and exercises the serial fixture. Run it again with `restore` after restarting the bridge with the same private state. Each controller must receive changed and expired measurements over a subscription.

## Apple Home first, Home Assistant second

1. In Apple Home, use **Add Accessory** and scan the new instance's setup QR. Verify the bridge appears in Home.
2. Open the bridge's accessory settings in Home, choose **Turn On Pairing Mode**, and copy the temporary sharing code.
3. In Home Assistant's Matter integration, add the already commissioned device using that code. Verify both controllers see the same bridged sensor and receive a new physical reading.
4. Qualify one existing HA automation against the new Matter entity before changing its trigger. During comparison, keep one automation responsible for each physical action.

The first commissioner establishes the first fabric. Additional administrators have their own credentials and access controls. The bridge serves both directly. The Matter Binding cluster is a separate mechanism for application-level references. [Apple commissioning guidance](https://support.apple.com/en-us/102135) · [Home Assistant Matter integration](https://www.home-assistant.io/integrations/matter/)

## What carries over from Zigbee

The Temperature Measurement cluster illustrates the shared application model. Both protocols identify the cluster as `0x0402` and its MeasuredValue attribute as `0x0000`, expressed in hundredths of a degree Celsius. The bridge can preserve that measurement while validating its source and translating its availability.

Delivery and trust require separate implementations. On the Zigbee side the bridge receives an APS message containing a ZCL report and resolves its sender on the mesh. On the Matter side controllers establish secure IP sessions and read or subscribe to an attribute path. The bridge owns the Matter endpoint identity, data version and reporting behaviour. A Matter subscription survives ordinary gaps between Zigbee reports according to its own negotiated intervals. Each fabric manages its own operational trust. [CSA Zigbee specification](https://csa-iot.org/wp-content/uploads/2023/04/05-3474-23-csg-zigbee-specification-compressed.pdf) · [Matter Core specification](https://csa-iot.org/wp-content/uploads/2024/05/matter-1-3-core-specification.pdf) · [Matter application clusters](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf)

## Environmental device composition

To expose a combined sensor, give its temperature and humidity sources the same
`ieee`, Zigbee `endpoint` and `matter_endpoint`, with `kind` set to
`temperature` and `humidity` respectively. The bridge advertises both device
types and measurement clusters. Pressure, flow and illuminance can be composed
the same way. Each measurement expires independently. A valid unknown report
clears that value while still establishing that the physical sensor is reachable.
Existing separate Matter endpoint assignments remain supported.

Fabric persistence uses atomic per-key replacement with file and directory
synchronization, private storage permissions and an exclusive writer lock.
See the [current review and continuation plan](docs/REVIEW-2026-12-05.md) for
qualification limits and the remaining migration blockers.

### Groups and scenes

The configured bridge supports up to five Matter fabrics, 32 groups per fabric
and 128 endpoints per group, with five group key sets per fabric. Scene storage
provides 128 slots per endpoint, shared across that endpoint’s fabrics. Scene recall uses confirmed Zigbee state; an accepted fade
is not reported as a valid scene until its target and completion are observed.
See [lighting services qualification](docs/lighting-services.md) for tested
behaviour, persistence bounds and remaining profile limits.
