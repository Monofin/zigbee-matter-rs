# Offline endpoint inventory

Use the operator CLI to add reviewed functions to the Matter bridge or retire
endpoints. It allocates stable endpoint IDs from the current manifest and saved
identity ledger. Removed IDs remain reserved permanently, including when a
device later returns. It never opens the Zigbee port, pairing, MQTT or a Matter
listener.

Stop this bridge instance before using inventory commands. The tool uses the
same store lock as the running coordinator and refuses access while another
process owns it; it does not stop or signal that process. Export and preview
take a shared offline lock and write no files. They require an initialized
state directory containing `bridge.lock`. Apply takes the exclusive lock and
can initialize a new offline store in an already configured private directory.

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

Prepare a versioned JSON plan. `remove` contains exact active Matter endpoint
IDs. Each `add` entry names a new endpoint and supplies one or more compatible
source functions. Omit `matter_endpoint` from additions: the allocator selects
the first unused ID from 2 through 65534. An ID removed by this same plan is
still reserved and will not be reassigned.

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

Restart the bridge only after the completed apply and configuration check.
Existing endpoint IDs and fabric credentials stay intact. For rollback, keep a
full private-state backup as described in [Configuration](CONFIGURATION.md),
including the identity ledger. Do not restore an older manifest while discarding
newer reservations; a failed addition should remain reserved rather than become
another accessory's identity.
