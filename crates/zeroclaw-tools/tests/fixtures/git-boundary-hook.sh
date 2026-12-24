#!/bin/sh
# Record the Git boundary environment for the replacing-boundary regression.
printf '%s|%s|%s|%s' "$GIT_TERMINAL_PROMPT" "$GIT_PAGER" "${GIT_CONFIG_GLOBAL-unset}" "$PWD" > "$ZEROCLAW_GIT_BOUNDARY_MARKER"
