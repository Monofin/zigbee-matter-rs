# Instance configuration

Each running process owns one adapter and one private state directory. The Docker quickstart mounts the directory at `/state` and the serial device at `/dev/zigbee`. The bridge reads `bench.json` when it starts. Give the directory mode 0700 and the manifest mode 0600, owned by the user that runs the process.

## Start with one sensor

Run [the example generator](../examples/init_temperature.py) once as shown in the [quickstart](../README.md#quickstart-on-linux). It supplies synthetic Zigbee network and temperature sensor values. Replace the following fields before connecting a radio.

| Field | What to enter |
| --- | --- |
| `port`, `baud`, `hardware_flow` | Use the absolute serial path visible **inside** the process. Use the baud rate and RTS/CTS setting for the coordinator firmware. |
| `max_children`, `tx_power_dbm` | Optional. Supply the existing coordinator’s direct-child limit and transmit power when resuming an installation. The coordinator checks the adapter readback. |
| `channel`, `pan`, `extended_pan` | Use the channel (11–26), numeric PAN ID and eight extended PAN bytes **in adapter order** from the existing coordinator. JSON numbers are decimal. Startup checks these against the resumed network. |
| `sources[].ieee`, `endpoint` | The paired sensor's IEEE address as a hex string without a prefix, and the Zigbee endpoint that serves the Temperature Measurement cluster. |
| `sources[].matter_endpoint`, `kind` | The sample exposes a `temperature` at Matter endpoint 2. Choose a stable number in 2–65534. It names the device in every command and document here. The Matter node gives each one an endpoint number of its own, which controllers see and which stays the same across restarts. The startup line `Matter endpoints (bridge -> node)` shows both. |
| `freshness_seconds` | The expected maximum observation age in seconds (1–86400). Allow for the sensor’s reporting interval. |
| `instance_id`, `matter_port` | Keep the generated 32-digit hex identity across upgrades. The default example uses UDP 5540. Allocate a separate free port per instance. |
| `passcode`, `discriminator` | The private Matter setup PIN and 12-bit discriminator. The generator chooses them for each instance. Use these to generate the first controller's onboarding payload. They are fixed at the [first start](#identity-fixed-at-the-first-start). |
| `unicast_window` | Optional, 1–255, default 32. How many Zigbee commands may be on the air at once. The bridge also keeps within three quarters of what the adapter can hold. |

Use a paired device's stable IEEE identity even when its short address changes. Add another object to `sources` for each additional physical function. Some functions (including dimmable lights and thermostats) require a completed interview, and some meters require calibration. The [device table](../README.md#device-ports) links each family to its requirements. The optional `services` and `service_interviews` fields configure the [Time and Tuya services](PROTOCOL-SERVICES.md).

## State cache and storage wear

The bridge keeps each device's last value and sighting, so after a restart a controller sees the last state instead of unknown. The cache is a head start, not a record. It is written so that small boards with SD cards or eMMC are not worn out, and so that disk I/O never delays a report:

- A background thread at low CPU and I/O priority does all the writing. The report path only hands it a copy of the values.
- Every 30 seconds while values change, the thread refreshes a copy in `volatile_dir` without syncing it. Point this at RAM-backed storage, for example `/run/zigbee-matter`. That copy survives a bridge restart or upgrade but not a reboot.
- Only every `state_flush_minutes`, and on an orderly stop, does it write `state-cache.json` in the state directory and sync it.
- On start the newer copy wins. After a reboot or power cut, the bridge restores the last flushed copy. Values older than the freshness timeout show as unknown until the device reports again.
- A device that was unreachable when the bridge stopped is still unreachable when it starts, until it is heard again. A device that goes missing while the bridge is stopped has no address to ping. If it is known to keep its receiver on, it becomes unreachable once two requests for its address, 10 minutes apart, go unanswered.

| Field | What to enter |
| --- | --- |
| `volatile_dir` | Optional. An existing absolute directory on tmpfs, private to the bridge's user. The bridge warns if it is not RAM-backed. Without it, the cache reaches storage only at each flush. |
| `state_flush_minutes` | Optional, 1–1440, default 30. Minutes between synced writes of the cache. Longer is gentler on flash. A power cut loses at most this much cached state. |

Fabric credentials, access control lists, endpoint identities, IAS enrolments and interview records are written and synced as soon as they change. They change only when a controller or a joining device changes something.

For a container, bind-mount a host tmpfs directory, which survives container restarts. `docker --tmpfs` does not, because it is removed when the container stops. Create the directory at boot, for example with `/etc/tmpfiles.d/zigbee-matter.conf` containing `d /run/zigbee-matter 0700 <uid> <gid> -`. Then add it in a compose override:

```yaml
services:
  matter:
    volumes:
      - type: bind
        source: /run/zigbee-matter
        target: /run/zigbee-matter
```

On SD-card boards, also mount the root filesystem with `noatime`, and keep system logs in RAM, for example with journald `Storage=volatile`. `compose.yaml` caps the container's own logs.

## Motion sensors

For a reviewed PIR, set `kind` to `{"occupancy":"pir"}` and supply its completed
interview. The bridge matches the manufacturer, model and endpoint. Standard
Occupancy Sensing reports retain the technology read from the sensor.

| Zigbee input | How occupancy clears |
| --- | --- |
| RH3040 and the reviewed TS0202 report profile | IAS Alarm1 clearing in a status notification or typed ZoneStatus report. |
| Reviewed pulse-only TS0202 variants | The bridge accepts a reported clear immediately. Without the restore-notify bit it also arms a replaceable hold on detection. The default is 90 seconds, following the [upstream converter](https://github.com/Koenkk/zigbee-herdsman-converters/blob/ed29f80014f11cd3234e0e7371d1aace44e08982/src/converters/fromZigbee.ts#L1284). Set a positive `motion_hold_seconds` on this source to override it. |
| IKEA TRÅDFRI motion sensor | The accepted On With Timed Off command supplies the hold in tenths of a second. |
| Aqara lumi.motion.ac02 | The reviewed handler uses the reported detection interval plus two seconds, with a 30-second interval until the device reports one. |

A local expiry changes projected occupancy while preserving the last radio
observation time. Rejoin, leave and shutdown retire the previous hold. A fresh
report is required after restart. Choose instance freshness long enough to cover
the intended hold. These mappings expose occupancy. IKEA’s brightness-threshold
flag is a separate function.

## Thermostats reading sensors directly

A Matter thermostat can take its room temperature straight from a bridged sensor: an administrator gives the thermostat a Binding entry for the sensor's Temperature Measurement endpoint, turns on its remote sensing, and grants it View access to that cluster on the bridge. The thermostat then subscribes to the bridge itself, with no controller in the path. When a sensor misses its freshness window the bridge reports the measurement as null, so the thermostat never keeps a stale reading.

Each such thermostat holds its own session and subscription. The bridge is built for 64 sessions, 64 subscriptions and 8 access control entries per fabric with up to 16 subjects each, which leaves room for a house of thermostats next to the usual controllers. The Thread border routers must advertise a route to the thermostats' prefix and the bridge host must accept it.

## Interviewing a new device

Pair a new or factory-reset device while the bridge keeps running:

```sh
docker compose exec matter zigbee-matter --pair /state
```

The running bridge opens joining for the Zigbee permit-join window (180 s), on the coordinator and on every router, and prints its progress. Put the device into pairing mode during this window. Once a newly admitted device announces itself, joining closes and the bridge interviews that device, configures its reporting and bindings, and writes an `interview-v1-*.jsonl` record. Every other device keeps working: reports that arrive during the interview are processed straight after it, and Matter commands wait for it. The command succeeds when it prints a `PAIRED` line. A device already in the manifest (same IEEE) keeps its Matter endpoints and works at once; point its `interview` fields at the new record when convenient. Add a device that is new to the manifest with the [inventory commands](INVENTORY.md), which also take effect while the bridge runs. Only one session runs at a time; the socket `pairing.sock` in the private state directory is reachable only by the directory's owner.

Without a running bridge, stop the instance, perform one admission interview, then resume it.

```sh
docker compose stop matter
docker compose run --rm --no-deps matter --interview /state
```

Put the new device into pairing mode during this window. A completed interview closes joining and leaves an `interview-v1-*.jsonl` file in the private state directory. Use its filename as the source’s `interview` field, select supported functions, validate the updated manifest offline and run `docker compose up -d`. The optional `--describe DATABASE LIGHT_INDEX INTERVIEW` tool uses external catalogue inputs to suggest functions.

## Commissioning

Bring up the bridge and use a Matter controller on the same IPv6 LAN. Generate an onboarding payload locally using the instance passcode and discriminator, development vendor ID `0xfff1`, product ID `0x8001`, standard commissioning flow and IP discovery. Weft, the bridge's Matter stack, has an example program that prints it. Treat the manual pairing code and QR as private. After the first controller commissions the bridge, use that controller's sharing flow to add another fabric.

Set `MATTER_STATE` to the same private directory and run the commands below. They need Git, Cargo and jq. The arguments are the vendor ID, product ID, commissioning flow (0, standard), discovery capabilities (4, on the IP network), discriminator and passcode.

```sh
git clone https://github.com/Monofin/weft.git
cd weft
cargo run -p weft-onboarding --example onboarding_codes -- 0xfff1 0x8001 0 4 \
  "$(jq -r .discriminator "$MATTER_STATE/bench.json")" \
  "$(jq -r .passcode "$MATTER_STATE/bench.json")"
```

The first line is the QR code's text, starting `MT:`. The second is the manual pairing code to type in the controller. To scan instead, turn the first line into a QR code on your own computer, for example with `qrencode -t ansiutf8`.

### Identity fixed at the first start

At its first start the bridge writes the Matter node's factory data to `fabrics/weft/factory.tlv`: the passcode, discriminator, bridge name and serial number (from `instance_id`), with the test attestation credentials. Later starts read that file, so changing those fields in `bench.json` afterwards changes nothing that controllers see. To start over with new values, stop the bridge and move the whole `fabrics/weft` directory away. Every controller must then commission the bridge again.

Files named `fabrics/k_*` come from the Matter stack used before December 2026. The bridge no longer reads them, and controllers commissioned then have to commission it again.

## Statistics and logging

The bridge measures every delivery while it runs, per Matter controller and per Zigbee device:

- Matter ack: from the first transmission of a message to a controller until it acknowledges, with any resends, or until the bridge gives up.
- Zigbee delivery: from sending a frame to a device until the network confirms delivery (or the device answers, if that comes first), or fails to.
- Command: from taking up a controller's command until the device confirms the new state, or the command fails.
- Send slot wait: how long a frame to a Zigbee device waited for one of the `unicast_window` slots, for the radio as a whole.

Digests stored before December 2026 can also hold "update wait" and "update ack", which the bridge no longer measures.

Latencies are skewed, so each hour is summarised by count, geometric mean and geometric standard deviation (a factor: about two thirds of values lie within mean ÷ factor and mean × factor), the fastest and slowest with their times, failures and resends. The five worst events of each measure are kept whole. At the end of each UTC hour the digest is logged (target `stats`) and appended to `stats-digest.jsonl` in the state directory, which rolls over at 256 MB and keeps one predecessor: about two years for a house of some 20 controllers and 120 devices.

```sh
docker compose exec matter zigbee-matter --matter-stats /state                  # this hour so far, and the last hour
docker compose exec matter zigbee-matter --matter-stats --history 48 /state     # the stored digests of the last 48 hours
```

A Matter message that needed a resend or was never acknowledged is also logged at once (target `latency`). Module log levels can change while the bridge runs, and go back with `default`:

```sh
docker compose exec matter zigbee-matter --log weft_node=debug /state
docker compose exec matter zigbee-matter --log weft_node=default /state
```

Cap the container's own logs with the json-file driver's `max-size` and `max-file` options; the house pilot keeps 8 files of 128 MB.

## The mesh table

`--mesh` prints what a running bridge knows about the Zigbee mesh, from its own
records and the adapter's tables. It sends nothing over the air. With `--crawl` it
first asks every known router for its tables, one at a time.

```sh
docker compose exec matter zigbee-matter --mesh /state
```

## Device firmware

`firmware_sources` lists the indexes that `--firmware` searches when you run it.
See [Zigbee firmware delivery](OTA.md#update-a-device-while-the-bridge-runs).

## Upgrades and backups

Stop the service before backing up the entire private state directory, including the fabric store, instance manifest, interviews and endpoint identity ledger. Preserve ownership and permissions. Back up the Zigbee coordinator separately. Build the new revision with a distinct local image tag, set `MATTER_IMAGE`, validate the saved configuration with the new image and use `docker compose up -d`. Check an existing device’s state and subscriptions from its commissioned controllers. For rollback, stop the service and restore the saved directory with the matching previous image. The identity ledger reserves retired endpoint numbers for their original devices.

### Restore verification and IAS migration

For a stopped, previously commissioned instance, mount a private copy of the complete state directory read-only. Run the candidate image without networking or a serial device.

```sh
docker run --rm --network none --read-only --user "$MATTER_UID:$MATTER_GID" \
  --mount "type=bind,src=$BACKUP,dst=/state,readonly" \
  "$MATTER_IMAGE" --check-restore /state
```

The check takes shared locks and validates every active endpoint against the identity ledger. It checks IAS allocations against the configured network, decodes the Matter node's factory data and saved state in `fabrics/weft`, and starts a node on them in memory, so the backup stays read-only.

Two limits apply at present:

- The `fabrics` directory in the copy must have mode 0700, or the check fails with `restored fabric directory must be private`. A bridge started from the container image creates it with mode 0755. Run `chmod 700 "$BACKUP/fabrics"` on the copy first.
- The check refuses some endpoints that the bridge serves normally: an electrical meter on an endpoint of its own, Mode Select, door locks and pumps. A message such as `electrical sensor without a calibrated meter` for one of these does not mean that the backup is damaged. Use `--check-config` to validate the endpoints.

The command reports the number of recovered fabrics. Compare the count to the controllers commissioned before backup. To prove that each controller still holds the matching credentials, reconnect each one and read an existing endpoint after the controlled restart.

A migration from the Rust MQTT bridge can preserve the existing IAS zone numbers. Stop the previous radio owner and take its backup first. Run `zigbee-matter --import-ias /backup/ias-zones.redb /private/matter-state` against that quiescent source. This reserves existing IDs by IEEE address and endpoint. The running coordinator still verifies CIE identity, sensor type and membership before enrollment. A conflicting allocation aborts the whole import. Rollback uses the previous bridge and its own complete state directory.

The same migration can reuse the previous bridge's device records. `zigbee-matter --adopt /backup/state /private/matter-state` copies each finished `members/*.member` record without using the radio. A light or plug record from the Rust MQTT bridge lacks the writable-access and received-command evidence that Lighting and Identify need, so adoption interviews those devices by radio instead. Joining stays closed. Adoption starts from the record's last short address and also broadcasts a network address request, so mains devices answer without a button press. Battery devices are interviewed when they next wake, within the 10-minute adoption window. To limit a run to mains devices, pass a JSON list such as `[{"ieee":"14b457fffef69b75","short":62375,"awake":true}]` instead of the directory. Give each dimmable light an `identify` presentation such as `"light_output"`. `--check-config` reports any light or dimmable plug that still lacks evidence before the radio is handed over. For a lamp or outlet that lacks the Matter Lighting services (most Tuya lamps, some IKEA and GLEDOPTO lamps, most plugs), the bridge provides only the missing ones; see [emulated Lighting](EMULATED-LIGHTING.md).

A new instance advertises for commissioning for 15 minutes after its first start. Have the controller ready before starting it, or restart the bridge to open the window again.

Set `endpoint_labels` in the manifest to an object such as `{"2":"Hall motion","3":"Kitchen socket"}`. Each key must be a configured Matter endpoint. Labels allow 32 UTF-8 bytes. Both fabrics see a controller's saved name, including an intentionally empty name. Controller interfaces can also maintain their own display names.

Each bridged endpoint also publishes VendorName and ProductName from its source interview's Zigbee Basic manufacturer and model, cut to 32 bytes. Opaque Tuya manufacturer codes (`_TZ…`, `_TY…`) are shown as `Tuya`. Set the optional `bridge_name` (1 to 32 UTF-8 bytes) to name the bridge itself (root ProductName and commissioning name); it defaults to `Zigbee Matter Bridge` and is [fixed at the first start](#identity-fixed-at-the-first-start). Apple Home keeps the names it saw at pairing, so rename an existing accessory in the Home app or re-add the bridge to pick up new names.
