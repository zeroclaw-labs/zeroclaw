#!/bin/sh
# Ready helper used by task SSH tests. Writes a close marker beside the
# invoked path after stdin closes.
printf '{"ready":true,"state_dir":"/tmp"}\n'
cat >/dev/null
printf closed > "$(dirname "$0")/closed"
