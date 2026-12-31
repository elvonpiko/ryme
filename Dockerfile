# The desktop client is not in this image. The release build publishes
# linux/amd64, linux/arm64, and linux/arm/v7 from this file.
FROM rust:bookworm AS build
WORKDIR /src

# Cache third-party crates separately from Ryme source so code-only changes
# reuse compiled dependencies (notably ring and quinn under QEMU arm64/arm/v7).
COPY Cargo.toml Cargo.lock ./
COPY crates/ryme-proto/Cargo.toml crates/ryme-proto/Cargo.toml
COPY crates/ryme-server/Cargo.toml crates/ryme-server/Cargo.toml
COPY crates/opusic-sys/Cargo.toml crates/opusic-sys/Cargo.toml
RUN mkdir -p src crates/ryme-proto/src crates/ryme-server/src crates/opusic-sys/src \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf 'fn main() {}\n' > build.rs \
    && printf 'fn main() {}\n' > crates/ryme-server/src/main.rs \
    && touch crates/ryme-proto/src/lib.rs crates/ryme-server/src/lib.rs crates/opusic-sys/src/lib.rs \
    && cargo build -p ryme-server --release --locked \
    && rm -rf target/release/.fingerprint/ryme* \
              target/release/deps/ryme* \
              target/release/deps/libryme* \
              target/release/ryme-server*

# Build the real workspace server crates.
COPY crates/ryme-proto crates/ryme-proto
COPY crates/ryme-server crates/ryme-server
RUN cargo build -p ryme-server --release --locked

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source=https://github.com/elvonpiko/ryme
LABEL org.opencontainers.image.description="Ryme server. Friends use the desktop client."
RUN useradd \
      --uid 1542 \
      --user-group \
      --home-dir /var/lib/ryme \
      --create-home \
      --shell /usr/sbin/nologin \
      ryme
COPY --from=build /src/target/release/ryme-server /usr/local/bin/ryme-server
COPY docker/entrypoint.sh /usr/local/bin/ryme-entrypoint
RUN chmod 0755 /usr/local/bin/ryme-server /usr/local/bin/ryme-entrypoint
# RYME_WORKERS is intentionally unset so ryme-server auto-detects a safe worker
# count for the host (for example, on a Raspberry Pi Zero 2W). Set RYME_WORKERS
# to a positive integer to pin it.
ENV RYME_DATA=/var/lib/ryme \
    RYME_BIND=0.0.0.0:1542
EXPOSE 1542/udp
EXPOSE 1542/tcp
VOLUME ["/var/lib/ryme"]
STOPSIGNAL SIGTERM
# No USER directive here so ryme-entrypoint can chown root-owned host bind
# mounts to UID/GID 1542 before dropping all capabilities via setpriv and
# exec'ing ryme-server as ryme. Pre-chowned volumes may pass --user 1542:1542.
# Queries the running server's loopback admin socket without curl or wget.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/ryme-server", "--status"]
ENTRYPOINT ["/usr/local/bin/ryme-entrypoint"]
