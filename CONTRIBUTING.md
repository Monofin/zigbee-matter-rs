# Contributing

Run the following from the repository root on Linux.

```sh
cargo fmt --all -- --check
scripts/check.sh
docker build -t zigbee-matter:check .
docker run --rm --network none zigbee-matter:check --version
```

`scripts/check.sh` runs what CI's test and dependency jobs run, including the tests and cargo-deny check of the vendored rs-matter crates at the pinned matter-bridge-rs revision. It needs cargo-deny (`cargo install --locked cargo-deny`). A crate can be yanked or gain an advisory with no change here, so run it before every push, not only after editing dependencies.

The Matter layer (endpoint model, cluster handlers and the vendored rs-matter node core and interaction model) lives in [matter-bridge-rs](https://github.com/Monofin/matter-bridge-rs), with its own tests. Change it there, then bump the revision in Cargo.toml after this repository's qualification suite passes on it.

For a device mapping, cite the source revision, identify the required interview evidence, specify Zigbee units and Matter units, and show the observed result with an independent controller. Include absent or invalid data, retries and restart semantics where they affect behaviour. A write needs device confirmation. A momentary action needs an event and an explicit replay policy. Use synthetic fixtures for shared tests. Keep private radio addresses, credential material, captures and fabric storage local.

Original contributions are licensed under MIT OR Apache-2.0. Retain the upstream notices for reused work and review new dependencies against deny.toml.
