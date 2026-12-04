# Build inside a subtensor checkout at SUBTENSOR_REF (see build.sh), then ship the binary.
FROM rust:1.89-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends clang libclang-dev protobuf-compiler cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY SUBTENSOR_REF build.sh ./
COPY native ./native
ARG SUBTENSOR_REF_OVERRIDE=
# Use the image's toolchain (subtensor's channel) rather than letting rustup fetch the
# extra components listed in subtensor's rust-toolchain.toml.
RUN SUBTENSOR_REF=${SUBTENSOR_REF_OVERRIDE:-$(cat SUBTENSOR_REF)} \
    RUSTUP_TOOLCHAIN=$(rustup default | cut -d' ' -f1) ./build.sh \
    && cp build/subtensor/target/release/dtaostats-native /usr/local/bin/

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 1000 dtaostats && mkdir /data && chown dtaostats /data
COPY --from=build /usr/local/bin/dtaostats-native /usr/local/bin/
USER dtaostats
ENV DTAOSTATS_OUT=/data
ENTRYPOINT ["dtaostats-native"]
CMD ["run"]
