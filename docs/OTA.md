# Zigbee firmware delivery

The coordinator serves publisher OTA files on Home Automation endpoint 1,
cluster 0x0019. It accepts device-initiated Query Next Image, Image Block and
Upgrade End. An instance with no catalogue answers queries with
`NO_IMAGE_AVAILABLE`. Loading an image alone authorizes no devices.

## Prepare the catalogue

Place the original publisher image and a JSON catalogue beside the private
`bench.json`. Set its top-level `ota_catalogue` to the catalogue filename.
Obtain and check the image against the publisher's trusted release information.
The bridge pins the bytes that pass the digest and Zigbee container checks.
A source URL records provenance. It is never fetched, and a checksum alone
does not authenticate the publisher.

```json
{
  "images": [{
    "id": "release-7",
    "file": "release-7.ota",
    "source": "https://example.invalid/vendor/releases/7",
    "sha256": "<64 hex digits from the verified release>"
  }]
}
```

The reader checks the declared lengths, image subelements, optional destination
IEEE and hardware bounds. Files must be local regular files. The combined
catalogue image budget is 128 MiB. Use `--check-config STATE_DIR` to preflight
the catalogue without attaching a radio.

## Approve or cancel one device

With the coordinator stopped, run one of the following under the instance owner
and restart normally. In Compose, pass the same arguments to the existing
service container entry point with the mounted state directory.

```sh
zigbee-matter --ota-schedule 0011223344556677 release-7 3600 /state
zigbee-matter --ota-cancel 0011223344556677 /state
```

These commands take the instance lock. An approval binds the device's IEEE
address and the image digest to a time window in seconds. The next query must
match manufacturer, image type and any hardware interval, and report an older
file version. Addresses used for delivery are resolved in the current radio
session. Each block uses the client's offset and maximum size. Retransmitting a
block returns the same bytes. After a restart or address lease change the client
can re-query and resume from its saved offset.

A successful Upgrade End records a durable receipt before the coordinator
permits the client to apply its validated image immediately. A duplicate Upgrade
End can receive the same answer after restart, while the approval is still
valid. A successful download does not establish that the device installed the
image. Verify the new running version after it restarts. A client abort or
invalid-image report during the transfer cancels the approval.

### After the device restarts

Matter controllers see a bridged device's versions in its Bridged Device Basic
Information (SoftwareVersion, SoftwareVersionString, HardwareVersion). These
come from the device's interview record. A record is never edited once it is
finished, so a new firmware shows only after a new interview:

1. Stop the instance. Write the device to a candidates file such as
   `[{"ieee":"14b457fffef69b75","short":62375,"awake":true}]`. Leave out
   `"awake"` for a battery device; it is interviewed the next time it wakes.
2. Run `zigbee-matter --adopt candidates.json /state`. Joining stays closed. The
   device is identified again on the existing network and gets a new
   `interview-v1-*.jsonl` record, which includes the Basic cluster's new
   ApplicationVersion and SWBuildID.
3. Point the device's `interview` fields in the manifest at the new record,
   check it with `--check-config` and start the instance.

The endpoints keep their IDs. The bridge publishes the new versions, and
controllers read them when the bridge's configuration version changes. A
running bridge given the new record through an inventory `change` entry also
re-exposes the endpoint when only its versions differ. If the new firmware
changes what the device offers, review the new record as you would at pairing.

The optional page-request service returns Unsupported Cluster Command so the
client can fall back to individual blocks. The catalogue accepts manufacturer
firmware images. It does not offer other file classes or broadcast firmware.
Backup and restore the entire private state directory, including the catalogue,
images and OTA schedule file. Restoring an older backup can restore an
unexpired approval, so review or cancel outstanding approvals before resuming
a restored instance.

The isolated Linux test is `BRIDGE_IMAGE=<candidate> python3 qualification/ota_trial.py`.
It uses an emulated Zigbee client, an otherwise empty synthetic firmware
payload and the packaged bridge. It compares the recovered file after a restart
and checks the response to a repeated completion request.

[Zigbee OTA Upgrade cluster, §§6.10–6.13](https://e2echina.ti.com/cfs-file/__key/communityserver-discussions-components-files/104/2047.docs_2D00_09_2D00_5264_2D00_21_2D00_00zi_2D00_zigbee_2D00_ota_2D00_upgrade_2D00_cluster_2D00_specification.pdf)
