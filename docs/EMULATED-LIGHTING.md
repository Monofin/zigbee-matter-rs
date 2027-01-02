# Bridge-emulated Lighting services

Matter requires every light and every plug-in unit to have the OnOff Lighting feature
(GlobalSceneControl, OnTime, OffWaitTime, StartUpOnOff, OffWithEffect,
OnWithRecallGlobalScene, OnWithTimedOff), the Level Control StartUpCurrentLevel
attribute and the Identify TriggerEffect command. Many Zigbee lamps lack some or
all of these. Tuya lamps (TS0501B, TS0504B, TS0505B) answer none of the Lighting
attributes. IKEA TRÅDFRI white lamps have the attributes but do not list the
Lighting commands. Some GLEDOPTO lamps list no commands at all.

The bridge provides the services the interview did not establish, on every
light and outlet, so each one meets its Matter device type. Nothing needs to be
configured; the `"emulate_lighting"` setting older configurations carry is
accepted and has no effect. A device with no typed OnOff value at all is
refused, because the bridge could not follow its state.

Some outlets have no Zigbee On/Off at all. The bridge emulates every service for
one served from a settable Binary Output or Binary Value. For a reviewed Tuya
outlet it emulates the timers and global scene, while StartUpOnOff is the
device's own `power_on_behavior`: 0 is off, 1 is on and null is previous. The
device applies that setting itself, also while the bridge is stopped. It cannot
toggle at power-on, so writing 2 fails and the value stays what the device
holds. Both sockets of a double socket share the one setting.

The services are judged in three groups, so the lamp keeps any group it has:

| Group | Emulated when the interview lacks |
|---|---|
| Timers and global scene | typed GlobalSceneControl/OnTime/OffWaitTime, write access to the timers, and received commands 0x40–0x42 |
| Power-on state | typed StartUpOnOff with write access |
| Power-on level (dimmable only) | typed StartUpCurrentLevel with write access and Level commands 0–7 |
| Power-on colour temperature (colour temperature lights) | a StartUpColorTemperatureMireds value within the lamp's range (null or in range) |

Identify TriggerEffect is emulated, on any endpoint with an Identify server
that does not list command 0x40, by identifying for the effect's length. The bridge logs the emulated groups for each
endpoint at startup.

## What the bridge does, and what it never claims

OnOff, CurrentLevel and colour always remain the lamp's observed values. The
bridge only sends ordinary On, Off, MoveToLevel and colour commands, and a value
changes only when the lamp confirms or reports it.

- **OnWithTimedOff, OnTime, OffWaitTime** follow the Matter OnOff server
  (connectedhomeip `on-off-server.cpp`). The bridge counts the timer. When OnTime
  runs out it sends Off, and OnOff still shows On until the lamp confirms. A
  lamp turned off by a wall switch or remote clears OnTime and starts the
  OffWaitTime guard, as a real server would. Written OnTime and OffWaitTime
  values do not start the timer, as in the reference server.
- **OffWithEffect** stores the global scene (level, and colour temperature or
  XY when the lamp is in that colour mode) and sends Off. The lamp's own Off
  transition stands in for the requested effect.
- **OnWithRecallGlobalScene** restores the stored level and colour, then sends
  On. It is discarded while GlobalSceneControl is true.
- **StartUpOnOff and StartUpCurrentLevel** are applied when the lamp sends a
  Device Announcement after a power cycle. The bridge waits 3 seconds, reads
  what the lamp chose by itself, then sends only the commands needed. Null
  restores the state the bridge saw before the announcement. A level is applied
  only if the lamp ends up on. The bridge never guesses: if it did not know the
  state before, or the lamp does not answer, nothing is applied and the log
  says so.
- **StartUpColorTemperatureMireds** is applied the same way, after the level:
  a fixed value, or for null the colour temperature the lamp had before. It is
  applied only if the lamp ends up on and is not already at that value.
- **TriggerEffect** becomes a timed Identify: Blink 1 s, Okay 2 s, ChannelChange
  8 s, Breathe 15 s, StopEffect ends it, FinishEffect lets it end by itself.

## Limits

- While the bridge is not running nothing applies the power-on settings. The
  lamp's own power-on behaviour shows until the bridge sees the next
  announcement.
- After a power cycle the lamp shows its own power-on state for a few seconds
  before the bridge corrects it.
- A lamp that announces itself without a power cycle (a rejoin) gets the same
  treatment. With the default null settings this changes nothing, because the
  target is the state it was already in. An explicit Off, On or Toggle setting
  is applied again.
- Timers count in the bridge. A timer that runs out while the bridge is stopped
  sends its Off once the bridge sees the lamp on after restarting.

## Storage

Settings, the global scene and running timers are kept in
`lighting-emulation.json` in the state directory, keyed by IEEE address and
Zigbee endpoint (and socket, for a Tuya double socket) so a renumbered Matter endpoint keeps them. The file is written
and synced only when a controller changes a setting or a timer starts, stops or
is cleared by an OnOff change, never per report.
