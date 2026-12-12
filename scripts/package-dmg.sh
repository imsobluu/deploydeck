#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Read the version from the checked-out binary crate without fetching dependencies.
VERSION="$(cargo metadata --manifest-path "$ROOT_DIR/Cargo.toml" --format-version 1 --locked --offline --no-deps |
  plutil -extract packages.0.version raw -o - -)"
if [[ "${1:-}" == "--version" ]]; then
  echo "$VERSION"
  exit 0
fi

APP_BUNDLE="${1:-$ROOT_DIR/dist/DeployDeck.app}"
EXECUTABLE="$APP_BUNDLE/Contents/MacOS/deploydeck"

if [[ ! -x "$EXECUTABLE" || "$(basename "$APP_BUNDLE")" != "DeployDeck.app" ]]; then
  echo "Expected a DeployDeck.app bundle with an executable at $EXECUTABLE" >&2
  exit 1
fi
if [[ "${DEPLOYDECK_VERSION:-$VERSION}" != "$VERSION" ||
      "$(plutil -extract CFBundleShortVersionString raw "$APP_BUNDLE/Contents/Info.plist")" != "$VERSION" ]]; then
  echo "Both the release version and bundle version must match Cargo.toml ($VERSION)." >&2
  exit 1
fi

ARCHS="$(lipo "$EXECUTABLE" -archs)"
case "$ARCHS" in
  "arm64 x86_64"|"x86_64 arm64") ARCH_LABEL=universal ;;
  arm64|x86_64) ARCH_LABEL="$ARCHS" ;;
  *) echo "Unsupported app architectures: $ARCHS" >&2; exit 1 ;;
esac
if [[ "${DEPLOYDECK_ARCH:-$ARCH_LABEL}" != "$ARCH_LABEL" ]]; then
  echo "The requested release architecture does not match the bundle ($ARCH_LABEL)." >&2
  exit 1
fi
codesign --verify --all-architectures --deep --strict "$APP_BUNDLE"

OUT_DIR="$ROOT_DIR/dist/release"
mkdir -p "$OUT_DIR"
WORK="$(mktemp -d "$OUT_DIR/.package.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
STAGE_DIR="$WORK/stage"
mkdir "$STAGE_DIR"
DMG_NAME="DeployDeck-${VERSION}-macos-${ARCH_LABEL}.dmg"
ZIP_NAME="DeployDeck-${VERSION}-macos-${ARCH_LABEL}.zip"
DMG_PATH="$WORK/$DMG_NAME"
ZIP_PATH="$WORK/$ZIP_NAME"

echo "==> Packaging $ZIP_NAME..."
ditto -c -k --sequesterRsrc --keepParent "$APP_BUNDLE" "$ZIP_PATH"

echo "==> Staging DMG contents..."
ditto "$APP_BUNDLE" "$STAGE_DIR/DeployDeck.app"
codesign --verify --all-architectures --deep --strict "$STAGE_DIR/DeployDeck.app"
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
  codesign --verify --strict "$DMG_PATH"
fi
hdiutil verify "$DMG_PATH"

echo "==> Generating SHA256SUMS.txt..."
(
  cd "$WORK"
  shasum -a 256 "$DMG_NAME" "$ZIP_NAME" > SHA256SUMS.txt
  cat SHA256SUMS.txt
)

# Keep prior releases and replace this version only after successful packaging.
mv -f "$DMG_PATH" "$ZIP_PATH" "$WORK/SHA256SUMS.txt" "$OUT_DIR/"
echo "==> Release artifacts ready in $OUT_DIR"
