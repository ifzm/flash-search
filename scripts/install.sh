#!/bin/sh
# Build and install Flash Search as a menu-bar / Dock app (LSUIElement) plus a
# background index daemon LaunchAgent.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_SRC="$ROOT/dist/Flash Search.app"
APP_DIR="$HOME/Applications"
APP="$APP_DIR/Flash Search.app"
DATA_DIR="$HOME/Library/Application Support/Flash Search"
AGENTS="$HOME/Library/LaunchAgents"
DAEMON_PLIST="$AGENTS/com.flashsearch.daemon.plist"
UI_PLIST="$AGENTS/com.flashsearch.ui.plist"
UID_="$(id -u)"

sh "$ROOT/scripts/build-app.sh"
mkdir -p "$APP_DIR" "$DATA_DIR" "$AGENTS"

# clean up pre-rename install
for old in "$AGENTS/com.maceverything.daemon.plist" "$AGENTS/com.maceverything.ui.plist" "$AGENTS/com.maceverything.tray.plist"; do
    [ -f "$old" ] && launchctl bootout "gui/$UID_" "$old" 2>/dev/null || true
    rm -f "$old"
done
rm -rf "$APP_DIR/mac-everything.app"

rm -rf "$APP"
cp -R "$APP_SRC" "$APP"

cat > "$DAEMON_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>com.flashsearch.daemon</string>
    <key>ProgramArguments</key>
    <array><string>$APP/Contents/MacOS/flashsearch</string><string>serve</string><string>--quiet</string></array>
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
    <key>Label</key><string>com.flashsearch.ui</string>
    <key>ProgramArguments</key>
    <array><string>$APP/Contents/MacOS/flashsearch-ui</string></array>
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
  ~/Applications/Flash Search.app   (Flash Search · 闪电搜索)
  ~/Library/LaunchAgents/com.flashsearch.daemon.plist
  ~/Library/LaunchAgents/com.flashsearch.ui.plist

Next steps:
1. Full Disk Access (one time): System Settings > Privacy & Security > Full Disk Access
   > + > ~/Applications/Flash Search.app/Contents/MacOS/flashsearch
2. Hotkey: ⌃⌥Space (configurable in ~/Library/Application Support/Flash Search/ui-config.json
   or in the app's settings window). Menu-bar / Dock icon also opens the launcher.
MSG
