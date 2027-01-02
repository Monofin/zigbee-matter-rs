# Scene storage

The Matter stack, [Weft](https://github.com/Monofin/weft), keeps the scenes. They
are part of the node's one state record, `fabrics/weft/state.tlv` in the state
directory, beside the fabrics, access control and group memberships. The whole
record is replaced atomically, so scenes cannot be out of step with the fabric or
the group they belong to.

- Each light or outlet has 128 scene slots, of which one fabric can use 63. A
  slot takes space in the record only while it holds a scene.
- A scene belongs to the fabric that made it. Removing the fabric removes its
  scenes, and removing a group removes the scenes of that group.
- Which scene is current is not stored: after a restart no scene is valid until
  one is stored or recalled.

The record holds fabric credentials. Keep the entire state directory private; do
not attach it to public bug reports. Back it up as a whole:
[upgrades and backups](CONFIGURATION.md#upgrades-and-backups).

## State from before Weft

Before 19 December 2026 the bridge used another Matter stack, which stored scenes
in separate files named `fabrics/k_*`. The bridge does not read these. Controllers
commissioned then have to be commissioned again, and their scenes made again. Keep
the old files only to go back to an older bridge.
