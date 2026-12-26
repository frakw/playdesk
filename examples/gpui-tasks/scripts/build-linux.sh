#!/usr/bin/env bash
# Build the app, then run check.sh against it on a virtual screen. Works by hand, in CI, and as
# the hub's `linux` target. Needs: xvfb dbus-x11 at-spi2-core imagemagick, and playdesk on PATH
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release
app="${CARGO_TARGET_DIR:-target}/release/tasks"

export DISPLAY=:98 LIBGL_ALWAYS_SOFTWARE=1 app
Xvfb :98 -screen 0 1280x720x24 -nolisten tcp 2> /dev/null &
screen=$!
trap 'kill $screen' EXIT
sleep 1

dbus-run-session -- bash -euo pipefail -c '
  trap "kill \$(jobs -p) 2> /dev/null" EXIT
  /usr/libexec/at-spi-bus-launcher --launch-immediately &> /dev/null &
  playdesk host &> /dev/null &
  for _ in {1..50}; do playdesk windows &> /dev/null && break; sleep 0.2; done
  "$app" &
  ./check.sh
  playdesk shot --window Tasks --out /tmp/tasks.png
'

# Give the result to the hub, if it started this
if [ -n "${HUB_JOB_ID:-}" ]; then
  send() {
    curl -fsS -o /dev/null -H "Authorization: Bearer $HUB_TOKEN" --data-binary "@$1" \
      "http://127.0.0.1:$HUB_PORT/api/worker/jobs/$HUB_JOB_ID/artifact?name=$(basename "$1")&kind=$2"
  }
  send "$app" artifact
  send /tmp/tasks.png screenshot
fi
