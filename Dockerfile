# syntax=docker/dockerfile:1
#
# Build stage: subtensor at SUBTENSOR_TAG, with this crate added as one workspace member, so
# the runtime compiles with the tag's own Cargo.lock, patches and Rust release.
# The base image only supplies rustup: the Rust release comes from the tag's rust-toolchain.toml.
FROM rust:1.89-bookworm@sha256:948f9b08a66e7fe01b03a98ef1c7568292e07ec2e4fe90d88c07bb14563c84ff AS build
ARG SUBTENSOR_TAG=v497
ARG SUBTENSOR_REPO=https://github.com/opentensor/subtensor.git
WORKDIR /src
RUN git clone --depth 1 --branch "$SUBTENSOR_TAG" "$SUBTENSOR_REPO" subtensor
COPY scripts/prepare-subtensor.sh /src/
COPY Cargo.toml /src/subtensor/dtaostats-native/
COPY src /src/subtensor/dtaostats-native/src
RUN sh /src/prepare-subtensor.sh /src/subtensor dtaostats-native
WORKDIR /src/subtensor
# The channel named in the tag's rust-toolchain.toml, minimal profile (no wasm target: the
# runtime is built natively). RUSTUP_TOOLCHAIN makes cargo use it without the file's extras.
# Cargo keeps every version in the tag's Cargo.lock and only adds this crate's few (the WebSocket
# client), which is why the build cannot use --locked.
RUN sed -n 's/^channel = "\([^"]*\)".*/\1/p' rust-toolchain.toml > /src/toolchain \
 && rustup toolchain install "$(cat /src/toolchain)" --profile minimal
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/subtensor/target,id=dtaostats-native-target-${SUBTENSOR_TAG} \
    RUSTUP_TOOLCHAIN="$(cat /src/toolchain)" SKIP_WASM_BUILD=1 \
    cargo build --release -p dtaostats-native \
 && cp target/release/dtaostats-native /usr/local/bin/

# Run stage: the one binary on Debian slim. It runs as the owner of /data, never as root.
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
COPY --from=build /usr/local/bin/dtaostats-native /usr/local/bin/
COPY scripts/docker-entrypoint.sh /usr/local/bin/
ENV OUTPUT_DIR=/data
ENTRYPOINT ["sh", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["dtaostats-native"]
# Healthy while dtaostats.json is less than 2 minutes old (a block is 12 s).
HEALTHCHECK --interval=30s --timeout=5s --start-period=120s \
  CMD ["dtaostats-native", "--health", "120"]
