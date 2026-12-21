# Sensor, battery and button boundaries

This review uses the pinned `zigbee-bridge-rs` device decoders at
`2756abcec6aa00ebf08bb1b579ade94ad6b977e4` and the same three-source catalogue as
the other ports. A catalogue entry is a candidate; endpoint and wire evidence
still decide whether the runtime can expose it.

| Family | Runtime mapping | Boundary that remains |
| --- | --- | --- |
| Lights and outlets | Confirmed On/Off, level, typed HS/enhanced hue/XY/CT, dimmable sockets, scenes and identify; source capability checks determine each endpoint | A descriptor with a colour cluster does not prove every optional colour command. Physical fades and legacy discovery quirks need device qualification. |
| Standard environment | Illuminance, temperature, humidity, pressure, flow; multiple quantities can share a physical endpoint without sharing observation timestamps | Leaf wetness, pH, conductivity and wind speed have no equivalent measurement cluster in the pinned Matter surface. A concentration or humidity cluster would change their meaning. |
| Air | CO, CO2, NO2, ozone and formaldehyde fractions become ppm; VINDSTYRKA's evidenced PM2.5 mass reading remains µg/m³ | Standard Zigbee PM2.5 volume fraction cannot become mass concentration without additional evidence. VOC index is not TVOC concentration. AirQuality stays Unknown without a reported rating or an explicitly qualified algorithm. |
| Occupancy | Typed sensor technology and reviewed IAS, IKEA and Aqara inputs | Neither a generic IAS alarm nor an arbitrary On command establishes occupancy. The reviewed pulse-only profiles own the inferred clear; other sensors require their actual restore report. |
| Contact and leak | Typed IAS ZoneType plus primary Alarm1, with normal enrollment and membership lifetime | Alarm2, tamper and battery-low do not change the contact/leak bit. Vibration has no equivalent typed detector in the pinned Matter device set. It must not become occupancy or a door opening. |
| Smoke, fire and CO alarms | No generic IAS-to-SmokeCOAlarm endpoint is advertised | IAS Fire includes heat detectors. Even a known smoke/CO model needs the mandatory Matter alarm-state semantics described below. |
| Batteries | Every device whose Basic PowerSource or Power Configuration server shows a source 1 battery, with its voltage/percentage/alarm reports; user-replaceable primary AA, AAA, C, D, CR2 and CR123A with an installation assertion add replacement details | ZCL battery sources 2 and 3 need endpoints of their own (one Power Source per endpoint); a mains device with a backup battery shows the battery only. Size alone does not establish chemistry or replacement policy. |
| Completed button actions | Existing reviewed Tuya buttons, SONOFF SNZB-01P, and both SOMRIG endpoints; native Switch events on each fabric | Arbitrary On/Off commands, scene-selection payloads and directional remotes are not silently recast as single/double/hold. Those controller roles need their own action and binding model. |

Batteries are discovered from the device's own answers; replacement details still
need the explicit `user_replaceable_primary` installation assertion. Adding AA/AAA/C/D uses the standard BatterySize designations; it does
not infer their chemistry or report a chemistry attribute. Numeric unknowns,
alarm state and replacement-needed remain independently sourced. See
[BATTERY.md](BATTERY.md).

## Alarm constraints

Matter 1.4.2 Application Clusters §2.11.6 requires ExpressedState, BatteryAlert,
TestInProgress, HardwareFaultAlert and EndOfServiceAlert for Smoke CO Alarm.
These are **not nullable** in the pinned generated schema. The `N` quality in
that table means nonvolatile; it is not a licence to return null. Required
events also include low battery, fault, end of service, self-test complete and
all-clear (§2.11.8).

IAS ZoneStatus supplies primary alarm, battery-low, trouble and test bits. It
does not establish the manufacturer's visible/audible alarm priority, an
end-of-service condition, or whether a Fire zone is a smoke rather than heat
detector. Alarm2 has type-specific meanings and is not universally a second
severity level. Returning Normal for missing state, or publishing a generic
BooleanState as a smoke detector, would hide that mismatch. Profiles must supply
those missing semantics before this port is enabled.

Normative reference: [CSA Matter 1.4.2 Application Cluster specification](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf).
The shared IAS decoder deliberately retains Fire separately from smoke.

## Button completion and routing

The reviewed donor `inputs.json` supplies model, manufacturer, endpoint, device
type and cluster-role evidence. The bridge reuses its typed decoder. SNZB-01P
reports completed gestures. SOMRIG reports an initial press before a short
release or double press, and a long-press edge before long release. Only the
completed action reaches the current Action Switch projection; a hold is
delivered on release. No timer guesses a double press or hold. Both SOMRIG
buttons remain separate Matter endpoints.

An explicit new admission binds reviewed command clients once. SONOFF uses
coordinator endpoint 1; SOMRIG's `0xfc80` uses endpoint 5. Endpoints 1–4 are
unchanged, and each Simple Descriptor remains within the Zigbee size bound.
No startup rebind sweep is added. A refused binding is recorded; timeout ends
that setup pass instead of repeating it or proceeding against a sleeping peer.

Incoming reports to the complementary endpoints are accepted only for their
declared cluster and direction. This also repairs ordinary concentration reports
bound to existing endpoints 3 and 4. Legacy endpoint-1 bindings and legitimate
external broadcasts remain accepted; wrong local endpoints, reversed roles and
loopback are rejected before publication.

The family fixture exercises battery state and metadata, all three completed
actions, both SOMRIG endpoints, and two Matter fabrics. The air fixture now sends
reports to the real complementary local endpoint instead of always endpoint 1.
These are simulated serial/consumer checks; physical hardware and controller UI
qualification are recorded separately by the test run, not inferred from this
document.
