#!/bin/sh
# Record that this shim ran and echo each argument it received.
echo SHIM_RAN
for a in "$@"; do
  echo "arg:$a"
done
