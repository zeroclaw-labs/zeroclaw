#!/bin/sh
# Fail readiness after writing a long stderr prefix and a distinctive tail.
printf 'discarded-prefix' >&2
i=0
while [ $i -lt 5000 ]; do
  printf x >&2
  i=$((i + 1))
done
printf 'diagnostic-tail' >&2
exit 1
