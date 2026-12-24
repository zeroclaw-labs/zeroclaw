#!/bin/sh
# Record each Docker argument on its own line. Checked in with the
# executable bit so tests can symlink to it rather than writing a fresh
# executable.
for arg in "$@"; do
  printf '%s\n' "$arg"
done
