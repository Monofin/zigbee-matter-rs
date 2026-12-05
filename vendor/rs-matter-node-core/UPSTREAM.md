# Pinned upstream adaptation

Source: https://github.com/project-chip/rs-matter/tree/caeeff5835ed31af12b36da3146ac55c751535c8/rs-matter-node-core

License: Apache-2.0; original headers and LICENSE retained.

Changes: standalone manifest expanded from upstream workspace metadata; other rs-matter packages remain pinned to that same revision. Added opt-in `max-group-endpoints-per-fabric-128` for Linux bridges. Upstream defaults are unchanged. Added full-capacity persistence qualification. This is a local package override, not a claim of an upstream release.

The standalone Cargo.lock pins the dependency graph used by the separately run
capacity qualification in CI. The application uses its root Cargo.lock.
