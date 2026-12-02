# Build on the official Rust image, run on Debian slim. The subtensor release is
# the SUBTENSOR_TAG build argument (default: the SUBTENSOR_TAG file).
FROM rust:1.89-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential clang git pkg-config libssl-dev protobuf-compiler \
 && rm -rf /var/lib/apt/lists/*
# Use the image's toolchain; subtensor's rust-toolchain.toml names the same release.
ENV RUSTUP_TOOLCHAIN=1.89.0
WORKDIR /src
COPY . .
ARG SUBTENSOR_TAG
RUN scripts/build.sh

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/bin/dtaostats-native /usr/local/bin/dtaostats-native
WORKDIR /data
ENTRYPOINT ["dtaostats-native"]
CMD ["--follow", "--out", "/data", "--cache", "/cache/state.snap"]
