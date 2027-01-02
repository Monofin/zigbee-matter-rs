# Contributing

Run the following from the repository root on Linux.

```sh
scripts/check.sh
docker build -t zigbee-matter:check .
docker run --rm --network none zigbee-matter:check --version
```

`scripts/check.sh` runs what CI's test and dependency jobs run: cargo-deny, the Python qualification tests and the workspace tests. It needs cargo, git, Python 3.12 or later and cargo-deny (`cargo install --locked cargo-deny`). One test serves Matter on the interface of the IPv4 default route, which needs an IPv6 address. In a container, use a network with IPv6. A crate can be yanked or gain an advisory with no change here, so run it before every push, not only after editing dependencies.

The Matter side has two parts here. `crates/matter-api` defines what an endpoint is and what the device side is asked to do. `crates/weft-host` serves that on [Weft](https://github.com/Monofin/weft), which holds the clusters, the interaction model, sessions and commissioning, with its own tests. Change protocol behaviour in Weft, then update the revision of every `weft-*` dependency in `crates/weft-host/Cargo.toml` together, and `Cargo.lock`. `src/` still imports `weft-host` under its older name, `matter-frontend`.

For a device mapping, cite the source revision, identify the required interview evidence, specify Zigbee units and Matter units, and show the observed result with an independent controller. Include absent or invalid data, retries and restart semantics where they affect behaviour. A write needs device confirmation. A momentary action needs an event and an explicit replay policy. Use synthetic fixtures for shared tests. Keep private radio addresses, credential material, captures and fabric storage local.

Original contributions are licensed under MIT OR Apache-2.0. Retain the upstream notices for reused work and review new dependencies against deny.toml.
