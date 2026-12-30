#!/bin/sh
# Record that a platform service tool was invoked.
printf called >> "$ZEROCLAW_SERVICE_GUARD_LOG"
exit 0
