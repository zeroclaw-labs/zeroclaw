#!/bin/sh
printf '%s\n' "$*" >> "$ZC_FAKE_LOG"
if IFS= read -r ignored; then
  stdin_state='data'
else
  stdin_state='eof'
fi
printf '%s:%s\n' "$1" "$stdin_state" >> "$ZC_STDIN_STATE"
case "$1" in
  version)
    if [ "${ZC_VERSION_SLEEP:-0}" = "1" ]; then
      printf '%s' "$$" > "$ZC_CHILD_PID"
      exec sleep 30
    fi
    exit "${ZC_VERSION_EXIT:-0}"
    ;;
  compile)
    printf '%s' "$4" > "$ZC_SKETCH_PATH"
    if [ "${ZC_COMPILE_SLEEP:-0}" = "1" ]; then
      printf '%s' "$$" > "$ZC_CHILD_PID"
      exec sleep 30
    fi
    printf '%s' "compile error" >&2
    exit "${ZC_COMPILE_EXIT:-0}"
    ;;
  upload)
    if [ "${ZC_UPLOAD_SLEEP:-0}" = "1" ]; then
      printf '%s' "$$" > "$ZC_CHILD_PID"
      exec sleep 30
    fi
    printf '%s' "upload error" >&2
    exit "${ZC_UPLOAD_EXIT:-0}"
    ;;
esac
exit 2
