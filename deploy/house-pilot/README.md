# House pilot deploy tool (Daniels)

Copied into a release directory next to `instance/` and `pilot-settings.json`.

- `./pilot check` validates the release without stopping anything.
- `./pilot start` runs the image named in `pilot-settings.json` (an immutable `sha256:` image ID, not a tag) after `--check-config` passes:
  - If the original coordinator (`zigbee-bridge.service`) holds the radio, it is replaced as before.
  - If the new bridge is running (the pilot unit or `zigbee-matter-boot.service`), it is stopped and the new image started directly. The original coordinator is not started in between.
  - If the new image fails to start, the previously running image is started again and the command reports failure.
- `./pilot return` stops the new bridge, from either unit, and starts the original coordinator. It also works after a reboot, when no saved plan survives in `/run`.

Rollback needs `zigbee-bridge.service` to be loaded and not masked. It does not need to be enabled, because `zigbee-matter-boot.service` starts the new bridge at boot.

Install the boot unit as `/etc/systemd/system/zigbee-matter-boot.service` and enable it. Leave `zigbee-bridge.service` disabled.
