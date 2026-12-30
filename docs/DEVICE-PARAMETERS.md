# Device parameters

Many Zigbee devices have settings that no Matter cluster carries: a radar's
detection range, a motion sensor's blind time, a relay's indicator mode. The
bridge reads and sets them through `zigbee-matter --config`, which talks to
the running bridge over its state directory's socket (`pairing.sock`, owner
only). There is no UI.

## Where the settings come from

The parameter table is `profiles/parameters.json` in zigbee-bridge-rs
(`zigbee_devices::parameters`), generated offline from three device
databases and checked in:

| Source | Licence | How a setting is learnt |
|---|---|---|
| zigbee-herdsman-converters (Zigbee2MQTT) | MIT | each converter's set and get run against a recording mock |
| ZHA quirks v2 (`zhaquirks`, `zha`) | Apache-2.0 | the quirk's config entities and their Tuya datapoint converters |
| deCONZ device descriptions | BSD-3-Clause | each config item's write and parse expressions, evaluated |

The table holds the wire address (a ZCL attribute, with its manufacturer
code, or a Tuya datapoint and its type) and the value rule: a linear scale
and offset, or a lookup of named values. Settings from two sources that
agree on both are marked `corroborated`; sources that disagree on the rule
make a `conflict`, which is shown but never written. Ranges are narrowed to
what every source allows. The pinned revisions and the coverage counts are
in zigbee-bridge-rs `PARAMETERS-COVERAGE.md`.

A device has parameters when the manifest lists it with a completed
interview and the table knows its manufacturer and model (model alone when
the manufacturer is not listed). Every interviewed device is listed, with
no parameters when the table does not know it, so that its reporting can
still be read and changed.

## Commands

`DEVICE` is a Matter endpoint number or the IEEE address in hex. `NAME` is a
parameter's name or one of its aliases, as `get` prints them.

```
zigbee-matter --config list STATE_DIR
zigbee-matter --config get DEVICE [NAME] STATE_DIR
zigbee-matter --config read DEVICE [NAME] STATE_DIR
zigbee-matter --config set DEVICE NAME VALUE STATE_DIR
zigbee-matter --config reporting DEVICE CLUSTER ATTRIBUTE [MIN MAX CHANGE] STATE_DIR
zigbee-matter --config bindings DEVICE STATE_DIR
zigbee-matter --config bind DEVICE CLUSTER STATE_DIR
```

Every answer is one JSON object or one status word per line. The command
exits with an error if any line starts with `FAILED`.

- `list` prints each configurable device: IEEE, label, maker, model, Matter
  endpoints, whether its radio listens, and how many parameters it has.
- `get` prints each parameter's description, unit, range or choices, step,
  sources and whether it is writable, with `value`, `heard_seconds_ago` and
  `heard_from` (report, read or write accepted) when the device has said
  it, and `pending` while a write is unconfirmed. Values are only what the
  device itself last said. They are held in memory and start empty when the
  bridge restarts.
- `read` asks the device. ZCL attributes are read one by one. For a Tuya
  device the bridge sends the datapoint query once; the device then reports
  every datapoint, and `get` shows them as they arrive.
- `set` validates the value against the range, step or choices before
  anything is sent. `VALUE` is JSON (`4.5`, `true`, `"medium"`); anything
  that is not JSON is taken as a string, so `medium` works too.

- `reporting` reads how the device reports one attribute of one of its
  server clusters (Read Reporting Configuration). `CLUSTER` and `ATTRIBUTE`
  are decimal or `0x` hexadecimal. With `MIN MAX CHANGE` it sets the minimum
  and maximum report intervals in seconds and the reportable change
  (Configure Reporting), then reads the configuration back. `CHANGE` is in
  the attribute's own wire units, so `20` is 0.2 °C for Temperature
  Measurement `MeasuredValue`; give `-` for an attribute that is not
  numeric. Only standard attributes, whose type the bridge knows, can be
  changed. Reports reach the bridge only while the device's cluster is
  bound to the coordinator, which the interview sets up and adoption does
  not: check it with `bindings`. The answer is one JSON line, `status` `0x8b` meaning the device has no
  configuration of its own for it, then `ACCEPTED` and `CONFIRMED` when the
  readback matches, or `FAILED`.

- `bindings` reads the device's whole binding table (Mgmt_Bind_req): one
  JSON line per row with the device's `endpoint` and `cluster`, where its
  reports go (`to` and `to_endpoint`, or `group`), and `bridge` true when
  that is this bridge, then `TABLE` with the number of rows. It changes
  nothing.
- `bind` has the device send its reports of the server cluster `CLUSTER` to
  the bridge. It reads the table first and changes nothing when the row is
  there. Otherwise it sends one Bind_req, never repeated, and reads the table
  back: `ACCEPTED`, the new table, then `CONFIRMED`, or `FAILED`. The bridge
  stays up throughout. Removing a binding, and bindings to other devices or
  groups, are left to `--zigbee-admin` ([Administration](ZIGBEE-ADMIN.md)),
  which needs the bridge stopped.

## How a write ends

A write goes out once and is never repeated. The bridge sets no time limit
of its own: the command waits for the device's answer, and the operator may
stop waiting at any time without withdrawing the write.

- ZCL attribute: `CONFIRMED` when the device's Write Attributes Response
  says success, `FAILED` with the status it gave otherwise.
- Tuya datapoint: `SENT` once the device's Default Response accepts the
  frame, then `CONFIRMED` when the device reports the datapoint with the
  new value, or `FAILED` if it reports another value after accepting the
  frame. A report received before the device accepted the frame may have
  left the device before the write arrived: it confirms the write if it
  carries the new value, and otherwise answers nothing. A Tuya report names
  no write, so it is matched by value: with several writes of one datapoint
  unanswered, a report of a later write's value confirms that write and ends
  the earlier ones as `SUPERSEDED`.
- A device whose radio sleeps (from its Node Descriptor, its parent's child
  table, or the interview) gets the write, a read or a reporting request
  the next time the bridge hears from it: `HELD` says so. A second `set` of the same parameter
  replaces a held write (`REPLACED`); a write already sent stays until the
  device answers it.
- A device that leaves or rejoins without its network key loses its values
  and writes in progress: `FAILED ... withdrawn`. A write already sent may
  or may not have been taken; any answer the device gives to it later is
  ignored, and is never taken for a newer write. A secured rejoin keeps them.
- Each write is its own: a second `set` of a parameter whose earlier write is
  still unanswered sends the second value, and each answer settles only the
  write it belongs to.

## Matter

Settings with a standard Matter home are served there as well. The Tuya
radar's sensitivity and its fading time (Occupancy Sensing `HoldTime`, with
`radar_hold_time_default` in the manifest) already are. Settings that are a
choice of named values with no standard home are on the command line only,
not offered as Mode Select.

Commands that belong to a device's standard control (on/off, level, colour)
are listed for completeness but are set through Matter, not `--config`.

## Example: a Tuya mmWave radar

```
$ zigbee-matter --config get 96 maximum_range /var/lib/zigbee-matter
{"name":"maximum_range","label":"Maximum range","unit":"m","kind":"number","min":0.75,"max":9.0,"step":0.15,"writable":true,"sources":["z2m","zha","deconz"],"corroborated":true,"value":6.0,"heard_seconds_ago":42,"heard_from":"report"}
$ zigbee-matter --config set 96 maximum_range 4.5 /var/lib/zigbee-matter
SENT maximum_range; the device accepted the frame, waiting for its report of the new value
CONFIRMED maximum_range = 4.5: the device reports the new value
```
