# Pinned upstream adaptation

Source: https://github.com/project-chip/rs-matter/tree/caeeff5835ed31af12b36da3146ac55c751535c8/rs-matter-node-core

License: Apache-2.0; original headers and LICENSE retained.

Changes: standalone manifest expanded from upstream workspace metadata; other rs-matter packages remain pinned to that same revision. Added opt-in `max-group-endpoints-per-fabric-128` for Linux bridges. Upstream defaults are unchanged. Added full-capacity persistence qualification. This is a local package override, not a claim of an upstream release.

The standalone Cargo.lock pins the dependency graph used by the separately run
capacity qualification in CI. The application uses its root Cargo.lock.

The frontend opts into `strict-fabric-storage`. Fabric writes propagate storage
errors. A missing index cursor remains compatible with older stores, while an
unreadable cursor, unreadable fabric, or credential under the wrong index stops
startup. The bridge retains the stored material for repair or backup recovery.

The same opt-in policy applies to loading Basic Information settings and the
persisted clock/trusted time source on startup: absent keys are valid, but read
and decode errors propagate. Default upstream behavior is unchanged without the
feature. Only these active startup paths are affected; unrelated optional keys
are not preemptively rejected. The capacity test uses the production 32 KiB
scratch accessor and requires five stored and restored fabrics, avoiding a
vacuous comparison after an ignored small-buffer failure.
