# Endpoint inventory

Use the operator CLI to add reviewed functions to the Matter bridge, rename
endpoints, change what feeds them, or retire them. It allocates stable endpoint
IDs from the current manifest and saved identity ledger. Removed IDs remain
reserved permanently, including when a device later returns. These are the
bridge's own IDs: the Matter node gives each one the endpoint number that
controllers see, and logs both at startup.

## Live or offline

While the bridge runs, the commands talk to it over the private socket in the
state directory (the one `--pair` uses), and an applied plan takes effect at
once: controllers see endpoints appear, change or go without a restart and
without losing their sessions. Device commands, a pairing session and
questions to routers in progress carry on through the change and do not hold
it up, with one exception: a device that the plan takes an endpoint from, by
`remove` or `change`, first finishes the commands it has been given, and any
that arrive while it does. One of those that has no deadline and is still
waiting for the device's answer gives way, as it does to a newer command, so a
device that is gone can be removed.
The bridge commits the plan exactly as an offline apply does, then has the
Matter server take the new composition. If the Matter server refuses it, the
bridge puts the previous `bench.json` back and nothing changes; endpoint IDs it
reserved stay reserved. The final line is `APPLIED live: ...` or `FAILED ...`,
and a failure exits nonzero.

With no bridge running, the commands work offline under the same store lock
the coordinator uses. Export and preview take a shared lock and write no files;
they require an initialized state directory containing `bridge.lock`. Apply
takes the exclusive lock and can initialize a new offline store in an already
configured private directory. Offline, nothing opens the Zigbee port, pairing,
MQTT or a Matter listener, and the next start serves the change.

```sh
zigbee-matter --inventory /private/bridge-state
zigbee-matter --inventory-preview /private/changes.json /private/bridge-state
zigbee-matter --inventory-apply /private/changes.json /private/bridge-state
zigbee-matter --check-config /private/bridge-state
```

The inventory output contains endpoint IDs, labels, source definitions and
reserved IDs. It deliberately excludes the commissioning passcode, radio
identity, network keys, service configuration and fabric credentials. Treat the
output as private device information nonetheless.

Prepare a versioned JSON plan with any of four lists:

- `remove` contains exact active Matter endpoint IDs.
- Each `add` entry names a new endpoint and supplies one or more compatible
  source functions. Omit `matter_endpoint`: the allocator selects the first
  unused ID from 2 through 65534. An ID removed by this same plan is still
  reserved and will not be reassigned.
- Each `rename` entry gives an active `endpoint` a new `name`.
- Each `change` entry gives an active `endpoint` new `sources` of the same
  device type, for example another Zigbee endpoint of the same device or a
  different identify setting. The endpoint keeps its ID, and the identity
  ledger still binds that ID to its physical device. To move a function to
  another device, or to make the endpoint another device type, remove the old
  endpoint and add a new one in the same plan.

An endpoint a plan removes cannot also be renamed or changed by it.

```json
{
  "version": 1,
  "remove": [12],
  "add": [
    {
      "name": "Study climate sensor",
      "sources": [
        {
          "ieee": "1122334455667788",
          "endpoint": 1,
          "kind": "temperature",
          "interview": "study-sensor.jsonl"
        },
        {
          "ieee": "1122334455667788",
          "endpoint": 1,
          "kind": "humidity",
          "interview": "study-sensor.jsonl"
        }
      ]
    }
  ]
}
```

These addresses and filenames are examples. Use a completed interview of the
actual device, retained in the private state directory. Every addition must
identify its own interviewed device and Zigbee endpoint. Generic measurements
need the corresponding interviewed server cluster; device profiles and
capabilities pass the same validation as startup and `--check-config`. The tool
does not infer unreported functions or turn a catalogue name into evidence.

The preview prints proposed endpoint IDs without reserving them. Apply validates
the current and proposed manifests again under the exclusive lock. If another
offline change occurred after preview, inspect a fresh preview before applying.
Names must be nonempty, at most 32 UTF-8 bytes, and distinct from other active
labels. Removing an endpoint removes all its composed functions and its label;
it does not send Zigbee Leave, erase the device's network membership, delete an
interview or remove a Matter fabric. Review controller automations before
retiring the endpoint they reference.

An update first prepares and syncs the candidate manifest, then durably reserves
all old and new endpoint identities, then atomically replaces `bench.json` and
syncs the directory. A crash between reservation and replacement can leave an
unused reserved ID. That is deliberate: an old manifest remains valid, while
an identity is never accidentally recycled. A failure after replacement but
before directory sync is reported as uncertain durability; reopen and validate
the state before restarting. Failed validation changes neither manifest nor
identity reservations.

After an offline apply, restart the bridge only after the completed apply and
configuration check. Existing endpoint IDs and fabric credentials stay intact. For rollback, keep a
full private-state backup as described in [Configuration](CONFIGURATION.md),
including the identity ledger. Do not restore an older manifest while discarding
newer reservations; a failed addition should remain reserved rather than become
another accessory's identity.

## What controllers see

| Change | Matter | Bridge state |
|---|---|---|
| `add` | A new bridged endpoint in the aggregator's PartsList | Its values are read from the device at once |
| `remove` | The endpoint leaves PartsList | Its values, its Matter scenes and its group memberships are deleted |
| `rename` | NodeLabel of the bridged endpoint changes | Values and schedules are kept |
| `change` | The endpoint's values restart | Its values are read again |

Values, hold timers and schedules of endpoints the plan does not name are kept.

A plan that adds or removes an endpoint also bumps the bridge's
ConfigurationVersion, as a restart on the new set would. Apple Home waits for
that: on the Garrus bench it did not show an endpoint added live without the
bump, and with it re-read the bridge and showed the new accessory within about
25 seconds. The Home Assistant Matter Server follows PartsList alone.

Apple Home takes an accessory's manufacturer, model and serial number when it
first sees the endpoint listed, and never updates them. So the bridge sends a
new endpoint's attributes to every subscriber first, and lists it (and bumps
ConfigurationVersion) only once those reports have gone out: listed in the
same report, live-added accessories showed "Unknown". A removed endpoint
leaves Home within seconds. Home adds no accessory from a change that also
removes one, so when a plan does both the bridge sends the removals first and
the additions once those reports have gone out.

An endpoint added again, even for the same device, is a new accessory to Home:
it loses its room, scenes and automations.

A new endpoint is reachable from the start unless its device is known not to
answer, as every bridged endpoint is until a membership event: a battery
button need not be pressed first. Home skipped the details of one that was
not.

A contact, leak, motion, smoke or carbon monoxide sensor is added at once,
asleep or not. Until the bridge has its state a controller reads the idle one.
Sleeping sensors listen just after they send, so on the first frame of any
kind from a sensor whose state it lacks, the bridge reads the state and
reports the answer. A sensor the mesh has already heard is also asked when its
endpoint is added. Nothing waits for the answer. A question that was not
delivered is asked again on the next frame; a sensor that received it and gave
no state is not asked again until it leaves or rejoins. Motion sensors that
only send pulses have no state to read and are not asked.

A running bridge refuses a `change` that would give the endpoint other Matter
clusters or another device type, and an offline apply leaves the same change
for the next start, where the bridge serves it under the same ID and bumps
its ConfigurationVersion. Matter allows that, but controllers do not all follow
it: the Home Assistant Matter Server re-reads a bridge only when its list of
endpoints changes, so it kept a lamp's brightness control after the lamp
became an on/off light. Removing the endpoint and adding a new one is followed
by every controller.

Scenes and automations live in each controller, not in the bridge. A
controller that loses an endpoint drops it from its scenes and automations;
one that sees a new device type may show a new accessory that its scenes and
automations do not yet use. Review them in every controller after a `remove`
or a `change` to another device type.

A `rename` replaces a name a controller wrote to the endpoint's NodeLabel. A
controller that keeps its own name for an accessory, as Apple Home does once
you rename it there, goes on showing that name.

## Hiding a device without retiring it

`zigbee-matter --devices hide EPS STATE_DIR` takes bridged devices off
the Matter side while the bridge runs, and `--devices show EPS STATE_DIR`
brings them back; `--devices list STATE_DIR` names the hidden ones. EPS
lists endpoint IDs and inclusive ranges, such as `41,106` or `2-164`. A
request line longer than 4 KiB is refused whole, never applied in part. Nothing changes in bench.json or the endpoint ledger: a hidden device
keeps its endpoint ID, serial and name, and the Zigbee side keeps serving it.

Controllers see a hidden device leave, as for a retirement, and see it come
back as a new arrival under the same endpoint ID. Apple Home deletes an
accessory that leaves, with its room and scene memberships, and deletes a
scene or automation that is left with nothing in it: protect those before
hiding everything they use.

Hiding is node-wide: every controller loses the device, not just one. To
hide a device from one controller only, see the next section.
Home Assistant may need its Matter server to re-interview the bridge
before shown devices reappear; their entity IDs come back unchanged.

The hidden set is kept in `hidden.json` in the state directory and holds
across restarts. An inventory change applies to the shown devices and leaves
hidden ones hidden; retiring a hidden device drops it from the set. Hiding
every device is allowed.

## Hiding a device from one controller

`zigbee-matter --devices hide-from FABRIC EPS STATE_DIR` hides bridged
devices from one controller's fabric while every other fabric goes on seeing
them; `--devices show-to FABRIC EPS STATE_DIR` gives them back to it. Use it
for a device one ecosystem cannot show properly, such as an endpoint Apple Home
draws as a blank tile, while Home Assistant and the bridge-bridges that read
it over their own fabrics keep it.

FABRIC is the fabric's Compressed Fabric Identifier, 16 hex digits, or its
Fabric Index on this bridge. `--devices list STATE_DIR` lists every fabric
with both, its vendor ID, its label and the bridge's node ID on it, and what
is hidden from it:

```
Fabric 6 89383E7117C95365: vendor 0x1349, bridge node E1F5F09A, nothing hidden
Fabric 8 1C3B…: vendor 0x134b, bridge node 39, nothing hidden
```

To that fabric the devices are gone, exactly as with `hide` (Apple Home
deletes them, with their room and scene memberships), and the bridge's
ConfigurationVersion moves on once for the whole request. Other fabrics see
only the ConfigurationVersion change. Apple Home has been seen to follow a hide
only after a bridge restart, and to stall for a while after shows; hide in one
request, and show again only when you must.

A `hide-from` or `show-to` succeeds only once the node has given that fabric
its new view. If the node refuses it (it could not save its state, say), the
fabric leaves the bridge before the view reaches it, or the Matter server
stops, the command fails and says why, and `hidden.json` and the node's views
are put back as they were. `--devices list` marks a fabric whose view the node
refused at any other time, such as at start, with `NOT APPLIED` and the
reason. The bench check for all of this is in
[PER-FABRIC-VIEWS-QUALIFICATION.md](PER-FABRIC-VIEWS-QUALIFICATION.md).

The sets are kept in `hidden.json` under `hidden_from`, by Compressed Fabric
Identifier, so they hold across restarts and across a controller's fabric
getting a new index, and apply to a fabric commissioned later. Removing the
fabric from the bridge drops the node's copy; the entry in `hidden.json` stays
until you show the devices again or edit the file with the bridge stopped.

## What needs a restart

Only `sources` and `endpoint_labels` change live. Everything else in
`bench.json` (the radio port and network, ports, protocol services and OTA
settings) is read at start: edit it with the bridge stopped. The commissioning
codes, instance ID and bridge name are [fixed at the first
start](CONFIGURATION.md#identity-fixed-at-the-first-start). The inventory commands never change those fields.
