#!/usr/bin/env bash
# End-to-end Linux AT-SPI test: boots Xvfb + D-Bus + AT-SPI + a real GTK3 window,
# starts `playdesk host`, inspects the tree, invokes the button, and verifies the UI state changed.
set -euo pipefail

PLAYDESK="${1:-./target/debug/playdesk}"
if [ ! -x "$PLAYDESK" ]; then
  echo "error: playdesk binary not found at $PLAYDESK" >&2
  exit 1
fi

export DISPLAY="${DISPLAY:-:99}"
export NO_AT_BRIDGE=0
export GTK_MODULES=gail:atk-bridge

Xvfb "$DISPLAY" -screen 0 1024x768x24 -nolisten tcp >/tmp/playdesk-xvfb.log 2>&1 &
XVFB_PID=$!

cleanup() {
  for p in "${HOST_PID:-}" "${APP_PID:-}" "${ATSPI_PID:-}" "${DBUS_SESSION_BUS_PID:-}" "${XVFB_PID:-}"; do
    [ -n "$p" ] && kill "$p" 2>/dev/null || true
  done
}
trap cleanup EXIT

sleep 0.8
eval "$(dbus-launch --sh-syntax)"
export DBUS_SESSION_BUS_ADDRESS

ATSPI_BIN=""
for cand in /usr/libexec/at-spi-bus-launcher /usr/lib/at-spi2-core/at-spi-bus-launcher; do
  if [ -x "$cand" ]; then
    ATSPI_BIN="$cand"
    break
  fi
done
if [ -n "$ATSPI_BIN" ]; then
  "$ATSPI_BIN" --launch-immediately >/tmp/playdesk-atspi.log 2>&1 &
  ATSPI_PID=$!
  sleep 0.8
fi

python3 - <<'PY' >/tmp/playdesk-gtk.log 2>&1 &
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk

win = Gtk.Window(title="Playdesk E2E Demo")
win.set_default_size(320, 160)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
label = Gtk.Label(label="Status: idle")
btn = Gtk.Button(label="Trigger Action")
def on_click(_w):
    label.set_text("Status: clicked!")
btn.connect("clicked", on_click)
box.pack_start(label, True, True, 0)
box.pack_start(btn, True, True, 0)
win.add(box)
win.connect("destroy", Gtk.main_quit)
win.show_all()
Gtk.main()
PY
APP_PID=$!

# Start playdesk host in the same desktop session
"$PLAYDESK" host >/tmp/playdesk-host.log 2>&1 &
HOST_PID=$!

# Wait for window to register on AT-SPI
TREE_BEFORE=""
for _ in $(seq 1 30); do
  if TREE_BEFORE=$("$PLAYDESK" tree --window "Playdesk E2E Demo" 2>/dev/null) && echo "$TREE_BEFORE" | grep -q "Trigger Action"; then
    break
  fi
  sleep 0.3
done

echo "== Tree before invoke:"
echo "$TREE_BEFORE"
echo "$TREE_BEFORE" | grep -q "Status: idle" || { echo "FAIL: initial label not found"; exit 1; }

BTN_ID=$(echo "$TREE_BEFORE" | sed -n 's/^\[\([0-9][0-9]*\)\].*Trigger Action.*/\1/p' | head -n1)
if [ -z "$BTN_ID" ]; then
  echo "FAIL: could not extract button id from tree output"
  exit 1
fi
echo "== Invoking button #$BTN_ID"
"$PLAYDESK" invoke "$BTN_ID"

TREE_AFTER=""
for _ in $(seq 1 15); do
  TREE_AFTER=$("$PLAYDESK" tree --window "Playdesk E2E Demo")
  if echo "$TREE_AFTER" | grep -q "Status: clicked!"; then
    break
  fi
  sleep 0.2
done

echo "== Tree after invoke:"
echo "$TREE_AFTER"
echo "$TREE_AFTER" | grep -q "Status: clicked!" || { echo "FAIL: label did not update after invoke"; exit 1; }
echo "PASS: Linux AT-SPI E2E verified (tree -> invoke #$BTN_ID -> Status: clicked!)"
