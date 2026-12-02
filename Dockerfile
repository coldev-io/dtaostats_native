# Build: official Rust image, same toolchain as rust-toolchain.toml.
FROM rust:1.89-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends clang libclang-dev protobuf-compiler \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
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
# Compose runs the container as the host user (DTAOSTATS_UID): the state cache volume,
# created from this directory, must be writable for any uid.
RUN mkdir -p /cache && chmod 1777 /cache
WORKDIR /work
ENTRYPOINT ["dtaostats-native"]
CMD ["--help"]
