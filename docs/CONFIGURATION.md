# Instance configuration

Each running process owns one adapter and one private state directory. The Docker quickstart mounts the directory at `/state` and the serial device at `/dev/zigbee`. The bridge reads `bench.json` when it starts. Give the directory mode 0700 and the manifest mode 0600, owned by the user that runs the process.

## Start with one sensor

Run [the example generator](../examples/init_temperature.py) once as shown in the [quickstart](../README.md#quickstart-on-linux). It supplies synthetic Zigbee network and temperature sensor values. Replace the following fields before connecting a radio.

| Field | What to enter |
| --- | --- |
| `port`, `baud`, `hardware_flow` | Use the absolute serial path visible **inside** the process. Use the baud rate and RTS/CTS setting for the coordinator firmware. |
| `channel`, `pan`, `extended_pan` | Use the channel (11–26), numeric PAN ID and eight extended PAN bytes **in adapter order** from the existing coordinator. JSON numbers are decimal. Startup checks these against the resumed network. |
| `sources[].ieee`, `endpoint` | The paired sensor's IEEE address as a hex string without a prefix, and the Zigbee endpoint that serves the Temperature Measurement cluster. |
| `sources[].matter_endpoint`, `kind` | The sample exposes a `temperature` at Matter endpoint 2. Choose a stable endpoint in 2–65534. The bridge uses 0 and 1 for its own endpoints. |
| `freshness_seconds` | The expected maximum observation age in seconds (1–86400). Allow for the sensor’s reporting interval. |
| `instance_id`, `matter_port` | Keep the generated 32-digit hex identity across upgrades. The default example uses UDP 5540. Allocate a separate free port per instance. |
| `passcode`, `discriminator` | The private Matter setup PIN and 12-bit discriminator. The generator chooses them for each instance. Use these to generate the first controller's onboarding payload. |

Use a paired device's stable IEEE identity even when its short address changes. Add another object to `sources` for each additional physical function. Some functions (including dimmable lights and thermostats) require a completed interview, and some meters require calibration. The [device table](../README.md#device-ports) links each family to its requirements. The optional `services` and `service_interviews` fields configure the [Time and Tuya services](PROTOCOL-SERVICES.md).

## Interviewing a new device

With an existing valid instance manifest and the Compose environment set, stop the running instance, perform one admission interview, then resume it.

```sh
docker compose stop matter
docker compose run --rm --no-deps matter --interview /state
```

Put the new device into pairing mode during this window. A completed interview closes joining and leaves an `interview-v1-*.jsonl` file in the private state directory. Use its filename as the source’s `interview` field, select supported functions, validate the updated manifest offline and run `docker compose up -d`. The optional `--describe DATABASE LIGHT_INDEX INTERVIEW` tool uses external catalogue inputs to suggest functions.

## Commissioning

Bring up the bridge and use a Matter controller on the same IPv6 LAN. Generate an onboarding payload locally using the instance passcode and discriminator, development vendor ID `0xfff1`, product ID `0x8001`, standard commissioning flow and IP discovery. The pinned rs-matter source provides [the onboard command and its options](https://github.com/project-chip/rs-matter/blob/caeeff5835ed31af12b36da3146ac55c751535c8/xtask/src/onboard.rs). Treat its manual pairing code and QR as private. After the first controller commissions the bridge, use that controller's sharing flow to add another fabric.

For example, in a checkout of rs-matter revision `caeeff5835ed31af12b36da3146ac55c751535c8`, set `MATTER_STATE` to the same private directory and run the command below. It requires Cargo and jq. Enter the displayed manual pairing code in the controller or scan the QR.

```sh
cargo xtask onboard --passcode "$(jq -r .passcode "$MATTER_STATE/bench.json")" \
  --discriminator "$(jq -r .discriminator "$MATTER_STATE/bench.json")" \
  --vid 0xfff1 --pid 0x8001 --caps ip --qr unicode
```


## Upgrades and backups

Stop the service before backing up the entire private state directory, including the fabric store, instance manifest, interviews and endpoint identity ledger. Preserve ownership and permissions. Back up the Zigbee coordinator separately. Build the new revision with a distinct local image tag, set `MATTER_IMAGE`, validate the saved configuration with the new image and use `docker compose up -d`. Check an existing device’s state and subscriptions from its commissioned controllers. For rollback, stop the service and restore the saved directory with the matching previous image. The identity ledger reserves retired endpoint numbers for their original devices.
