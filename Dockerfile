# Two stages: build against the pinned subtensor release, run one static-ish binary.
FROM rust:1.89-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
      clang libclang-dev protobuf-compiler cmake pkg-config libssl-dev git ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml SUBTENSOR_TAG rust-toolchain.toml ./
COPY scripts scripts
COPY src src
COPY tests tests
ARG SUBTENSOR_TAG=
ENV CARGO_TARGET_DIR=/target
# Fetches opentensor/subtensor at the tag in ./SUBTENSOR_TAG (commit checked), builds twice
# (second time with the runtime's metadata hash compiled in, as subtensor's release does).
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/target \
    SUBTENSOR_TAG="${SUBTENSOR_TAG}" ./scripts/build.sh \
    && cp /target/release/dtaostats-native /usr/local/bin/dtaostats-native

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/dtaostats-native /usr/local/bin/dtaostats-native
ENV OUT_DIR=/data NODE_URL=ws://host.docker.internal:9944
VOLUME /data
HEALTHCHECK --interval=30s --timeout=5s --start-period=10m CMD ["dtaostats-native", "health", "180"]
ENTRYPOINT ["dtaostats-native"]
CMD ["follow"]
