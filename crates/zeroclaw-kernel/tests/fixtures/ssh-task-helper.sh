#!/bin/sh
# Capture the forwarded SSH agent socket, emit the task-helper ready line,
# then wait for stdin close. Checked in with the executable bit so tests
# can symlink to it rather than writing a fresh executable.
printf '%s' "$SSH_AUTH_SOCK" > "$ZEROCLAW_TEST_NONSTREAMED_SSH_CAPTURE"
printf '{"ready":true,"state_dir":"/tmp"}\n'
cat >/dev/null
