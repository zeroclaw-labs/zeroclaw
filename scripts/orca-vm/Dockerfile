# Base image for local Docker-over-SSH per-workspace environments.
# Keep the base image and Node image pins aligned with Dockerfile.debian.
FROM node:24-bookworm-slim@sha256:873f586f3794f52281bd039bf02c048a0be08fde619338f9941bad1eb6b34530 AS node
FROM rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86

COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules

RUN ln -s /usr/local/lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -s /usr/local/lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        g++ \
        gh \
        git \
        jq \
        openssh-server \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN npm install --global --no-audit --no-fund @openai/codex \
    && useradd --create-home --shell /bin/bash agent \
    && install -d -o agent -g agent -m 0700 /home/agent/.ssh \
    && install -d -m 0755 /run/sshd \
    && rm -f /etc/ssh/ssh_host_* \
    && printf '%s\n' \
        'PubkeyAuthentication yes' \
        'PasswordAuthentication no' \
        'PermitRootLogin no' \
        'AllowUsers agent' \
        'PrintMotd no' \
        'UsePAM no' \
        > /etc/ssh/sshd_config.d/orca.conf

COPY docker-ssh-entrypoint.sh /usr/local/bin/orca-docker-ssh-entrypoint
RUN chmod 0755 /usr/local/bin/orca-docker-ssh-entrypoint

ENV LANG=C.UTF-8
EXPOSE 22
ENTRYPOINT ["/usr/local/bin/orca-docker-ssh-entrypoint"]
