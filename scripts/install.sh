#!/bin/sh
# Build and install mac-everything as a menu-bar app (LSUIElement, no Dock
# icon) plus a background daemon LaunchAgent.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_SRC="$ROOT/dist/mac-everything.app"
APP_DIR="$HOME/Applications"
APP="$APP_DIR/mac-everything.app"
DATA_DIR="$HOME/Library/Application Support/mac-everything"
AGENTS="$HOME/Library/LaunchAgents"
DAEMON_PLIST="$AGENTS/com.maceverything.daemon.plist"
UI_PLIST="$AGENTS/com.maceverything.ui.plist"
UID_="$(id -u)"

sh "$ROOT/scripts/build-app.sh"
mkdir -p "$APP_DIR" "$DATA_DIR" "$AGENTS"
rm -rf "$APP"
cp -R "$APP_SRC" "$APP"

cat > "$DAEMON_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>com.maceverything.daemon</string>
    <key>ProgramArguments</key>
    <array><string>$APP/Contents/MacOS/me</string><string>serve</string><string>--quiet</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>LimitLoadToSessionType</key><string>Aqua</string>
    <key>ProcessType</key><string>Background</string>
    <key>LowPriorityIO</key><true/>
    <key>StandardOutPath</key><string>$DATA_DIR/daemon.out.log</string>
    <key>StandardErrorPath</key><string>$DATA_DIR/daemon.err.log</string>
</dict>
</plist>
PLIST

cat > "$UI_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>com.maceverything.ui</string>
    <key>ProgramArguments</key>
    <array><string>$APP/Contents/MacOS/me-ui</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>LimitLoadToSessionType</key><string>Aqua</string>
    <key>StandardOutPath</key><string>$DATA_DIR/ui.out.log</string>
    <key>StandardErrorPath</key><string>$DATA_DIR/ui.err.log</string>
</dict>
</plist>
PLIST

for PLIST in "$DAEMON_PLIST" "$UI_PLIST"; do
    launchctl bootout "gui/$UID_" "$PLIST" 2>/dev/null || true
    launchctl bootstrap "gui/$UID_" "$PLIST" || echo "warning: launchctl bootstrap failed for $PLIST"
done

cat <<'MSG'

Installed:
  ~/Applications/mac-everything.app   (menu-bar app, no Dock icon)
  ~/Library/LaunchAgents/com.maceverything.daemon.plist
  ~/Library/LaunchAgents/com.maceverything.ui.plist

Next steps:
1. Full Disk Access (one time): System Settings > Privacy & Security > Full Disk Access
   > + > ~/Applications/mac-everything.app/Contents/MacOS/me
2. Hotkey: ⌃⌥Space (configurable in ~/Library/Application Support/mac-everything/ui-config.json:
   {"shortcut":"alt-shift-space"}). Menu-bar icon also opens the launcher.
MSG
