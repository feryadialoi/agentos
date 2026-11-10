# syntax=docker/dockerfile:1

# `agentos serve` for a server. Build and runtime stay on the same Debian release, so the
# OpenSSL the binary links against is the one the runtime ships.

FROM rust:1-slim-trixie AS chef
RUN apt-get update \
    && apt-get install -y --no-install-recommends g++ pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
RUN cargo install cargo-chef --version 0.1.78 --locked
ENV CARGO_PROFILE_RELEASE_STRIP=symbols
WORKDIR /app

# Reduces the workspace to its manifests, so source edits keep the dependency layer cached.
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS dependencies
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --locked --package agentos-cli --bin agentos --recipe-path recipe.json

FROM dependencies AS builder
# CI passes the release version so `agentos --version` names it.
ARG AGENTOS_VERSION
COPY . .
RUN AGENTOS_VERSION="${AGENTOS_VERSION}" cargo build --release --locked --package agentos-cli --bin agentos

FROM debian:trixie-slim AS runtime
# git and bash back the agent's own git and shell tools inside its workspace.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3t64 git bash curl \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 10001 --user-group --home-dir /home/agentos --create-home \
        --shell /bin/bash agentos \
    && mkdir -p /workspace \
    && chown agentos:agentos /workspace
COPY --from=builder /app/target/release/agentos /usr/local/bin/agentos
# Identity packages (SOUL.md + avatar), selected with `identity.package` in the config.
COPY identities /usr/share/agentos/identities
USER 10001:10001
# The config file and every database (sessions, local memory) live in the workspace volume.
WORKDIR /workspace
EXPOSE 4096
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:4096/health/ready"]
ENTRYPOINT ["agentos"]
CMD ["serve", "--config", "/workspace/agentos.jsonc", "--host", "0.0.0.0", "--port", "4096", \
     "--acknowledge-remote-bind"]
