#!/bin/sh
printf '%s\n' "$@" >> "$0.calls"
printf '%s\n' synthetic-op-token
