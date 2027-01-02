# Zigbee Time and Tuya services

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, so they are evidence for
> the Zigbee side only. The suite was ported to the current bridge on 2 January
> 2027 and covers the Matter side
> ([how to run it](../README.md#qualifying-a-migration)).

`zigbee-services` is a transport-independent library. Its caller supplies a
verified device profile, an incoming ZCL frame and one clock instant. It returns
an optional reply and diagnostic observation; it owns no socket, timer, serial
port or MQTT client. `ember-coordinator` owns delivery and membership checks.
Matter commands and subscriptions continue through the same coordinator session.

## Configuration

Optional fields in the private `bench.json`:

```json
{
  "services": {
    "time_zone": "Europe/London",
    "gateway_internet": false
  },
  "service_interviews": ["curtain-interview.jsonl"]
}
```

The default timezone is UTC. IANA rules are bundled in the executable, so a
minimal container does not need the host's timezone files. Invalid zones fail
configuration validation. The host must maintain a correct system clock; the
bridge does not claim to have measured clock synchronization quality.

`gateway_internet` is an explicit deployment policy: true permits an online
answer, false answers offline, and omission means unknown. Unknown produces a
ZCL failure rather than inventing connectivity from a Matter controller's presence.
This is not a reachability probe and does not enable Tuya cloud access. If actual
Internet reachability must be measured, a separate policy provider is still needed.

Completed interviews referenced by device sources are loaded automatically.
`service_interviews` adds reviewed service peers whose Matter datapoint port is
not implemented yet. Entries must be filenames inside the private instance
directory. Conflicting manufacturer/model identities are rejected before opening
the radio. Imported short addresses do not establish current membership.

## Standard Time cluster (0x000a)

The endpoint-1 Home Automation server handles Read Attributes, Discover
Attributes, Write Attributes, Write Attributes Undivided and Write Attributes No
Response. It exposes UTC, TimeStatus, standard offset, DST start/end/shift,
standard time, local time and ClusterRevision. One instant drives every value
within a response. Unrepresentable values are invalid or unsupported rather than
wrapped. Superseding is the writable TimeStatus bit and is session-local;
clock and timezone attributes are read-only.

The implementation preserves the request sequence and response direction,
rejects malformed and unsupported requests, and does not answer a response with
another response. Requests must be unicast to the registered local endpoint and
profile. Replies retain incoming APS encryption. The single-frame response
budget is 64 payload bytes; an oversized read fails explicitly without silently
omitting attributes. Fragmented responses are not implemented.

## Tuya cluster (0xef00)

Manufacturer, model, endpoint, profile and server clusters select the pinned,
reviewed `zigbee-devices` profile. TS0601 alone is insufficient. The shared
implementation determines which services that family actually supports:

- MCU time requests preserve both the ZCL and MCU sequence numbers, use the
  profile's Unix or Zigbee epoch and send UTC plus the configured local time.
- Gateway status uses the explicit policy above and the reviewed wire encoding.
- MCU version requests are sent during an admitted interview when the device has
  no Basic build ID and its profile supports the service. Responses update a
  session diagnostic; they do not invent a Matter software-version attribute.
- Ordinary and alternate datapoint reports are validated using the shared
  decoder and receive a default response when required. They remain visible to
  the application and transaction waiters. A protocol acknowledgement does not
  mean a datapoint has a Matter projection.
- Existing profile-selected Basic setup reads remain in the interview path.

There are no speculative retries of these requests. Version observations are
invalidated when the membership changes. The coordinator checks its verified
IEEE/short-address mapping and destination lifetime before delivery. Cancellation
of an in-flight serial transaction retires that session; it cannot be resumed
with another command after an ambiguous prefix.

## Evidence and limits

Pure tests cover epochs, timezones, both DST boundaries, non-hour DST, malformed
payloads, response sizing, writes, profile selection and sequence preservation.
Pseudo-terminal tests exercise a peer request during another EZSP transaction,
APS security, address reuse, version invalidation and cancellation during a reply.
The native two-fabric suite injects Time and Tuya exchanges while issuing Matter
commands and repeats them after restarting the bridge.

These are protocol and integration tests, not RF or device-firmware qualification.
[Reviewed Tuya datapoint mappings](TUYA-DATAPOINTS.md) now run alongside these
services. Remaining product mappings, product-specific schedules, and generic
server responses for other ZCL clusters remain separate work. Neither these
services nor the catalogue imply support for every Tuya device.

## Protocol references

The Tuya services use the reviewed profiles and codecs from the locked shared
library, checked against Tuya's [generic Zigbee interface](https://developer.tuya.com/en/docs/iot/tuya-zigbee-universal-docking-access-standard?id=K9ik6zvofpzql)
and [MCU protocol](https://developer.tuya.com/en/docs/mcu-standard-protocol/mcusdk-zigbee-uart-protocol?id=Kdg17v4544p37).
Standard Time attribute identifiers are also documented by [TI's ZCL Time reference](https://software-dl.ti.com/simplelink/esd/simplelink_cc13xx_cc26xx_sdk/latest/exports/docs/zigbee/doxygen/zigbee/html/group___z_c_l___g_e_n_e_r_a_l___t_i_m_e___c_l_u_s_t_e_r.html).
The unsupported-command reply follows ZCL 8's consolidated `0x81` status; see
[TI's ZCL 8 migration guide](https://software-dl.ti.com/simplelink/esd/simplelink_lowpower_f3_sdk/9_20_00_81/exports/docs/third_party/zboss_r23/doxygen/html/zcl8_guide.html).

## Queries for firmware updates

Endpoint 1 offers compatible, digest-pinned publisher images to individually
approved Zigbee peers. Other queries receive `NO_IMAGE_AVAILABLE` with the
request sequence. The full-file PTY and restart test uses the packaged bridge.
The native Matter qualification also exercises the empty-catalogue case while
a controller is using the bridge. See [OTA configuration and grants](OTA.md).

[Z-Stack OTA command reference](https://software-dl.ti.com/simplelink/esd/simplelink_cc13xx_cc26xx_sdk/latest/exports/docs/zigbee/doxygen/zigbee/html/group___z_c_l___o_t_a___c_l_u_s_t_e_r___m_a_c_r_o_s.html)
