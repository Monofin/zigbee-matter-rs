# Battery projection

Every bridged device that has a battery gets a Power Source cluster (BATTERY feature) with the Power Source device type, on each of its Matter endpoints: each endpoint is a bridged device of its own, so a temperature and humidity sensor shows its battery on both. Power Source neither creates a second detector nor derives battery health from a percentage.

## Discovered batteries

No setting is needed. A device has a battery when its own answers say so:

- its Basic PowerSource (ZCL 3.2.2.2.8) names a battery as the primary source (`3`), which makes the battery the Active source, or a wired primary with the battery bit (bit 7), which makes it a Standby source; any other PowerSource value means no battery, whatever else the device holds;
- or, when the device has not given its PowerSource (an adopted device, say), its Power Configuration server holds a battery level of source 1: BatteryVoltage or BatteryPercentageRemaining read as a typed uint8, a reporting configuration the device took or read back for one of them, or a report of one the bridge has received since. The role of such a battery is unknown, so Status is Unspecified.

The Power Configuration server may sit on another endpoint than the function (an IKEA VALLHORN has it on endpoint 1 and its sensors on 2 and 3); the source's own endpoint wins when it has one. Only levels shown to exist are advertised; when Basic alone shows the battery, both are, less any the device answered UNSUPPORTED_ATTRIBUTE. Nothing more is claimed: no cell, quantity, chemistry or replaceability (no REPLACEABLE feature), as ZCL BatterySize does not establish that a user can reach the holder.

A level received from a bridged device whose battery is not served yet is kept in `battery-levels.json` in the state directory (the endpoint and the levels, by IEEE address), and the battery is served from the next start: a Matter endpoint's clusters do not change while it is served. The bridge logs `Battery: <name> (<ieee>) reports battery attributes …` when it keeps one.

Reviewed Tuya profiles carry their battery in their own datapoints (see [TUYA-DATAPOINTS.md](TUYA-DATAPOINTS.md)): the soil sensor's battery is on its temperature and its moisture endpoint.

Limits, each for a reason:

- One battery per device: Matter allows one Power Source cluster per endpoint, and ZCL battery sources 2 and 3 (attributes 0x40 and 0x60 onward) would need endpoints of their own for each bridged device. They are not served.
- A mains device with a battery backup shows its battery (Standby), not its mains supply, for the same reason.
- BatChargeLevel and BatReplacementNeeded are mandatory and not nullable. They hold their defaults (OK, false) until the device reports a source 1 BatteryAlarmState; a device that only reports a percentage never shows Warning or Critical, as no threshold is invented.
- EndpointList names the device's own endpoint. An empty list would say the battery powers the whole bridge.
- Values start null and come only from the device's reports; a sleepy device is not read at startup.

## Primary cells with an installation assertion

An optional source setting, `"battery": "user_replaceable_primary"`, is an installation assertion that the battery is a user-replaceable primary cell. Cell size alone cannot establish an accessible holder. Only use this setting after checking the device. The interview must additionally establish, on that same Zigbee endpoint:

- Basic PowerSource `3` (battery), not mains with a backup source;
- Power Configuration server and typed BatterySize `3` (AA), `4` (AAA), `5` (C), `6` (D), `7` (CR2) or `8` (CR123A), and a valid BatteryQuantity;
- a typed BatteryAlarmState and BatteryAlarmMask with the minimum-threshold alarm enabled;
- at least one typed BatteryVoltage or BatteryPercentageRemaining attribute.

## Percentage-only devices

Some battery devices (for example the SONOFF SWV valve) answer BatterySize, BatteryQuantity and the alarm attributes with UNSUPPORTED_ATTRIBUTE and only report BatteryPercentageRemaining. For those, the source setting `"battery": "reported_percentage"` projects a percentage-only Power Source. The interview must establish, on that same Zigbee endpoint, Basic PowerSource `3`, a Power Configuration server and a typed BatteryPercentageRemaining. The Power Source has only the BATTERY feature: no replaceability, designation or quantity is claimed, BatVoltage is not advertised, and BatChargeLevel and BatReplacementNeeded keep their defaults unless the device reports a source 1 alarm. No charge level is derived from the percentage.

The installation assertion establishes primary-cell replacement policy; the reported size establishes the designation. AA/AAA/C/D size alone does not establish chemistry, so no chemistry attribute is invented. Built-in/other/unknown sizes, rechargeable cells, backup batteries and multi-source devices require additional evidence and are not classified by this implementation.

## Wire semantics

| Zigbee input | Matter output |
| --- | --- |
| BatteryVoltage, uint8 in 100 mV | BatVoltage in mV; `0xff` becomes null |
| BatteryPercentageRemaining, uint8 in half-percent units | BatPercentRemaining in the same half-percent units; `0xff` becomes null; 201–254 rejected |
| Source 1 minimum-threshold alarm | BatChargeLevel Critical and BatReplacementNeeded true |
| Source 1 threshold 1, 2 or 3, without minimum alarm | BatChargeLevel Warning and BatReplacementNeeded false |
| All source 1 alarm bits clear | BatChargeLevel OK and BatReplacementNeeded false |
| Other battery-source alarm bits | Do not change source 1 interpretation |

Only instrument attributes actually evidenced are advertised. BATTERY and REPLACEABLE features include their mandatory replacement description and quantity. With an installation assertion `Status` is Active, as the assertion requires Basic PowerSource `3`. IAS battery-low and tamper flags are not silently mapped to the power or detector state.

Interview readings establish capabilities, not current values. Values start unknown and become current only from live reports. Nullable numeric attributes become null. No percentage-to-health thresholds are invented.

## Evidence and qualification

The Matter Power Source cluster defines battery percentage in half-percent units and requires replacement semantics. Zigbee ZCL Power Configuration supplies the typed voltage, percentage, cell and alarm attributes. Reference implementations used to cross-check the wire definitions:

- [CSA Matter 1.1 Core specification, Power Source](https://csa-iot.org/wp-content/uploads/2023/05/22-27349-002_matter-1-1-core-specification.pdf#page=615)
- [zigpy Power Configuration definitions](https://github.com/zigpy/zigpy/blob/dev/zigpy/zcl/clusters/general.py)
- the Power Source cluster of Weft (`weft-node`), at the revision in Cargo.lock.

The deterministic qualification fixture uses synthetic, typed AA/AAA/C/D and CR2/CR123A evidence and real Matter reads/subscriptions through two controller fabrics. It is a protocol qualification, not a physical battery discharge test. A hardware battery device has not been tested in this change.

## IAS enrollment

Automatic enrollment is now a separate coordinator session service. Its implementation, lifecycle contract, tests and remaining device-method boundaries are documented in [IAS-ENROLLMENT.md](IAS-ENROLLMENT.md). Battery projection does not interpret enrollment completion as a battery reading.
