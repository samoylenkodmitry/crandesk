#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="${APP_OUT:-/Applications/CranDesk.app}"
DMG_OUT="${DMG_OUT:-}"
TARGET="${TARGET:-}"
VERSION="${VERSION:-}"
AD_HOC=0

for arg in "$@"; do
  case "$arg" in
    --ad-hoc) AD_HOC=1 ;;
    *) echo "Unknown argument: $arg" >&2; exit 2 ;;
  esac
done

CARGO_ARGS=(build --manifest-path "$ROOT/Cargo.toml" --release -p crandesk-app)
if [ -n "$TARGET" ]; then
  CARGO_ARGS+=(--target "$TARGET")
  BIN="$ROOT/target/$TARGET/release/crandesk"
else
  BIN="$ROOT/target/release/crandesk"
fi

cargo "${CARGO_ARGS[@]}" >&2

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/CranDesk"
cp "$ROOT/macos/Info.plist" "$APP/Contents/Info.plist"
if [ -n "$VERSION" ]; then
  /usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" "$APP/Contents/Info.plist"
fi
if [ -f "$ROOT/macos/AppIcon.icns" ]; then
  cp "$ROOT/macos/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"
fi

# Resolve signing identity:
# 1) --ad-hoc forces `-`
# 2) Explicit CODESIGN_IDENTITY env var
# 3) First installed "Developer ID Application" certificate in the keychain
# 4) Graceful `-` ad-hoc fallback for CI / contributors without a Developer ID cert
if [ "$AD_HOC" = "1" ]; then
  IDENTITY="-"
elif [ -n "${CODESIGN_IDENTITY:-}" ]; then
  IDENTITY="$CODESIGN_IDENTITY"
else
  IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null \
    | sed -n 's/.*"\(Developer ID Application: [^"]*\)".*/\1/p' | head -n1 || true)"
  if [ -z "$IDENTITY" ]; then
    IDENTITY="-"
  fi
fi

SIGN_ARGS=(--force --deep --sign "$IDENTITY")
if [ "$IDENTITY" != "-" ]; then
  SIGN_ARGS+=(--options runtime)
fi
if [ -n "${CODESIGN_KEYCHAIN:-}" ]; then
  SIGN_ARGS+=(--keychain "$CODESIGN_KEYCHAIN")
fi

codesign "${SIGN_ARGS[@]}" "$APP" >&2
codesign --verify --strict --verbose=2 "$APP" >&2
touch "$APP"

if [ -n "$DMG_OUT" ]; then
  mkdir -p "$(dirname "$DMG_OUT")"
  STAGE="$(mktemp -d)"
  trap 'rm -rf "$STAGE"' EXIT
  cp -R "$APP" "$STAGE/CranDesk.app"
  ln -s /Applications "$STAGE/Applications"
  VOL_NAME="CranDesk${VERSION:+ $VERSION}"
  rm -f "$DMG_OUT"
  hdiutil create -volname "$VOL_NAME" -srcfolder "$STAGE" -ov -format UDZO "$DMG_OUT" >&2
  hdiutil verify "$DMG_OUT" >&2
  echo "$DMG_OUT"
else
  echo "$APP"
fi
