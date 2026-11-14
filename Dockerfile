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
# Local builds only (docker compose). The release skips this stage. The binary moves out and
# target/ goes in the same step, so this layer holds only the binary.
RUN AGENTOS_VERSION="${AGENTOS_VERSION}" cargo build --release --locked --package agentos-cli --bin agentos \
    && mv target/release/agentos /usr/local/bin/agentos \
    && rm -rf target

FROM debian:trixie-slim AS base
# git and bash back the agent's own git and shell tools inside its workspace.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3t64 git bash curl \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 10001 --user-group --home-dir /home/agentos --create-home \
        --shell /bin/bash agentos \
    && mkdir -p /workspace \
    && chown agentos:agentos /workspace

# `agentos worker` with the coding agents it hands tasks to (`--target worker`). opencode uses the
# model key the server already has; Claude Code needs ANTHROPIC_API_KEY or CLAUDE_CODE_OAUTH_TOKEN.
FROM base AS worker
RUN apt-get update \
    && apt-get install -y --no-install-recommends nodejs npm openssh-client \
    && rm -rf /var/lib/apt/lists/* \
    && npm install -g --omit=dev opencode-ai@1.19.5 @anthropic-ai/claude-code@2.1.322 \
    && npm cache clean --force
COPY deploy/worker/opencode.json /etc/agentos-worker/opencode.json
COPY deploy/worker/entrypoint.sh /usr/local/bin/agentos-worker-entrypoint
# The binary comes last in both images: it is new every release, so the apt and npm layers above
# stay cached. The release overrides `builder` with the binary its build job already compiled.
COPY --from=builder /usr/local/bin/agentos /usr/local/bin/agentos
ENV OPENCODE_CONFIG=/etc/agentos-worker/opencode.json \
    DISABLE_AUTOUPDATER=1
USER 10001:10001
WORKDIR /home/agentos
EXPOSE 4097
HEALTHCHECK --interval=30s --timeout=5s --start-period=120s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:4097/health"]
ENTRYPOINT ["agentos-worker-entrypoint"]

# `agentos serve`, the default target.
FROM base AS runtime
# Identity packages (SOUL.md + avatar), selected with `identity.package` in the config.
COPY identities /usr/share/agentos/identities
COPY --from=builder /usr/local/bin/agentos /usr/local/bin/agentos
USER 10001:10001
# The config file and every database (sessions, local memory) live in the workspace volume.
WORKDIR /workspace
EXPOSE 4096
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:4096/health/ready"]
ENTRYPOINT ["agentos"]
CMD ["serve", "--config", "/workspace/agentos.jsonc", "--host", "0.0.0.0", "--port", "4096", \
     "--acknowledge-remote-bind"]
