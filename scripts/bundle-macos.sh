#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="${APP_OUT:-/Applications/CranDesk.app}"
IDENTITY="${CODESIGN_IDENTITY:-Developer ID Application: Dmitrii Samoilenko (YP97W9MQC8)}"

cargo build --manifest-path "$ROOT/Cargo.toml" --release -p crandesk-app >&2
BIN="$ROOT/target/release/crandesk"

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/CranDesk"
cp "$ROOT/macos/Info.plist" "$APP/Contents/Info.plist"
if [ -f "$ROOT/macos/AppIcon.icns" ]; then
  cp "$ROOT/macos/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"
fi
codesign --force --deep --options runtime --sign "$IDENTITY" "$APP" >&2
touch "$APP"
echo "$APP"
