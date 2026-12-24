#!/bin/sh
# Fake agent-browser that answers --version, records its PID, then stalls.
if [ "$1" = --version ]; then
  exit 0
fi
printf '%s' "$$" > "$ZEROCLAW_BROWSER_TEST_PID"
exec /bin/sleep 60
