# House pilot deploy tool (Daniels)

Copied into a release directory next to `instance/` and `pilot-settings.json`.

- `./pilot check` validates the release without stopping anything.
- `./pilot start` runs the image named in `pilot-settings.json` (an immutable `sha256:` image ID, not a tag) after `--check-config` passes:
  - If the original coordinator (`zigbee-bridge.service`) holds the radio, it is replaced as before.
  - If the new bridge is running (the pilot unit or `zigbee-matter-boot.service`), it is stopped and the new image started directly. The original coordinator is not started in between.
  - If the new image fails to start, the previously running image is started again and the command reports failure.
- `./pilot return` stops the new bridge, from either unit, and starts the original coordinator. It also works after a reboot, when no saved plan survives in `/run`.

Rollback needs `zigbee-bridge.service` to be loaded and not masked. It does not need to be enabled, because `zigbee-matter-boot.service` starts the new bridge at boot.

Install the boot unit as `/etc/systemd/system/zigbee-matter-boot.service` with its start script as `/usr/local/sbin/zigbee-matter-boot-run` (root-owned, mode 0755), and enable the unit. Leave `zigbee-bridge.service` disabled. Check with `systemd-analyze verify` after any edit: the start script exists because shell quoting inside `ExecStart=` is unescaped by systemd, which broke the first boot unit on the 2026-12-09 reboot.

Crash restart: both the boot unit and a `./pilot start` with no time limit use `Restart=on-failure`, so a crashed bridge comes back on its own. A stop through systemd (`./pilot start`, `./pilot return`, a conflicting `zigbee-bridge.service` start, shutdown) is never restarted, so only one process holds the radio. A restart of the pilot unit reuses its plan: the original state snapshot and the IAS import are not repeated. Time-limited pilots and rehearsals do not restart.
