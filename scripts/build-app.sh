#!/bin/sh
# Build Flash Search.app (LSUIElement menu-bar app, no Dock icon) into dist/.
set -eu
export PATH="$HOME/.cargo/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$ROOT/dist/Flash Search.app"
cd "$ROOT"
echo "==> building daemon (rust)"
cargo build --release
echo "==> building UI (rust / CPUI)"
(cd ui && cargo build --release)
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp ui/target/release/flashsearch-ui "$APP/Contents/MacOS/flashsearch-ui"
cp target/release/flashsearch "$APP/Contents/MacOS/flashsearch"
cp ui/assets/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Flash Search</string>
    <key>CFBundleDisplayName</key><string>Flash Search</string>
    <key>CFBundleIdentifier</key><string>com.flashsearch.app</string>
    <key>CFBundleVersion</key><string>0.1.0</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>CFBundleExecutable</key><string>flashsearch-ui</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSUIElement</key><true/>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
PLIST
codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true
echo "==> built $APP"
