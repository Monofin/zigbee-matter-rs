# Contributing

Run the following from the repository root on Linux.

```sh
cargo fmt --all -- --check
cargo test --locked --workspace --all-targets
cargo test --locked --manifest-path vendor/rs-matter-node-core/Cargo.toml \
  --features strict-fabric-storage,groups,max-group-endpoints-per-fabric-128,max-groups-per-fabric-32,max-group-keys-per-fabric-5 \
  --lib
cargo deny --workspace --locked --all-features check
cargo deny --manifest-path vendor/rs-matter-node-core/Cargo.toml --config deny.toml \
  --locked --features strict-fabric-storage,groups,max-group-endpoints-per-fabric-128,max-groups-per-fabric-32,max-group-keys-per-fabric-5 check
docker build -t zigbee-matter:check .
docker run --rm --network none zigbee-matter:check --version
```

For a device mapping, cite the source revision, identify the required interview evidence, specify Zigbee units and Matter units, and show the observed result with an independent controller. Include absent or invalid data, retries and restart semantics where they affect behaviour. A write needs device confirmation. A momentary action needs an event and an explicit replay policy. Use synthetic fixtures for shared tests. Keep private radio addresses, credential material, captures and fabric storage local.

Original contributions are licensed under MIT OR Apache-2.0. Retain the upstream notices for reused work and review new dependencies against deny.toml.
