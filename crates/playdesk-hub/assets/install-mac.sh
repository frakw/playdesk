#!/usr/bin/env bash
# playdesk-hub macOS Worker one-command installer and launcher
set -euo pipefail

HUB_URL="__HUB_URL__"
HUB_TOKEN="__HUB_TOKEN__"
WORKER_NAME="${WORKER_NAME:-Mac Worker}"
INSTALL_DIR="$HOME/.local/share/playdesk-mac-worker"
CONF_DIR="$HOME/.config/playdesk-mac-worker"
PLIST="$HOME/Library/LaunchAgents/io.github.frakw.playdesk-mac-worker.plist"

mkdir -p "$INSTALL_DIR" "$CONF_DIR"
chmod 700 "$CONF_DIR"

echo "==> 1. Downloading mac-worker.py..."
curl -fsSL -H "Authorization: Bearer $HUB_TOKEN" "$HUB_URL/setup/mac-worker.py" -o "$INSTALL_DIR/mac-worker.py"
chmod 755 "$INSTALL_DIR/mac-worker.py"

if [ ! -f "$CONF_DIR/env" ]; then
  cat > "$CONF_DIR/env" <<'EOF'
# Optional signing and custom script paths for macOS / iOS builds:
# MACOS_SIGN_IDENTITY=-
# APPLE_TEAM_ID=XXXXXXXXXX
# IOS_SIGN_IDENTITY=
# IOS_MOBILEPROVISION=
# PLAYDESK_MACOS_SCRIPT=scripts/macos.sh
# PLAYDESK_IOS_SIM_SCRIPT=scripts/ios-sim.sh
# PLAYDESK_IOS_IPA_SCRIPT=scripts/ios-ipa.sh
EOF
  chmod 600 "$CONF_DIR/env"
fi

if [ "${1:-}" = "--daemon" ] || [ "${INSTALL_DAEMON:-0}" = "1" ]; then
  echo "==> 2. Installing macOS LaunchAgent (auto-connects on login & sleep/wake)..."
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>io.github.frakw.playdesk-mac-worker</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/bin/python3</string>
    <string>$INSTALL_DIR/mac-worker.py</string>
    <string>--hub</string><string>$HUB_URL</string>
    <string>--token</string><string>$HUB_TOKEN</string>
    <string>--name</string><string>$WORKER_NAME</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$INSTALL_DIR/worker.log</string>
  <key>StandardErrorPath</key><string>$INSTALL_DIR/worker.log</string>
</dict>
</plist>
EOF
  launchctl unload "$PLIST" 2>/dev/null || true
  launchctl load -w "$PLIST"
  echo "Background worker installed! Logs: $INSTALL_DIR/worker.log"
  echo "To stop: launchctl unload $PLIST"
  echo "Dashboard: $HUB_URL"
else
  echo "==> 2. Starting foreground worker (Ctrl+C to stop; pass --daemon for background service)..."
  exec /usr/bin/python3 "$INSTALL_DIR/mac-worker.py" --hub "$HUB_URL" --token "$HUB_TOKEN" --name "$WORKER_NAME"
fi
