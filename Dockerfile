# Two stages. "build" compiles the native binary in a pinned Rust image. "runtime" is a small
# Python image that holds the binary and the Python loop that drives it, and nothing else.
# Plain Dockerfile syntax only, so both the classic builder and BuildKit can build it.

FROM rust@sha256:948f9b08a66e7fe01b03a98ef1c7568292e07ec2e4fe90d88c07bb14563c84ff AS build
# SKIP_WASM_BUILD: the runtime crate would otherwise also compile its WebAssembly blob, which this
# binary does not use. Fixed paths for the cargo cache (/cargo) and the sources (/work) keep the
# binary byte-identical to one built outside Docker from the same sources with the same paths.
ENV SKIP_WASM_BUILD=1 CARGO_HOME=/cargo
WORKDIR /work

# Dependencies first, in their own layers, from the manifest, the lock file and a stub main.rs.
# A later change to src/ alone reuses these layers and needs no network.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs
# The only step that downloads: exactly the crate versions and git revisions that Cargo.lock
# names, for this machine's platform.
RUN cargo fetch --locked --target "$(rustc -vV | sed -n 's/^host: //p')"
# Parallel compile jobs; empty means cargo's default (one per CPU core). Declared after the
# download step, so a different value never repeats the download.
ARG CARGO_JOBS=
RUN cargo build --release --locked --offline ${CARGO_JOBS:+--jobs "$CARGO_JOBS"}

# The real sources. cargo decides what to rebuild from file times, and the copied files can be
# older than the stub build above, so main.rs is touched first.
COPY src/ src/
RUN touch src/main.rs && cargo build --release --locked --offline ${CARGO_JOBS:+--jobs "$CARGO_JOBS"}

# The build image is Debian 12 (glibc 2.36) and this one is Debian 13 (glibc 2.41): the runtime's
# C library is not older than the one the binary was linked against.
FROM python:3.12-slim@sha256:5e2bdb1b0d542d5039cffb8181c65930093949194a65c365dfb1b0fe13a4fa5b AS runtime
# A system user, not root. It owns /data, the only place the loop writes.
RUN useradd --system --no-create-home --user-group dtaostats && install -d -o dtaostats -g dtaostats /data
ENV OUT_DIR=/data BIN=/app/bin/dtaostats-native-s3 PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
WORKDIR /app
COPY --from=build /work/target/release/dtaostats-native-s3 bin/dtaostats-native-s3
COPY tools/verify/ tools/verify/
COPY tools/loop/ tools/loop/
USER dtaostats
ENTRYPOINT ["python3", "tools/loop/loop.py"]
