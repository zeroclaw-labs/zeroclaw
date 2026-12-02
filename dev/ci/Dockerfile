# syntax=docker/dockerfile:1.7

FROM rust:1.100.0-slim@sha256:e9d95b74296f7126a83ae3d041aeaba1ff4c478f13abc5cc034fcf7c131c3d4a

# Tools the checks need that the slim base does not ship:
# - g++: inkjet (zerocode's syntax highlighter) compiles its tree-sitter
#   grammars as C++; the base has cc but no C++ compiler.
# - ripgrep: provider dispatch gate in scripts/ci/rust_quality_gate.sh.
# - procps: tests shell out to kill/ps/pgrep.
# - python3, jq: release-workflow architecture tests run the release scripts.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    git \
    pkg-config \
    libssl-dev \
    curl \
    g++ \
    ripgrep \
    procps \
    python3 \
    jq \
    && rm -rf /var/lib/apt/lists/*

RUN rustup toolchain install 1.100.0 --profile minimal --component rustfmt --component clippy
RUN rustup default 1.100.0

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo install --locked cargo-audit --version 0.22.1 && \
    cargo install --locked cargo-deny --version 0.18.5

WORKDIR /workspace

CMD ["bash"]
