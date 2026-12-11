# Primary-cell battery projection

Power Source is composed on the existing device endpoint. It neither creates a second detector nor derives battery health from a percentage.

An optional source setting, `"battery": "user_replaceable_primary"`, is an installation assertion that the battery is a user-replaceable primary cell. Cell size alone cannot establish an accessible holder. Only use this setting after checking the device. The interview must additionally establish, on that same Zigbee endpoint:

- Basic PowerSource `3` (battery), not mains with a backup source;
- Power Configuration server and typed BatterySize `3` (AA), `4` (AAA), `5` (C), `6` (D), `7` (CR2) or `8` (CR123A), and a valid BatteryQuantity;
- a typed BatteryAlarmState and BatteryAlarmMask with the minimum-threshold alarm enabled;
- at least one typed BatteryVoltage or BatteryPercentageRemaining attribute.

## Percentage-only devices

Some battery devices (for example the SONOFF SWV valve) answer BatterySize, BatteryQuantity and the alarm attributes with UNSUPPORTED_ATTRIBUTE and only report BatteryPercentageRemaining. For those, the source setting `"battery": "reported_percentage"` projects a percentage-only Power Source. The interview must establish, on that same Zigbee endpoint, Basic PowerSource `3`, a Power Configuration server and a typed BatteryPercentageRemaining. The Power Source has only the BATTERY feature: no replaceability, designation or quantity is claimed, BatVoltage is not advertised, and BatChargeLevel and BatReplacementNeeded stay InvalidState unless the device reports a source 1 alarm. No charge level is derived from the percentage.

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

Only instrument attributes actually evidenced are advertised. BATTERY and REPLACEABLE features include their mandatory replacement description and quantity. `Status` remains Unspecified: a report does not prove which source is presently powering a device. IAS battery-low and tamper flags are not silently mapped to the power or detector state.

Interview readings establish capabilities, not current values. Values start unknown, become current only from live reports, and expire under the same freshness policy as the other measurements. Nullable numeric attributes become null. Mandatory nonnullable alarm attributes report InvalidState until there is fresh evidence, rather than inventing OK/false. No percentage-to-health thresholds are invented.

## Evidence and qualification

The pinned Matter Power Source IDL defines battery percentage in half-percent units and requires replacement semantics. Zigbee ZCL Power Configuration supplies the typed voltage, percentage, cell and alarm attributes. Reference implementations used to cross-check the wire definitions:

- [CSA Matter 1.1 Core specification, Power Source](https://csa-iot.org/wp-content/uploads/2023/05/22-27349-002_matter-1-1-core-specification.pdf#page=615)
- [zigpy Power Configuration definitions](https://github.com/zigpy/zigpy/blob/dev/zigpy/zcl/clusters/general.py)
- pinned `rs-matter` Power Source IDL and generated handler contract in Cargo.lock.

The deterministic qualification fixture uses synthetic, typed AA/AAA/C/D and CR2/CR123A evidence and real Matter reads/subscriptions through two controller fabrics. It is a protocol qualification, not a physical battery discharge test. A hardware battery device has not been tested in this change.

## IAS enrollment

Automatic enrollment is now a separate coordinator session service. Its implementation, lifecycle contract, tests and remaining device-method boundaries are documented in [IAS-ENROLLMENT.md](IAS-ENROLLMENT.md). Battery projection does not interpret enrollment completion as a battery reading.
