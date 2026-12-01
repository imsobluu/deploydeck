#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_BUNDLE="${1:-$ROOT_DIR/dist/DeployDeck.app}"
ARCH_LABEL="${DEPLOYDECK_ARCH:-universal}"
VERSION="${DEPLOYDECK_VERSION:-$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' "$ROOT_DIR/Cargo.toml")}"

if [[ ! -d "$APP_BUNDLE" ]]; then
  echo "App bundle not found: $APP_BUNDLE" >&2
  exit 1
fi

OUT_DIR="$ROOT_DIR/dist/release"
STAGE_DIR="$ROOT_DIR/target/dmg-stage"
DMG_NAME="DeployDeck-${VERSION}-macos-${ARCH_LABEL}.dmg"
ZIP_NAME="DeployDeck-${VERSION}-macos-${ARCH_LABEL}.zip"
DMG_PATH="$OUT_DIR/$DMG_NAME"
ZIP_PATH="$OUT_DIR/$ZIP_NAME"

rm -rf "$OUT_DIR" "$STAGE_DIR"
mkdir -p "$OUT_DIR" "$STAGE_DIR"

echo "==> Packaging $ZIP_NAME..."
ditto -c -k --sequesterRsrc --keepParent "$APP_BUNDLE" "$ZIP_PATH"

echo "==> Staging DMG contents..."
cp -R "$APP_BUNDLE" "$STAGE_DIR/DeployDeck.app"
ln -s /Applications "$STAGE_DIR/Applications"

echo "==> Creating $DMG_NAME..."
hdiutil create \
  -volname "DeployDeck" \
  -srcfolder "$STAGE_DIR" \
  -ov \
  -format UDZO \
  "$DMG_PATH"

if [[ -n "${SIGN_IDENTITY:-}" ]]; then
  echo "==> Signing DMG with Developer ID ($SIGN_IDENTITY)..."
  codesign --force --timestamp --sign "$SIGN_IDENTITY" "$DMG_PATH"
fi

rm -rf "$STAGE_DIR"

echo "==> Generating SHA256SUMS.txt..."
(
  cd "$OUT_DIR"
  shasum -a 256 "$DMG_NAME" "$ZIP_NAME" > SHA256SUMS.txt
  cat SHA256SUMS.txt
)

echo "==> Release artifacts ready in $OUT_DIR"
