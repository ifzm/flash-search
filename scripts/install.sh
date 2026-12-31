#!/bin/sh
# Build and install mac-everything as a per-user login agent.
# Usage: scripts/install.sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="$HOME/.local/bin"
DATA_DIR="$HOME/Library/Application Support/mac-everything"
PLIST="$HOME/Library/LaunchAgents/com.maceverything.daemon.plist"
LABEL="com.maceverything.daemon"

echo "==> building"
cd "$ROOT"
cargo build --release

mkdir -p "$BIN_DIR" "$DATA_DIR" "$HOME/Library/LaunchAgents"
cp "target/release/me" "$BIN_DIR/me"
chmod +x "$BIN_DIR/me"

echo "==> writing $PLIST"
cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>$BIN_DIR/me</string>
        <string>serve</string>
        <string>--quiet</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
    <key>StandardOutPath</key>
    <string>$DATA_DIR/daemon.out.log</string>
    <key>StandardErrorPath</key>
    <string>$DATA_DIR/daemon.err.log</string>
</dict>
</plist>
EOF

echo "==> (re)starting agent"
launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$PLIST"

cat <<'MSG'

Installed.

Next steps
----------
1. Full Disk Access (one time, needed to index ~/Library, Mail, Messages, ...):
   System Settings > Privacy & Security > Full Disk Access > + ... choose
   ~/.local/bin/me
   Without it the daemon still runs but skips TCC-protected folders and
   reports them in /health as unreadable_dirs.

2. uTools: import the plugin directory `plugin/` (uTools Developer Tool),
   or copy it into uTools' plugin folder. Type anything in uTools and pick
   "全盘搜索".

Check it is alive:
   cat "$HOME/Library/Application Support/mac-everything/endpoint.json"
   curl -H "Authorization: Bearer <token>" http://127.0.0.1:<port>/health
MSG
