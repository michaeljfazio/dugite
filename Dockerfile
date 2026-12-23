# ---- Build stage ----
# Keep the version equal to rust-toolchain.toml; xtask's toolchain_pin_coverage
# test enforces it. The digest is the multi-arch index of that tag.
FROM rust:1.97.0-bookworm@sha256:8fa55b2f3ddf97471ab6a767bfa3f37e6bad0986ba823e75fea57e2a2a5c3073 AS builder

# protobuf-compiler provides the protoc binary; libprotobuf-dev provides the
# well-known type .proto files (google/protobuf/*.proto) under /usr/include,
# which dugite-rpc's tonic-build codegen imports (e.g. field_mask.proto). The
# clean Debian base does not ship these like GitHub's Ubuntu runners do.
RUN apt-get update && apt-get install -y --no-install-recommends \
    libclang-dev clang pkg-config protobuf-compiler libprotobuf-dev && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /build

COPY . .

# The commit `--version` prints; the context has no .git directory.
ARG DUGITE_GIT_REV=""
ENV DUGITE_GIT_REV=$DUGITE_GIT_REV

RUN cargo build --release \
    --bin dugite-node \
    --bin dugite-cli \
    --bin dugite-config \
    --bin dugite-monitor

# ---- Prep stage: create dirs (distroless has no shell) ----
FROM debian:bookworm-slim AS prep

RUN mkdir -p /opt/dugite/db /opt/dugite/config /opt/dugite/ipc && \
    chown -R 65532:65532 /opt/dugite

COPY config/ /opt/dugite/config/

# ---- Runtime stage: distroless ----
FROM gcr.io/distroless/cc-debian12:nonroot

COPY --from=prep /opt/dugite /opt/dugite
COPY --from=builder /build/target/release/dugite-node /usr/local/bin/dugite-node
COPY --from=builder /build/target/release/dugite-cli /usr/local/bin/dugite-cli
COPY --from=builder /build/target/release/dugite-config /usr/local/bin/dugite-config
COPY --from=builder /build/target/release/dugite-monitor /usr/local/bin/dugite-monitor

WORKDIR /opt/dugite

EXPOSE 3001 12796

# A published port arrives at the container's address, not at its loopback. Not in
# CMD, which the arguments of `docker run` replace.
ENV DUGITE_METRICS_HOST=0.0.0.0

VOLUME ["/opt/dugite/db", "/opt/dugite/ipc"]

ENTRYPOINT ["dugite-node"]
CMD ["run", \
     "--config", "/opt/dugite/config/preview/config.json", \
     "--topology", "/opt/dugite/config/preview/topology.json", \
     "--database-path", "/opt/dugite/db", \
     "--socket-path", "/opt/dugite/ipc/node.sock", \
     "--host-addr", "0.0.0.0", \
     "--port", "3001"]
