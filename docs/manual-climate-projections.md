# Standard fan and heating thermostat projections

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, so they are evidence for
> the Zigbee side only. The suite was ported to the current bridge on 2 January
> 2027 and covers the Matter side
> ([how to run it](../README.md#qualifying-a-migration)).

These projections use standard Zigbee attributes, the shared coordinator transaction path,
and Matter handlers. They do not call MQTT, Home Assistant, or an external heating controller.
A successful control response requires a correlated Zigbee readback. An uncertain write is
never replayed; the shared reconciliation mechanism reads the device instead.

## Manual Fan Control

An interview must establish Zigbee profile `0x0104`, a Fan Control server, a typed `FanModeSequence` of 0 or 1,
a compatible typed `FanMode`, and an Identify server. The projected Fan device also has
host-side Matter Groups support. Three manual modes map to Off/Low/Medium/High;
two manual modes map to Off/Low/High.

The mandatory Matter percent interface uses contiguous mode ranges. A PercentSetting request
selects the mode whose range holds it, and stands once the fan confirms that mode, until the fan
changes to another. PercentCurrent
is the canonical percentage of the confirmed discrete mode, not a claim of measured RPM or an
arbitrary requested percentage.
Unknown/expired mode evidence is not presented as a current speed. There is no startup motor command.

This manual profile does not advertise AUTO; the [standard climate ports](STANDARD-CLIMATE.md) add it for the sequences that have it. Variable speed, Step, oscillation, direction and wind features are not advertised. In
particular, a Zigbee automatic mode alone does not establish the operating speed required by
Matter PercentCurrent. Manufacturer-specific fan controls require separate adapters.

## Heating-only Thermostat

An interview must establish profile `0x0104`, standard Thermostat and Identify servers, typed
absolute and user heating bounds, HeatingOnly control sequence, Off or Heat mode, an occupied
heating setpoint, and a LocalTemperature attribute. The temperature may carry the standard
unknown sentinel. Contradictory or incomplete evidence does not qualify.

The Matter endpoint exposes HEAT, LocalTemperature, occupied heating setpoint, Off/Heat,
HeatingOnly and the physical absolute heating limits. It has host-side Matter Groups support.
The physical thermostat owns its setpoint and persistence. All command transactions re-read its
current bounds and capability. Relative SetpointRaiseLower requests send exactly one native Zigbee relative command: the device
applies it to its current setpoint and clamps to its own current bounds. This preserves knob or
schedule changes between host reads and the command. The bridge requires its response and then
reads back the resulting state; it does not infer a target from a stale host snapshot. Amounts are
tenths of a degree. Both adjusts the supported heating setpoint; Cool is rejected.

Cooling, automatic changeover, schedules, presets, occupancy-specific setpoints, editable user
bounds, calibration, valve position and heating-demand telemetry are not advertised by this
subset. User bounds still constrain writes even though they are not editable through this
projection. No relay activity or valve position is inferred from SystemMode. Devices that use
Tuya datapoints or manufacturer attributes need separate adapters.

## Qualification

The isolated serial fixture exercises both profiles from two independently commissioned Matter
fabrics and again after bridge restart. Tests cover capability metadata, valid and invalid writes,
confirmed readback, single physical mutation, fan percentage persistence/subscriptions,
thermostat relative adjustment and bounds, and explicit unknown-temperature recovery.
A deterministic fixture changes the physical setpoint between pre-read and command to check that
the adjustment applies to the new value. All stages hold the same Zigbee membership generation;
a rejoin invalidates the operation. A concurrent fan control request returns Busy rather than
waiting indefinitely behind another write. These tests do not qualify physical fan motors or thermostat hardware. The aggregate qualification
suite must also run with the shared Groups, identity and persistence implementation.

## Normative references

- [Matter Application Cluster specification 1.4.2](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf):
  Thermostat section 4.3 (especially SetpointRaiseLower 4.3.10.1), Fan Control section 4.4
  (especially percent mapping 4.4.6.3 and actual current speed 4.4.6.4).
- [Matter Device Library 1.3](https://csa-iot.org/wp-content/uploads/2024/05/matter-1-3-device-library-specification.pdf):
  Thermostat 9.1 and Fan 9.2, including Identify and Groups conformance.
- Weft's cluster definitions and the Zigbee ZCL type catalogue supply identifiers,
  wire types and enum values. No specification document is included in this repository.
