# Multi-stage build of the mcp-filesystem binary into a minimal runtime
# image. Build context is the workspace root (one level up from this file).

# ----- builder -----------------------------------------------------------
FROM rust:1.93-bookworm AS builder

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY mcp-shell/Cargo.toml mcp-shell/Cargo.toml
COPY mcp-filesystem/Cargo.toml mcp-filesystem/Cargo.toml
# Stub both crates so the workspace parses, build deps for mcp-filesystem,
# then drop only mcp-filesystem's stub. Leave mcp-shell's stub in place so
# the workspace still resolves when the real mcp-filesystem src lands.
RUN mkdir -p mcp-shell/src mcp-filesystem/src \
    && echo 'fn main(){}' > mcp-shell/src/main.rs \
    && echo 'fn main(){}' > mcp-filesystem/src/main.rs \
    && cargo build --release -p mcp-filesystem \
    && rm -rf mcp-filesystem/src \
         target/release/deps/mcp_filesystem* target/release/mcp-filesystem

COPY mcp-filesystem/src ./mcp-filesystem/src
RUN cargo build --release -p mcp-filesystem \
    && strip target/release/mcp-filesystem

# ----- runtime -----------------------------------------------------------
FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/*

RUN useradd -m -u 1000 -s /bin/bash agent

COPY --from=builder /src/target/release/mcp-filesystem /usr/local/bin/mcp-filesystem

USER agent
WORKDIR /home/agent

EXPOSE 8000

# Default to a single allowed root at /data; override at runtime via
# command args or MCP_FS_ROOTS=path1:path2.
CMD ["/usr/local/bin/mcp-filesystem", "/data"]
