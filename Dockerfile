# dtaostats-native, built against the subtensor release in SUBTENSOR_TAG.
#
# Stage 1 builds the program as a member of the subtensor workspace at that tag (see
# scripts/build.sh), with subtensor's own Rust version; stage 2 is a slim image with
# the binary only.

FROM rust:1.89-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends clang protobuf-compiler \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY SUBTENSOR_TAG ./
RUN git clone --depth 1 --branch "$(cat SUBTENSOR_TAG)" https://github.com/opentensor/subtensor.git /subtensor
# the image's Rust (1.89) is the one subtensor pins; its toolchain file would also fetch the
# WebAssembly target, which a native build does not need
RUN rm /subtensor/rust-toolchain.toml \
 && sed -i 's/^members = \[/members = [\n\t"dtaostats-native",/' /subtensor/Cargo.toml
COPY Cargo.toml /subtensor/dtaostats-native/
COPY src /subtensor/dtaostats-native/src
WORKDIR /subtensor
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/usr/local/cargo/git \
    SKIP_WASM_BUILD=1 cargo build --release -p dtaostats-native \
 && cp target/release/dtaostats-native /usr/local/bin/

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/dtaostats-native /usr/local/bin/dtaostats-native
ENV DTAOSTATS_OUT=/data
HEALTHCHECK --interval=60s --timeout=5s --start-period=120s --retries=3 CMD ["dtaostats-native", "health"]
ENTRYPOINT ["dtaostats-native"]
CMD ["run"]
