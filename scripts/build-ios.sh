#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="${1:-aarch64-apple-ios}"
PROFILE="${PROFILE:-release}"
APP_NAME="CranDesk"
EXT_NAME="CranDeskBroadcast"

case "$PROFILE" in
  release) PROFILE_FLAG="--release"; SWIFT_OPT="-O" ;;
  debug)   PROFILE_FLAG="";          SWIFT_OPT="-Onone" ;;
  *) echo "PROFILE must be debug or release" >&2; exit 1 ;;
esac

case "$TARGET" in
  aarch64-apple-ios)
    SDK="iphoneos"
    SWIFT_TARGET="arm64-apple-ios15.0"
    ;;
  aarch64-apple-ios-sim)
    SDK="iphonesimulator"
    SWIFT_TARGET="arm64-apple-ios15.0-simulator"
    ;;
  x86_64-apple-ios)
    SDK="iphonesimulator"
    SWIFT_TARGET="x86_64-apple-ios15.0-simulator"
    ;;
  *)
    echo "Unsupported iOS target: $TARGET" >&2
    exit 1
    ;;
esac

cargo build --manifest-path "$ROOT/Cargo.toml" \
  -p crandesk-app --bin crandesk-ios \
  --target "$TARGET" --no-default-features --features ios $PROFILE_FLAG >&2

# Build lightweight staticlib for the ReplayKit Broadcast Upload Extension (< 20 MB RSS).
cargo build --manifest-path "$ROOT/Cargo.toml" \
  -p crandesk-ios-broadcast \
  --target "$TARGET" $PROFILE_FLAG >&2

BINARY="$ROOT/target/$TARGET/$PROFILE/crandesk-ios"
EXT_LIB="$ROOT/target/$TARGET/$PROFILE/libcrandesk_ios_broadcast.a"
APP="$ROOT/target/$TARGET/$PROFILE/$APP_NAME.app"
EXT="$APP/PlugIns/$EXT_NAME.appex"
rm -rf "$APP"
mkdir -p "$APP" "$EXT"
cp "$BINARY" "$APP/$APP_NAME"
install_name_tool -add_rpath /usr/lib/swift "$APP/$APP_NAME" 2>/dev/null || true
install_name_tool -add_rpath @executable_path/Frameworks "$APP/$APP_NAME" 2>/dev/null || true
cp "$ROOT/ios/Info.plist" "$APP/Info.plist"
if [ -n "${VERSION:-}" ]; then
  /usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" "$APP/Info.plist"
fi

if [ -d "$ROOT/ios/Assets.xcassets" ] && command -v xcrun >/dev/null 2>&1; then
  TMP_ICON_PLIST="$(mktemp)"
  xcrun actool "$ROOT/ios/Assets.xcassets" \
    --compile "$APP" \
    --platform "$SDK" \
    --minimum-deployment-target 15.0 \
    --app-icon AppIcon \
    --output-partial-info-plist "$TMP_ICON_PLIST" >&2
  rm -f "$TMP_ICON_PLIST"
fi

SDK_PATH="$(xcrun --sdk "$SDK" --show-sdk-path)"
xcrun --sdk "$SDK" swiftc \
  $SWIFT_OPT \
  -application-extension \
  -parse-as-library \
  -target "$SWIFT_TARGET" \
  -sdk "$SDK_PATH" \
  -module-name "$EXT_NAME" \
  -import-objc-header "$ROOT/ios/BroadcastExtension/BridgingHeader.h" \
  "$ROOT/ios/BroadcastExtension/SampleHandler.swift" \
  "$EXT_LIB" \
  -framework ReplayKit \
  -framework VideoToolbox \
  -framework CoreMedia \
  -framework CoreVideo \
  -framework UIKit \
  -framework Foundation \
  -framework Security \
  -Xlinker -e -Xlinker _NSExtensionMain \
  -o "$EXT/$EXT_NAME" >&2

install_name_tool -add_rpath /usr/lib/swift "$EXT/$EXT_NAME" 2>/dev/null || true
cp "$ROOT/ios/BroadcastExtension/Info.plist" "$EXT/Info.plist"

if [ -n "${PROVISIONING_PROFILE:-}" ]; then
  cp "$PROVISIONING_PROFILE" "$APP/embedded.mobileprovision"
  cp "$PROVISIONING_PROFILE" "$EXT/embedded.mobileprovision"
fi

SIGN_ID="${CODESIGN_IDENTITY:--}"
APP_SIGN_ARGS=(--force --sign "$SIGN_ID")
EXT_SIGN_ARGS=(--force --sign "$SIGN_ID")
TMP_EXT_ENT=""
if [ -n "${CODESIGN_ENTITLEMENTS:-}" ]; then
  APP_SIGN_ARGS+=(--entitlements "$CODESIGN_ENTITLEMENTS")
  if [ -n "${EXT_CODESIGN_ENTITLEMENTS:-}" ]; then
    EXT_SIGN_ARGS+=(--entitlements "$EXT_CODESIGN_ENTITLEMENTS")
  else
    TMP_EXT_ENT="$(mktemp)"
    trap 'rm -f "$TMP_EXT_ENT"' EXIT
    sed 's/dev\.crandesk\.app</dev.crandesk.app.broadcast</g' "$CODESIGN_ENTITLEMENTS" > "$TMP_EXT_ENT"
    EXT_SIGN_ARGS+=(--entitlements "$TMP_EXT_ENT")
  fi
fi

# Always sign nested app extensions BEFORE signing the enclosing .app bundle.
codesign "${EXT_SIGN_ARGS[@]}" "$EXT" >&2
codesign "${APP_SIGN_ARGS[@]}" "$APP" >&2
echo "$APP"
