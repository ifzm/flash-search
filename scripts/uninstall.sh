#!/bin/sh
# Remove the login agent and its index.
set -eu
PLIST="$HOME/Library/LaunchAgents/com.maceverything.daemon.plist"
DATA_DIR="$HOME/Library/Application Support/mac-everything"
launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
rm -f "$PLIST"
rm -rf "$DATA_DIR"
rm -f "$HOME/.local/bin/me"
echo "removed agent, index and binary"
