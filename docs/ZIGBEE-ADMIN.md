# Zigbee group and binding administration

`--zigbee-admin` performs one explicit Zigbee group or binding operation on an
already admitted device and then exits. It changes the device's own Groups
table or ZDO binding table. It does not create Matter groups, change fabric
state or alter endpoint projections, and the bridge does not reapply the change
on later starts.

## Run one operation

Stop the coordinator first. The command takes the same exclusive store lock as
the running bridge, resumes the configured network with joining closed, runs
one operation with a 60-second deadline and prints a JSON result.

```sh
zigbee-matter --zigbee-admin /private/admin-plan.json /private/bridge-state
```

The plan is a regular file of at most 64 KiB with exactly two fields:

```json
{
  "version": 1,
  "request": {
    "operation": "bind",
    "source": { "ieee": "0011223344556677", "endpoint": 1 },
    "cluster": 6,
    "target": { "kind": "group", "group": 4097 }
  }
}
```

IEEE addresses are 16 hexadecimal digits. Group IDs are `1` to `0xfff7`.
Cluster IDs and group IDs are JSON numbers. Unknown fields are refused.

| `operation` | Fields | Effect |
| --- | --- | --- |
| `group_list` | `peer` | Read the endpoint's group membership and capacity |
| `group_view` | `peer`, `group` | Read one group's name |
| `group_add` | `peer`, `group`, optional `name` (≤16 UTF-8 bytes) | Add the endpoint to a group, then read it back |
| `group_remove` | `peer`, `group` | Remove the endpoint from a group, then read it back |
| `bindings` | `ieee` | Read the device's whole binding table, paged |
| `bind` | `source`, `cluster`, `target` | Add a binding, then read the table back |
| `unbind` | `source`, `cluster`, `target` | Remove a binding, then read the table back |
| `sonoff_inching` | `peer`, `enabled`, optional `mode` (`on`, the default, or `off`), `seconds` (0.5 to 3599.5 when enabled) | Set a SONOFF relay's local timer: after each switch away from `mode`, the relay returns to `mode` by itself after `seconds`. Acknowledged only: the relay cannot report the setting, so test it |

`peer` and `source` are `{ "ieee": …, "endpoint": … }`. A binding `target` is
one of `{ "kind": "coordinator" }`, `{ "kind": "group", "group": … }` or
`{ "kind": "device", "peer": { "ieee": …, "endpoint": … } }`.

## What authorizes an operation

Only peers with a completed interview listed in the manifest's sources or
`service_interviews` can be addressed. The plan is checked against those
interviews before the radio opens:

- `sonoff_inching` needs SONOFF's private cluster (`0xfc11`) on that endpoint.
  It sends the same `protocolData` command as zigbee-herdsman-converters'
  `inching_control_set`, manufacturer code `0x1286`.
- Group operations need an interviewed Groups server on that endpoint. Devices
  with a Door Lock cluster are refused, because their group administration
  needs a separate security policy.
- `bind` needs the source to advertise the cluster. A group target needs a
  client cluster. A device target needs the same profile and opposite cluster
  directions. A coordinator target needs a matching local Home Automation
  endpoint.
- `unbind` skips the direction checks so a stale row can still be removed, and
  it never contacts the old device target.

At run time the bridge resolves the device's current short address, rereads
the endpoint's Simple Descriptor and repeats the checks against it. A leave,
rejoin or short-address change during the operation stops it.

## Reading the result

| `outcome` | Meaning | Exit status |
| --- | --- | --- |
| `read` | A query returned a correlated device response | success |
| `confirmed` | The readback shows the requested state | success |
| `acknowledged` | The device accepted the change but the readback failed | success |
| `rejected` | The device returned a non-zero status in `device_status` | failure |
| `indeterminate` | The acknowledgement or readback is missing or contrary | failure |

A mutation is sent once and never retransmitted. After a failure, read the
current state with `group_list` or `bindings` before you decide to send it again.
An adapter refusal before transmission is reported as an error with no
structured result.

## Evidence

Serial peer tests in `crates/ember-coordinator/src/ash/tests/admin.rs` cover
group add, remove and queries on EZSP 13 and 19, binding-table paging, stale
unbind, and recovery reads that never replay a mutation. No physical
qualification is recorded yet.
