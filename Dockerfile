# dtaostats-native, built against the subtensor release named in
# subtensor.version and run on a slim Debian base.
ARG RUST_VERSION=1.89.0

FROM rust:${RUST_VERSION}-bookworm AS build
ARG RUST_VERSION
# subtensor's rust-toolchain.toml asks for extra components and a wasm target
# that a native build does not use: build with the image's own toolchain.
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION} \
    SKIP_WASM_BUILD=1 \
    CARGO_TERM_COLOR=never
# Parallel compile jobs, one per core by default. Each can take 1-3 GB, so
# lower it where memory is short:
#   docker compose build --build-arg CARGO_BUILD_JOBS=4
ARG CARGO_BUILD_JOBS
WORKDIR /build
COPY subtensor.version .
RUN rev="$(tr -d '[:space:]' < subtensor.version)" \
 && git init --quiet subtensor \
 && git -C subtensor fetch --quiet --depth 1 https://github.com/opentensor/subtensor.git "$rev" \
 && git -C subtensor checkout --quiet FETCH_HEAD
# The crate joins the checkout as support/dtaostats-native, which subtensor's
# workspace already includes: the subtensor sources stay unmodified.
COPY Cargo.toml subtensor/support/dtaostats-native/
COPY src subtensor/support/dtaostats-native/src
WORKDIR /build/subtensor
RUN cargo build --release -p dtaostats-native \
 && cp target/release/dtaostats-native /usr/local/bin/

FROM debian:bookworm-slim
# The tool runs as this unprivileged user when it can write /data, else as
# root (docker/entrypoint.sh), so a bind-mounted ./data works as it is.
RUN useradd --uid 1000 --create-home dtaostats && mkdir /data && chown dtaostats /data
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
COPY --from=build /usr/local/bin/dtaostats-native /usr/local/bin/

# Healthy while dtaostats.json keeps being refreshed (loop mode).
HEALTHCHECK --interval=60s --timeout=5s --start-period=15m \
    CMD ["sh", "-c", "find /data/dtaostats.json -mmin -15 | grep -q ."]

ENTRYPOINT ["entrypoint.sh", "dtaostats-native", "--out", "/data", "--plan", "/data/state-plan.json"]
