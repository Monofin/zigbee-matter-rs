# Typed electrical metering

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, so they are evidence for
> the Zigbee side only. The suite was ported to the current bridge on 2 January
> 2027 and covers the Matter side
> ([how to run it](../README.md#qualifying-a-migration)).

The standard metering path exposes separate measurements with explicit units
and calibration. A quantity is never inferred from a different quantity: RMS
voltage is not an instantaneous voltage measurement, reactive power is not
active power, and importing energy is independent of exporting it.

| Zigbee measurement | Matter attribute | Matter units |
| --- | --- | --- |
| ActivePower | ElectricalPowerMeasurement.ActivePower | mW |
| ReactivePower | ElectricalPowerMeasurement.ReactivePower | mVAR |
| ApparentPower | ElectricalPowerMeasurement.ApparentPower | mVA |
| RMSVoltage | ElectricalPowerMeasurement.RMSVoltage | mV |
| RMSCurrent | ElectricalPowerMeasurement.RMSCurrent | mA |
| ACFrequency | ElectricalPowerMeasurement.Frequency | mHz |
| PowerFactor | ElectricalPowerMeasurement.PowerFactor | hundredths of a percent |
| DCVoltage | ElectricalPowerMeasurement.Voltage | mV |
| DCCurrent | ElectricalPowerMeasurement.ActiveCurrent | mA |
| DCPower | ElectricalPowerMeasurement.ActivePower | mW |
| CurrentSummationDelivered | ElectricalEnergyMeasurement.CumulativeEnergyImported | mWh |
| CurrentSummationReceived | ElectricalEnergyMeasurement.CumulativeEnergyExported | mWh |

The [Matter 1.4.2 application specification](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf#page=236)
defines these distinct types and milli-units. Frequency additionally has a
0–1,000,000 mHz range. Power factor preserves signed -100% through +100%,
converting Zigbee integer percent to Matter hundredths of a percent without
applying an unrelated power scale. Calibration ranges and absolute error are declared per
quantity, in that quantity's units. Imported and exported cumulative energy
share one cluster accuracy declaration, so their configured calibrations must
agree.

The Zigbee source uses its associated multiplier and divisor: AC power,
voltage, current and frequency have different formatting attributes. Each
correlated read requests its complete ratio and sample together; energy also
requests the unit of measure. The [NXP electrical measurement reference](https://mcuxpresso.nxp.com/mcuxsdk/25.09.00/html/middleware/wireless/zigbee/Docs/JNUG3132/electrical_measurement_cluster/topics/enumerations.html)
and [TI's ZCL attribute definitions](https://software-dl.ti.com/simplelink/esd/simplelink_lowpower_f3_sdk/9.12.00.19/exports/docs/third_party/zboss_r23/doxygen/html/group___z_b___z_c_l___e_l_e_c_t_r_i_c_a_l___m_e_a_s_u_r_e_m_e_n_t.html)
identify the source attributes. Checked integer arithmetic preserves wide
summation counters and rounds signed values symmetrically to the nearest
milli-unit. Bad wire types, missing or duplicate operands, zero scale factors,
invalid sample sentinels and unsupported energy units produce unknown values.
No previous transaction's ratio is reused.

The default source phase is A. Explicit `phase: "b"` or `phase: "c"` selects
that phase's Zigbee sample attributes while retaining the shared formatting
attributes. Each phase has its own Matter endpoint and durable identity.
Frequency and cumulative energy remain unphased because these source attributes
do not provide phase-specific values. The bridge does not invent a total by
summing partial measurements.

`qualification/typed_meter_fixtures.py` supplies one synthetic instrument with
distinct readings on all three phases. It exercises native reads, subscriptions,
accuracy metadata, imported/exported energy events, invalid and missing responses,
recovery and stable endpoint identities across the suite's restart. The calibration
numbers are synthetic test inputs, not accuracy claims for real products.

The native run also writes `ha-typed-meters-<phase>.json`. Run
`qualification/ha_typed_meters.py` against that capture inside the pinned HA image
with networking disabled. It uses HA's actual Matter discovery and sensor
implementations to check the 21 AC quantity/direction/phase entities and the
three DC entities in the separate `ha-dc-meters-<phase>.json` capture, their units,
state classes, state updates and identities. This consumer check does not qualify
the live Matter websocket transport, HA dashboard rendering or Apple Home UI.

DC sources use the same reusable quantity interface with an explicit mode, for
example `{"electrical_measurement":{"quantity":"voltage","power_mode":"dc",
"accuracy":{"minimum":-50000,"maximum":50000,"fixed_max":100}}}`.
Those illustrative accuracy values are not a calibration for a real instrument.
Co-locate a calibrated `active_power` source as required by Matter. The bridge
reads Zigbee MeasurementType bit 6 with every DC sample and its DC multiplier
and divisor. An absent DC bit, unsigned sample, sentinel, lost response, or
invalid ratio yields unknown. No AC phase, RMS reading, frequency or reactive
quantity is fabricated. AC and DC sources cannot be mixed on one endpoint; a
single physical endpoint currently selects one of those measurement modes.
Existing configurations without `power_mode` retain AC behavior.

`runtime_trial.sh meter` runs just AC/DC native qualification, including both
independent fabrics and a restart from a copied backup. The DC fixture verifies
DirectCurrent metadata and exact signed mV/mA/mW values. The pinned HA consumer
uses its ordinary voltage, active-current, power and power-factor sensor classes;
Apple Home presentation still requires a physical controller/UI check.
