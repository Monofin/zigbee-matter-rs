# syntax=docker/dockerfile:1
FROM rust:1.96.0-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY vendor vendor
COPY src src
COPY LICENSE-MIT LICENSE-APACHE THIRD-PARTY.md ./
COPY notices notices
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=cargo-target,target=/src/target \
    cargo build --release --locked \
    && mkdir -p /out && cp target/release/zigbee-matter /out/zigbee-matter

FROM debian:bookworm-slim AS runtime
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/zigbee-matter"]
CMD ["/state"]

FROM runtime AS bridge
COPY --from=build /src/notices /usr/share/doc/zigbee-matter/notices
COPY --from=build /src/LICENSE-MIT /src/LICENSE-APACHE /src/THIRD-PARTY.md /usr/share/doc/zigbee-matter/
COPY --from=build /out/zigbee-matter /usr/local/bin/zigbee-matter

# Package a separately built native/cross-compiled binary for qualification.
FROM runtime AS prebuilt
COPY notices /usr/share/doc/zigbee-matter/notices
COPY LICENSE-MIT LICENSE-APACHE THIRD-PARTY.md /usr/share/doc/zigbee-matter/
COPY zigbee-matter /usr/local/bin/zigbee-matter

FROM bridge AS default
