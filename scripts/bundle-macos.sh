#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="DeployDeck"
BUNDLE_DIR="$ROOT_DIR/dist/$APP_NAME.app"
CONTENTS_DIR="$BUNDLE_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

BINARY_PATH=""
UNIVERSAL=false
INSTALL=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary)
      BINARY_PATH="${2:?Missing path after --binary}"
      shift 2
      ;;
    --universal)
      UNIVERSAL=true
      shift
      ;;
    --install)
      INSTALL=true
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      echo "Usage: $0 [--binary <path>] [--universal] [--install]" >&2
      exit 1
      ;;
  esac
done

cd "$ROOT_DIR"

# Read version dynamically from Cargo.toml
VERSION="${DEPLOYDECK_VERSION:-$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' "$ROOT_DIR/Cargo.toml")}"
BUILD_NUMBER="${DEPLOYDECK_BUILD_NUMBER:-1}"

if [[ -n "$BINARY_PATH" ]]; then
  echo "==> Packaging pre-built binary: $BINARY_PATH (v$VERSION)..."
elif [[ "$UNIVERSAL" == "true" ]]; then
  echo "==> Building $APP_NAME v$VERSION (universal: arm64 + x86_64)..."
  cargo build --release --target aarch64-apple-darwin
  cargo build --release --target x86_64-apple-darwin
  mkdir -p "$ROOT_DIR/target/universal"
  BINARY_PATH="$ROOT_DIR/target/universal/deploydeck"
  lipo -create \
    "$ROOT_DIR/target/aarch64-apple-darwin/release/deploydeck" \
    "$ROOT_DIR/target/x86_64-apple-darwin/release/deploydeck" \
    -output "$BINARY_PATH"
  lipo -info "$BINARY_PATH"
else
  echo "==> Building $APP_NAME v$VERSION (release)..."
  cargo build --release
  BINARY_PATH="$ROOT_DIR/target/release/deploydeck"
fi

echo "==> Creating macOS app bundle at $BUNDLE_DIR..."
rm -rf "$BUNDLE_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

cp "$BINARY_PATH" "$MACOS_DIR/deploydeck"
chmod +x "$MACOS_DIR/deploydeck"

cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>deploydeck</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>com.deploydeck.app</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>DeployDeck</string>
    <key>CFBundleDisplayName</key>
    <string>DeployDeck</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD_NUMBER}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
EOF

# Generate crisp macOS AppIcon.icns using Swift CoreGraphics + iconutil
ICON_WORK="$ROOT_DIR/target/icon-build"
rm -rf "$ICON_WORK"
mkdir -p "$ICON_WORK/AppIcon.iconset"

if command -v swift >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  echo "==> Generating Retina AppIcon.icns..."
  swift - "$ICON_WORK/icon_1024.png" <<'SWIFT'
import Foundation
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers

let outPath = CommandLine.arguments[1]
let size = 1024
let cs = CGColorSpaceCreateDeviceRGB()
guard let ctx = CGContext(
    data: nil,
    width: size,
    height: size,
    bitsPerComponent: 8,
    bytesPerRow: 0,
    space: cs,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
) else { exit(1) }

let rect = CGRect(x: 0, y: 0, width: size, height: size)
let pad: CGFloat = 64
let card = rect.insetBy(dx: pad, dy: pad)
let radius: CGFloat = 210
let bgPath = CGPath(roundedRect: card, cornerWidth: radius, cornerHeight: radius, transform: nil)

ctx.saveGState()
ctx.addPath(bgPath)
ctx.clip()

let colors = [
    CGColor(red: 0.09, green: 0.14, blue: 0.28, alpha: 1.0),
    CGColor(red: 0.16, green: 0.34, blue: 0.88, alpha: 1.0),
    CGColor(red: 0.31, green: 0.27, blue: 0.90, alpha: 1.0)
] as CFArray
if let grad = CGGradient(colorsSpace: cs, colors: colors, locations: [0.0, 0.55, 1.0]) {
    ctx.drawLinearGradient(
        grad,
        start: CGPoint(x: 0, y: 0),
        end: CGPoint(x: CGFloat(size), y: CGFloat(size)),
        options: []
    )
}
ctx.restoreGState()

// Subtle border highlight
ctx.setStrokeColor(CGColor(red: 1, green: 1, blue: 1, alpha: 0.18))
ctx.setLineWidth(8)
ctx.addPath(bgPath)
ctx.strokePath()

// Three sleek stacked deployment deck bars
let bars: [(CGFloat, CGColor)] = [
    (610, CGColor(red: 0.13, green: 0.77, blue: 0.37, alpha: 1.0)),
    (446, CGColor(red: 0.13, green: 0.77, blue: 0.37, alpha: 1.0)),
    (282, CGColor(red: 0.38, green: 0.75, blue: 0.98, alpha: 1.0))
]

for (y, dotColor) in bars {
    let barRect = CGRect(x: 230, y: y, width: 564, height: 112)
    let barPath = CGPath(roundedRect: barRect, cornerWidth: 34, cornerHeight: 34, transform: nil)
    ctx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 0.94))
    ctx.addPath(barPath)
    ctx.fillPath()

    // Status LED on right side of each server bar
    let dotRect = CGRect(x: 688, y: y + 32, width: 48, height: 48)
    ctx.setFillColor(dotColor)
    ctx.fillEllipse(in: dotRect)

    // Left accent slot
    let slotRect = CGRect(x: 274, y: y + 40, width: 220, height: 32)
    let slotPath = CGPath(roundedRect: slotRect, cornerWidth: 16, cornerHeight: 16, transform: nil)
    ctx.setFillColor(CGColor(red: 0.12, green: 0.17, blue: 0.32, alpha: 0.22))
    ctx.addPath(slotPath)
    ctx.fillPath()
}

guard let img = ctx.makeImage(),
      let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: outPath) as CFURL, UTType.png.identifier as CFString, 1, nil)
else { exit(1) }
CGImageDestinationAddImage(dest, img, nil)
CGImageDestinationFinalize(dest)
SWIFT

  for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$ICON_WORK/icon_1024.png" --out "$ICON_WORK/AppIcon.iconset/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "$ICON_WORK/icon_1024.png" --out "$ICON_WORK/AppIcon.iconset/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$ICON_WORK/AppIcon.iconset" -o "$RESOURCES_DIR/AppIcon.icns"
fi

if [[ -n "${SIGN_IDENTITY:-}" ]]; then
  echo "==> Signing bundle with Developer ID ($SIGN_IDENTITY)..."
  codesign --force --deep --options runtime --timestamp --sign "$SIGN_IDENTITY" "$BUNDLE_DIR"
  codesign --verify --deep --strict --verbose=2 "$BUNDLE_DIR"
else
  echo "==> Ad-hoc codesigning bundle..."
  codesign --force --deep --sign - "$BUNDLE_DIR" >/dev/null 2>&1 || true
fi

echo "==> Built: $BUNDLE_DIR (v$VERSION)"

if [[ "$INSTALL" == "true" ]]; then
  INSTALL_DIR="$HOME/Applications"
  mkdir -p "$INSTALL_DIR"
  rm -rf "$INSTALL_DIR/$APP_NAME.app"
  cp -R "$BUNDLE_DIR" "$INSTALL_DIR/$APP_NAME.app"
  echo "==> Installed to $INSTALL_DIR/$APP_NAME.app"
fi
