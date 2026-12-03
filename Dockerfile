# Build with the official Rust image, at the toolchain subtensor pins
# (scripts/sync-subtensor.sh keeps the version below in step).
FROM rust:1.89-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked

# Run on plain Debian: the binary needs nothing but libc.
FROM debian:bookworm-slim
COPY --from=build /src/target/release/dtaostats-native /usr/local/bin/dtaostats-native
ENV OUT_DIR=/data
VOLUME /data
ENTRYPOINT ["dtaostats-native"]
CMD ["run"]
