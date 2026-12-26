#!/bin/sh
# Touch the marker path stored beside this executable, then fail.
set -eu
marker_file="$(dirname "$0")/$(basename "$0").marker"
touch "$(cat "$marker_file")"
exit 1
