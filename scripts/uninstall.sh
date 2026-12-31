#!/bin/sh
# Remove Flash Search LaunchAgents, app, binaries and index.
set -eu
AGENTS="$HOME/Library/LaunchAgents"
DATA_DIR="$HOME/Library/Application Support/Flash Search"
for L in com.flashsearch.daemon com.flashsearch.ui com.maceverything.daemon com.maceverything.ui com.maceverything.tray; do
    launchctl bootout "gui/$(id -u)" "$AGENTS/$L.plist" 2>/dev/null || true
    rm -f "$AGENTS/$L.plist"
done
rm -rf "$DATA_DIR" "$HOME/Applications/Flash Search.app" "$HOME/Applications/mac-everything.app"
rm -f "$HOME/.local/bin/flashsearch" "$HOME/.local/bin/flashsearch-ui" "$HOME/.local/bin/me" "$HOME/.local/bin/me-ui" "$HOME/.local/bin/me-tray"
echo "removed agents, app, index and binaries"
