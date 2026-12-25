#!/usr/bin/env bash
set -euo pipefail

# Generate fresh host keys for this container on first start; restarts reuse them.
ssh-keygen -A

if [ -n "${ORCA_SSH_PUBLIC_KEY:-}" ]; then
  install -d -m 0700 -o agent -g agent /home/agent/.ssh
  printf '%s\n' "$ORCA_SSH_PUBLIC_KEY" > /home/agent/.ssh/authorized_keys
  chown agent:agent /home/agent/.ssh/authorized_keys
  chmod 0600 /home/agent/.ssh/authorized_keys
fi

install -d -m 0755 /run/sshd
exec /usr/sbin/sshd -D -e
