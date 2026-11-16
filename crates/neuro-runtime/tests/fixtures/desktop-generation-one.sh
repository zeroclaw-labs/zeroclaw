#!/bin/sh
printf 'stable-generation-one:%s\n' "$NEURO_DESKTOP_SUPERVISED"
: > "$NEURO_DESKTOP_RESTART_MARKER"
mv "$(dirname "$0")/desktop-child.next" "$0"
exit 75
