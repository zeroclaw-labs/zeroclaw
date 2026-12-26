#!/bin/sh
# Touch the marker path stored beside this filter, then copy stdin.
# Tests symlink to this checked-in script so they never write a fresh executable.
set -eu
marker_file="$(dirname "$0")/$(basename "$0").marker"
touch "$(cat "$marker_file")"
cat
