# Standard climate ports

> **Results from the earlier Matter stack.** The bridge moved to
> [Weft](https://github.com/Monofin/weft) on 19 December 2026. The native
> two-fabric runs recorded here were made before that, so they are evidence for
> the Zigbee side only. The suite was ported to the current bridge on 2 January
> 2027 and covers the Matter side
> ([how to run it](../README.md#qualifying-a-migration)).

The thermostat and fan ports use the physical Zigbee endpoint's standard
attributes. They do not import MQTT state, schedules, vendor mode names, or a
house-wide heating controller.

| Function | Evidence and behavior |
| --- | --- |
| Heating, cooling and automatic changeover | Thermostat `ControlSequenceOfOperation`, typed setpoints and absolute/user bounds. Auto also requires the standard minimum deadband. Unsupported modes are rejected before transmission. |
| Occupied and unoccupied setpoints | Occupancy is exposed only when its bitmap and every required unoccupied setpoint are present. Both pairs obey their user bounds and the automatic heat/cool deadband. |
| User bounds and calibration | Standard writes use centidegrees for setpoints/bounds and tenths of a degree for calibration. A write requires current constraint values and is acknowledged only after matching readback. |
| Running state and demand | Reported relay state and PI demand remain independent of desired mode. RunningMode is offered only with Auto, as specified by Matter's conditional conformance. Unknown values remain unavailable. |
| Fan Auto | All five standard Zigbee mode sequences are supported. Zigbee's Off/On/Auto mode `On` becomes Matter's canonical `High`, and is translated back for a physical write. |
| Variable fan speed, direction, rocking and wind | No generic claim: Zigbee Fan Control R8 has only FanMode and FanModeSequence. These need separately evidenced device-specific controls; Matter's richer attributes alone are not evidence that a Zigbee endpoint implements them. |

The legacy `heat_thermostat` and two manual `fan` manifest variants remain
accepted. `thermostat` carries the extended, interviewed capability declaration;
optional attributes are omitted from Matter metadata when absent. The native
server owns those metadata vectors for its entire lifetime.

A thermostat read batches at most six scalar attributes per correlated Zigbee
request. Every requested ID and type must appear exactly once. Each observation
retains its response frame's receive time, so a later batch cannot overwrite a
newer interleaved report or renew an older reading's age. One member generation
covers validation, mutation and confirmation. Relative changes use the native
SetpointRaiseLower command once; the host does not calculate and replay an
absolute target. Failed confirmation is not permission to retransmit a mutation.

Legal thermostat setpoint writes move the opposite setpoint when needed for the
deadband; user-limit writes minimally adjust the affected setpoints. The bridge
orders distinct writes so every intermediate state satisfies the constraints,
confirms each step, and stops on concurrent changes. It does not assume atomic
Zigbee writes. A partial failure invalidates coupled state and never replays the
sequence. Writes to the control-sequence and deadband declarations are successful
no-ops, as Matter requires. The backend supplies an optional calibration range in
tenths of a degree; the reusable frontend validates it against Matter's range and
clamps requested values to it. The standard Zigbee adapter supplies ±2.5°C only
when the endpoint implements the calibration attribute. Absence never implies a
default range or an exposed calibration control.

The frontend accepts Matter's current 0–12.7°C deadband range. The Zigbee adapter
independently enforces R8's 1–2.5°C range during interview, reads and reports;
an invalid report clears that observation. A wider frontend range must not relax
validation at the source boundary. The frontend regressions exercise valid
non-Zigbee deadbands as well as Zigbee's usual range.

In Auto, a standard Zigbee fan reports its selected mode but not the speed it
currently chooses. Matter PercentSetting is therefore null; PercentCurrent is
unavailable rather than invented. Manual percentages remain quantized to the
physical sequence: a requested percentage selects the mode whose range holds it.
Once the fan confirms that mode, PercentSetting shows the percentage asked for and
PercentCurrent the mode's own. A controller's null percentage write changes nothing.

## Qualification and consumer limits

`qualification/climate_fixtures.py` supplies separate synthetic thermostat and
fan peers to the native two-fabric suite. It covers cooling, Auto, enhanced heat,
occupied/unoccupied setpoints, bounds, calibration, native relative changes,
independent occupancy/running/demand reports, subscriptions, refusal, an ignored
write, a missing confirmation, unknown-value recovery and restart reruns. These
are simulated Zigbee peers reached through the real serial protocol and native
Matter controllers; they are not physical thermostat tests.

`qualification/capture_ha_inputs.py` records native-controller attribute reads.
`qualification/ha_standard_mappings.py` imports the installed Home Assistant
2026.11.3 Matter discovery and entity implementations, with only their network
transport replaced by a recording boundary. Its climate, colour, combined-cover
and fan checks exercise actual entity construction, scaling and public control
methods. A successful harness run establishes that consumer boundary, not a live
HA websocket session or Apple Home's UI.

This HA version exposes the main climate setpoints and modes, including the
Auto temperature range and actual relay state as `hvac_action`. It also exposes a
calibration configuration number and a heating-demand diagnostic sensor, but no
unoccupied-setpoint controls or cooling-demand entity. Its calibration UI permits
the newer Matter range, wider than Zigbee's ±2.5°C; the bridge clamps to the supported Zigbee limit and confirms that physical value. HA uses absolute temperature limits rather than narrower user limits;
the bridge still checks the latter. HA also updates its local SystemMode after a
successful write RPC; a refused RPC does not change that cached mode. These are
consumer behaviors, not extra Zigbee capabilities.

The captured-input consumer harness does not establish whether a live Matter
server clears an earlier manual PercentCurrent when an Auto fan returns an
unavailable attribute. Auto mode control is qualified; its actual-speed telemetry
and live client error handling remain separate limits.

## References

- [Matter 1.6 Thermostat data model](https://github.com/project-chip/connectedhomeip/blob/master/data_model/1.6/clusters/Thermostat.xml)
- [CSA Matter 1.4.2 application clusters](https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf)
- [NXP Zigbee Fan Control](https://mcuxpresso.nxp.com/mcuxsdk/25.12.00/html/middleware/wireless/zigbee/Docs/JNUG3132/Fan_Control_cluster/topics/fan_control_cluster.html)
