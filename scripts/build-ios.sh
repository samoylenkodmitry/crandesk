#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="${1:-aarch64-apple-ios}"
PROFILE="${PROFILE:-release}"
APP_NAME="CranDesk"

case "$PROFILE" in
  release) PROFILE_FLAG="--release" ;;
  debug)   PROFILE_FLAG="" ;;
  *) echo "PROFILE must be debug or release" >&2; exit 1 ;;
esac

cargo build --manifest-path "$ROOT/Cargo.toml" \
  -p crandesk-app --bin crandesk-ios \
  --target "$TARGET" --no-default-features --features ios $PROFILE_FLAG >&2

BINARY="$ROOT/target/$TARGET/$PROFILE/crandesk-ios"
APP="$ROOT/target/$TARGET/$PROFILE/$APP_NAME.app"
rm -rf "$APP"
mkdir -p "$APP"
cp "$BINARY" "$APP/$APP_NAME"
install_name_tool -add_rpath /usr/lib/swift "$APP/$APP_NAME" 2>/dev/null || true
install_name_tool -add_rpath @executable_path/Frameworks "$APP/$APP_NAME" 2>/dev/null || true
cp "$ROOT/ios/Info.plist" "$APP/Info.plist"
codesign --force --sign "${CODESIGN_IDENTITY:--}" "$APP" >&2
echo "$APP"
