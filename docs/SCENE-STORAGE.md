# Scene storage and controller ownership

Scenes are stored in independently bounded endpoint tables. Each scene owner is
identified by the Matter root CA public key, FabricID and this bridge's NodeID.
A local FabricIndex is a slot, not an enduring controller identity. Renewing an
operational key or NOC under the same root, fabric and node preserves scenes.

The owner map and its revocation generations are committed in one atomic store
record. A fresh random 128-bit store incarnation prevents a missing ownership
record from accidentally making old generations current again. Startup reads the durable fabric credentials and reconciles that map
before serving or commissioning. A deleted or replaced owner advances its
generation, including for endpoint tables no longer present in the configuration.
This covers a power loss after credential deletion but before the SDK's fabric
removal notification. A failed reconciliation prevents startup. Writes also
check durable ownership; a stale staged table cannot be reassigned to a new owner.

## Older unowned tables

Older scene formats recorded only the local fabric index. They cannot prove that
the controller occupying that index today is the one that created those scenes.
The bridge leaves these private blobs intact and starts empty owned tables. It
prints a migration notice; it does not silently assign old scenes to a controller.
The old shared Scenes key, unowned endpoint partitions and old epoch record are
retained for explicit recovery and remain part of a full private backup.

Before recovery, stop the instance, take a full backup and establish the original
root public key, FabricID and bridge NodeID from a known-good backup from before
any controller removal/recommissioning. Re-create the intended scenes from the
verified controller. There is no automatic adoption command: copying individual
unowned scene files into current storage does not establish ownership. Restoring
a complete known-good backup restores its credentials and tables together, but
unowned tables still require explicit scene reconstruction with this version.

These records contain controller metadata and scene contents. Keep the entire
state directory private; do not attach it to public bug reports.
