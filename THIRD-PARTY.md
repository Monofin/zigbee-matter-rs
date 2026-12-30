# Licensing and provenance

Original project code is available under MIT OR Apache-2.0. The Ember coordinator code and serial qualification fixture derive from Monofin/zigbee-bridge-rs. Its contributors retain their copyright. The runtime imports the Zigbee catalogue, device converters and ZCL codec from the upstream commit pinned in Cargo.toml. Its profile and generated-data licences also apply to those components. The third-party notices for the ZHA profiles, deCONZ descriptions, zigbee-herdsman-converters profiles, cie-rgb-converter and Silicon Labs generated ZCL tables accompany the project in notices/. [Upstream distribution notes](https://github.com/Monofin/zigbee-bridge-rs/blob/2756abcec6aa00ebf08bb1b579ade94ad6b977e4/THIRD-PARTY.md)

The Matter implementation is Project CHIP rs-matter, pinned in the frontend manifest, under Apache-2.0. The bench uses its published development attestation credentials. Household operational credentials are generated on the target. [rs-matter licence](https://github.com/project-chip/rs-matter/blob/caeeff5835ed31af12b36da3146ac55c751535c8/LICENSE)

The unmodified serialport dependency is MPL-2.0. Binary distributors must provide the required licence notice and a way to obtain the covered source corresponding to their build. Resolve its exact version from Cargo.lock. The independent controller qualification requires the Project CHIP Python SDK on the tester’s host.

The generated three-source redb database and physical interviews are deployment inputs. The public source distribution contains neither. Track all transitive notices and corresponding sources against the final lockfile before packaging a binary release.

## Firmware downloads

`--firmware` downloads over TLS with ureq, rustls and ring. webpki-roots carries
Mozilla's certificate authorities under
[CDLA-Permissive-2.0](https://cdla.dev/permissive-2-0/). `src/ikea-root.pem` is
IKEA's own certificate authority, as its firmware server presents it. The
Zigbee2MQTT and ZHA firmware indexes are read from their publishers when an
operator asks. No index or firmware image is part of this project.

## MPL-covered code in the locked build

The serial transport links the unmodified serialport crate. The Matter IDL parser uses nom-supreme 0.8.0, brownstone 3.0.0 and indent_write 2.2.0 as build dependencies. Their file-scoped MPL-2.0 licences are retained. The policy exceptions name these packages individually. [Mozilla Public License 2.0](https://mozilla.org/MPL/2.0/)

Retrieve the exact published source of a registry crate from `https://static.crates.io/crates/NAME/NAME-VERSION.crate`. The version and SHA-256 checksum for each source archive are recorded in Cargo.lock. Git dependencies use their locked commit. Local build-material and licence checks must precede a binary release.

The offline catalogue checker indexes a subset of standard Matter cluster, attribute, command and event identifiers from the V1.6.0.0 IDL used by the pinned rs-matter code generator. The index records the SHA-256 of that input. [Pinned rs-matter IDL](https://github.com/project-chip/rs-matter/blob/caeeff5835ed31af12b36da3146ac55c751535c8/rs-matter-codegen/src/idl/parser/controller-clusters-V1.6.0.0.matter)

## Adapted rs-matter Groups and Scenes Management handlers

The shared Matter crate's `crates/matter-bridge/src/groups_core.rs` and
`scenes_core.rs` ([`Monofin/matter-bridge-rs`](https://github.com/Monofin/matter-bridge-rs),
at the revision locked in Cargo.lock, built into this binary) derive from
Project CHIP Authors' Apache-2.0 implementation in
[`project-chip/rs-matter`](https://github.com/project-chip/rs-matter/tree/caeeff5835ed31af12b36da3146ac55c751535c8/rs-matter-dm/src/clusters)
at revision `caeeff5835ed31af12b36da3146ac55c751535c8`. Their original copyright
and Apache-2.0 notices remain in those files. Local adaptations return persistence
failures, stage or roll back mutations, isolate scene bookkeeping by endpoint,
and verify physically confirmed scene values before declaring a recall valid.
These adapted files remain Apache-2.0; they are not relicensed under MIT.

## Adapted rs-matter interaction model reporters

matter-bridge-rs `vendor/rs-matter-im`, patched in by Cargo.toml, is the Apache-2.0 package from the same pinned
`caeeff5835ed31af12b36da3146ac55c751535c8` rs-matter revision. Its original
copyright headers and licence are retained. The standalone manifest expands
upstream workspace metadata; changed attributes are tracked exactly instead of
in a fixed table that coarsens to wildcards, reports log their latency, and
subscription reports go out from several reporters, at
most one in flight per subscriber, so a slow subscriber does not delay the
others. See `vendor/rs-matter-im/UPSTREAM.md` in that repository. This adaptation remains
Apache-2.0.

## Adapted rs-matter node-core capacity

matter-bridge-rs `vendor/rs-matter-node-core`, patched in by Cargo.toml, is the Apache-2.0 package from the same pinned
`caeeff5835ed31af12b36da3146ac55c751535c8` rs-matter revision. Its original
copyright headers and licence are retained. The standalone manifest expands
upstream workspace metadata; a local opt-in feature allows 128 endpoints per
group, with full-capacity persistence tests. Other rs-matter packages remain
pinned upstream dependencies. See `vendor/rs-matter-node-core/UPSTREAM.md` in that repository.
This adaptation remains Apache-2.0.

`qualification/group_multicast_fixtures.py` uses the public group identifiers and
epoch-key test vectors from Project CHIP's Apache-2.0
[`TestGroupData.h`](https://github.com/project-chip/connectedhomeip/blob/master/src/lib/support/TestGroupData.h),
matching the native test controller's `InitGroupTestingData` helper. These are
public synthetic test keys, never deployment credentials.

## Extracted Zigbee protocol services

`crates/zigbee-services/src/time.rs` and `responses.rs` adapt the transport-free
Time server and response builders from `src/bridge/time.rs` and
`src/bridge/responses.rs` in Monofin/zigbee-bridge-rs revision
[`2756abcec6aa00ebf08bb1b579ade94ad6b977e4`](https://github.com/Monofin/zigbee-bridge-rs/tree/2756abcec6aa00ebf08bb1b579ade94ad6b977e4/src/bridge), under MIT OR Apache-2.0.
Original contributors retain their copyright. Local adaptations use an explicit
IANA timezone and reject oversized responses without silently dropping records.
Tuya wire codecs and reviewed family selectors remain imports from the existing
pinned `zigbee-devices` dependency; no MQTT transport is copied or linked.

The bundled IANA timezone data is supplied by the locked jiff-tzdb dependency.
Its upstream package includes the corresponding data provenance and licence;
retain that source alongside the other locked dependency sources for distribution.


The local OTA catalogue reader, approval store and block-transfer handler in
`crates/ember-coordinator/src/ota` and the wire dispatcher in
`crates/zigbee-services/src/ota.rs` adapt the MIT OR Apache-2.0 implementation in
[Monofin/zigbee-bridge-rs at the pinned revision](https://github.com/Monofin/zigbee-bridge-rs/tree/2756abcec6aa00ebf08bb1b579ade94ad6b977e4/src/ota).
The original contributors retain their copyright. Publisher firmware is supplied
by the operator under the publisher's terms.
