# Multi-stage build of the mcp-shell binary plus a small runtime image
# with the dev tools the agent is likely to want available.
#
# Build context is the workspace root (one level up from this file).

# ----- builder -----------------------------------------------------------
FROM rust:1.93-bookworm AS builder

WORKDIR /src

# Cache deps separately from source. Workspace layout: copy manifests
# first, build a stub for each crate, then drop the stubs in.
COPY Cargo.toml Cargo.lock ./
COPY mcp-shell/Cargo.toml mcp-shell/Cargo.toml
COPY mcp-filesystem/Cargo.toml mcp-filesystem/Cargo.toml
# Stub both crates so the workspace parses, build deps for mcp-shell,
# then drop only mcp-shell's stub. Leave mcp-filesystem's stub in place
# so the workspace still resolves when the real mcp-shell src lands.
RUN mkdir -p mcp-shell/src mcp-filesystem/src \
    && echo 'fn main(){}' > mcp-shell/src/main.rs \
    && echo 'fn main(){}' > mcp-filesystem/src/main.rs \
    && cargo build --release -p mcp-shell \
    && rm -rf mcp-shell/src \
         target/release/deps/mcp_shell* target/release/mcp-shell

COPY mcp-shell/src ./mcp-shell/src
RUN cargo build --release -p mcp-shell \
    && strip target/release/mcp-shell

# ----- runtime -----------------------------------------------------------
FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

# Common toolkit baked in so the agent doesn't have to install
# anything for the typical case: scripting (python+pip, node,
# build-essential), archive extraction (unzip / 7z / zstd / xz),
# binary inspection (file, binutils=strings/objdump/nm), fast fs
# traversal (ripgrep, fd-find, tree), and sudo for the occasional
# `apt-get install <missing-package>` from inside the running pod.
# Pair with allowPrivilegeEscalation=true and readOnlyRootFilesystem
# =false in the Deployment for sudo to actually work — see manifest.
#
# Apt sources stay on HTTP at build time (image build host has
# unrestricted egress; HTTPS would require ca-certificates already
# installed, which is what this RUN is installing). We flip to HTTPS
# at the end so runtime apt-get from inside the pod works against
# the mcp namespace's port-443-only NetworkPolicy.
RUN apt-get update && apt-get install -y --no-install-recommends \
        bash git curl wget jq ca-certificates procps less \
        build-essential nodejs npm \
        python3 python3-pip python3-venv \
        unzip p7zip-full zstd xz-utils \
        file binutils \
        ripgrep fd-find tree \
        sudo \
    && rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/* \
    && if [ -f /etc/apt/sources.list ]; then \
           sed -i 's|http://deb.debian.org|https://deb.debian.org|g; s|http://security.debian.org|https://security.debian.org|g' /etc/apt/sources.list; \
       fi \
    && if [ -f /etc/apt/sources.list.d/debian.sources ]; then \
           sed -i 's|http://deb.debian.org|https://deb.debian.org|g; s|http://security.debian.org|https://security.debian.org|g' /etc/apt/sources.list.d/debian.sources; \
       fi \
    # Disable apt's internal `_apt` user sandbox. It needs CAP_CHOWN to
    # chown download dirs to _apt:root, and we deliberately don't grant
    # that capability. The container is already sandboxed; an in-apt
    # user-separation step doesn't add meaningful isolation beyond what
    # the pod's securityContext + NetworkPolicy already give us.
    && echo 'APT::Sandbox::User "root";' > /etc/apt/apt.conf.d/no-sandbox

RUN useradd -m -u 1000 -s /bin/bash agent \
    && mkdir -p /workspace \
    && chown agent:agent /workspace \
    && echo "agent ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/90-agent-nopasswd \
    && chmod 0440 /etc/sudoers.d/90-agent-nopasswd

COPY --from=builder /src/target/release/mcp-shell /usr/local/bin/mcp-shell

# PEP 668 (Debian) marks the system Python as externally-managed so
# `pip install` refuses to write to /usr/lib/python3.*/dist-packages.
# This container is single-purpose and the agent will likely just want
# `pip install foo` to work. The flag tells pip to ignore the marker;
# `pip install --user foo` lands in $HOME/.local (ephemeral, ok), and
# bare `pip install foo` lands in /usr (writable now, persists for the
# pod lifetime). For persistent installs the agent should use a venv
# under /workspace.
ENV PIP_BREAK_SYSTEM_PACKAGES=1

USER agent
WORKDIR /workspace

EXPOSE 8000

CMD ["/usr/local/bin/mcp-shell"]
