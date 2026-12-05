# Build: official Rust image, same toolchain as rust-toolchain.toml.
FROM rust:1.89-bookworm AS build
# Use the image's own toolchain ($RUST_VERSION, 1.89.x) rather than letting rustup fetch
# the "1.89" channel of rust-toolchain.toml again: no static.rust-lang.org at build time.
ENV RUSTUP_TOOLCHAIN=$RUST_VERSION
RUN apt-get update \
 && apt-get install -y --no-install-recommends clang libclang-dev protobuf-compiler \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# The subtensor release and safe-bigmath at their pinned commits, with the two small
# patches in patches/ (DESIGN.md, "Patched dependencies"); git is in the base image.
RUN scripts/vendor_patched.sh
# The runtime is linked natively; its wasm blob is not needed.
ENV SKIP_WASM_BUILD=1
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
 && cp target/release/dtaostats-native /usr/local/bin/

# Run: plain Debian; the binary needs nothing besides libc and CA certificates.
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/dtaostats-native /usr/local/bin/
# Compose runs the container as root or, with DTAOSTATS_UID set, as that user: the state
# cache volume, created from this directory, must be writable for any uid.
RUN mkdir -p /cache && chmod 1777 /cache
WORKDIR /work
ENTRYPOINT ["dtaostats-native"]
CMD ["--help"]
