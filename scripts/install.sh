#!/bin/sh
# Build and install mac-everything: daemon (search + watcher) and the menu bar
# controller, both as per-user LaunchAgents.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="$HOME/.local/bin"
DATA_DIR="$HOME/Library/Application Support/mac-everything"
AGENTS="$HOME/Library/LaunchAgents"
DAEMON_PLIST="$AGENTS/com.maceverything.daemon.plist"
TRAY_PLIST="$AGENTS/com.maceverything.tray.plist"

echo "==> building daemon (rust)"
cd "$ROOT"
cargo build --release

echo "==> building tray (swift)"
swiftc -O -o target/release/me-tray tray/Tray.swift -framework AppKit

mkdir -p "$BIN_DIR" "$DATA_DIR" "$AGENTS"
cp target/release/me "$BIN_DIR/me"
cp target/release/me-tray "$BIN_DIR/me-tray"
chmod +x "$BIN_DIR/me" "$BIN_DIR/me-tray"

echo "==> writing LaunchAgents"
cat > "$DAEMON_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>com.maceverything.daemon</string>
    <key>ProgramArguments</key>
    <array><string>$BIN_DIR/me</string><string>serve</string><string>--quiet</string></array>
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

cat > "$TRAY_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>com.maceverything.tray</string>
    <key>ProgramArguments</key>
    <array><string>$BIN_DIR/me-tray</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>LimitLoadToSessionType</key><string>Aqua</string>
    <key>StandardOutPath</key><string>$DATA_DIR/tray.out.log</string>
    <key>StandardErrorPath</key><string>$DATA_DIR/tray.err.log</string>
</dict>
</plist>
PLIST

echo "==> (re)starting agents"
UID_="$(id -u)"
for PLIST in "$DAEMON_PLIST" "$TRAY_PLIST"; do
    launchctl bootout "gui/$UID_" "$PLIST" 2>/dev/null || true
    launchctl bootstrap "gui/$UID_" "$PLIST"
done

cat <<'MSG'

Installed: menu bar icon + background daemon (no Dock icon, no window).

Next steps
----------
1. Full Disk Access (one time; needed for ~/Library, Mail, Messages, ...):
   System Settings > Privacy & Security > Full Disk Access > + > choose
   ~/.local/bin/me
   Until then the daemon skips TCC-protected folders; see
   /health -> unreadable_dirs.

2. uTools: import the plugin directory `plugin/` in the uTools Developer Tool.
   Type anything in uTools and pick "全盘搜索".

Inspect:
   cat "$HOME/Library/Application Support/mac-everything/endpoint.json"
   tail -f "$HOME/Library/Application Support/mac-everything/daemon.err.log"
MSG
