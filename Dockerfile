# syntax=docker/dockerfile:1
# Multi-stage: musl static binary -> distroless nonroot.
# Build per platform (buildx + QEMU in CI, or native runners); the
# builder compiles natively for the target platform so ring and the
# bundled SQLite C code link against musl without cross toolchains.
FROM rust:1.100.1-alpine AS builder
RUN apk add --no-cache build-base musl-dev perl
WORKDIR /src
COPY . .
# Cache mounts keep rebuilds fast; --locked keeps the exact lockfile.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release --package tvs-mobile \
 && cp target/release/tvs-mobile /tvs-mobile
# Pre-create /data owned by the distroless nonroot uid/gid (65532):
# a named volume mounted over it inherits this ownership, otherwise
# Docker creates the mountpoint root-owned and SQLite cannot write.
RUN mkdir -p /data

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /tvs-mobile /usr/local/bin/tvs-mobile
COPY --from=builder --chown=65532:65532 /data /data
# Data (SQLite) lives in /data; config is mounted at /config.toml.
# Run read-only with a tmpfs /tmp, e.g.:
#   docker run --read-only --tmpfs /tmp -v tvs-data:/data \
#     -v ./config.toml:/config.toml:ro \
#     -p 127.0.0.1:8911:8911 -p 127.0.0.1:8912:8912 <image>
# In the container, bind public_addr/admin_addr to 0.0.0.0, set
# data_dir = "/data" in the config (do not rely on the default
# ./data resolving via the working directory), and publish on host
# loopback only; EXPOSE below does not publish anything.
WORKDIR /
VOLUME ["/data"]
EXPOSE 8911 8912
USER nonroot:nonroot
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/tvs-mobile", "healthcheck", "--config", "/config.toml"]
ENTRYPOINT ["/usr/local/bin/tvs-mobile"]
CMD ["serve", "--config", "/config.toml"]
