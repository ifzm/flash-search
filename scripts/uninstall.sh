#!/bin/sh
# Remove agents, binaries and the index.
set -eu
AGENTS="$HOME/Library/LaunchAgents"
DATA_DIR="$HOME/Library/Application Support/mac-everything"
for L in com.maceverything.daemon com.maceverything.tray; do
    launchctl bootout "gui/$(id -u)" "$AGENTS/$L.plist" 2>/dev/null || true
    rm -f "$AGENTS/$L.plist"
done
rm -rf "$DATA_DIR"
rm -f "$HOME/.local/bin/me" "$HOME/.local/bin/me-tray"
echo "removed agents, index and binaries"
