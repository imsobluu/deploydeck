#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="DeployDeck"
OUTPUT="$ROOT_DIR/dist/$APP_NAME.app"

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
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

if [[ ! "$VERSION" =~ ^[0-9]+(\.[0-9]+){0,2}$ || ! "$BUILD_NUMBER" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
  echo "Bundle version and build number must have one to three numeric components." >&2
  exit 1
fi

if [[ -n "$BINARY_PATH" ]]; then
  echo "==> Packaging pre-built binary: $BINARY_PATH (v$VERSION)..."
elif [[ "$UNIVERSAL" == "true" ]]; then
  echo "==> Building $APP_NAME v$VERSION (universal: arm64 + x86_64)..."
  ./scripts/build-release.sh --universal
  BINARY_PATH="$TARGET_DIR/universal/deploydeck"
else
  echo "==> Building $APP_NAME v$VERSION (release)..."
  ./scripts/build-release.sh
  BINARY_PATH="$TARGET_DIR/release/deploydeck"
fi

# Build in isolation so a failed icon build or signature leaves the last bundle usable.
echo "==> Creating macOS app bundle at $OUTPUT..."
mkdir -p "$ROOT_DIR/dist"
WORK="$(mktemp -d "$ROOT_DIR/dist/.bundle.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
BUNDLE_DIR="$WORK/$APP_NAME.app"
CONTENTS_DIR="$BUNDLE_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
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
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.developer-tools</string>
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
plutil -lint "$CONTENTS_DIR/Info.plist"
mkdir -p "$WORK/AppIcon.iconset"
echo "==> Generating Retina AppIcon.icns..."
swift - "$WORK/AppIcon.iconset" <<'SWIFT'
import Foundation
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers

let directory = URL(fileURLWithPath: CommandLine.arguments[1])
let cs = CGColorSpace(name: CGColorSpace.sRGB)!

func render(_ size: Int, to output: URL) {
    guard let ctx = CGContext(
        data: nil,
        width: size,
        height: size,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: cs,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else { exit(1) }

    let scale = CGFloat(size) / 1024
    ctx.scaleBy(x: scale, y: scale)
    let rect = CGRect(x: 0, y: 0, width: 1024, height: 1024)
    let card = rect.insetBy(dx: 96, dy: 96)
    let bgPath = CGPath(roundedRect: card, cornerWidth: 188, cornerHeight: 188, transform: nil)
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -10 * scale), blur: 20 * scale,
                  color: CGColor(gray: 0, alpha: 0.25))
    ctx.setFillColor(CGColor(red: 0.09, green: 0.22, blue: 0.55, alpha: 1))
    ctx.addPath(bgPath)
    ctx.fillPath()
    ctx.restoreGState()

    // Render at each target scale. Uniform scanlines avoid random gradient noise
    // and keep the large Retina representations compact in lossless PNG.
    ctx.saveGState()
    ctx.addPath(bgPath)
    ctx.clip()
    ctx.setAllowsAntialiasing(false)
    for row in 0..<size {
        let t = CGFloat(row) / CGFloat(size)
        ctx.setFillColor(CGColor(red: 0.08 + t * 0.16, green: 0.22 + t * 0.35,
                                 blue: 0.64 + t * 0.36, alpha: 1))
        ctx.fill(CGRect(x: 0, y: CGFloat(row) / scale, width: 1024, height: 1 / scale))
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
        let barRect = CGRect(x: 232, y: y, width: 560, height: 120)
        let barPath = CGPath(roundedRect: barRect, cornerWidth: 34, cornerHeight: 34, transform: nil)
        ctx.saveGState()
        ctx.setShadow(offset: CGSize(width: 0, height: -8 * scale), blur: 12 * scale,
                      color: CGColor(gray: 0, alpha: 0.24))
        ctx.setFillColor(CGColor(gray: 1, alpha: 0.98))
        ctx.addPath(barPath)
        ctx.fillPath()
        ctx.restoreGState()

        // Status LED on right side of each server bar
        let dotRect = CGRect(x: 684, y: y + 28, width: 64, height: 64)
        ctx.setFillColor(dotColor)
        ctx.fillEllipse(in: dotRect)

        // Left accent slot
        let slotRect = CGRect(x: 276, y: y + 44, width: 220, height: 32)
        let slotPath = CGPath(roundedRect: slotRect, cornerWidth: 16, cornerHeight: 16, transform: nil)
        ctx.setFillColor(CGColor(red: 0.12, green: 0.17, blue: 0.32, alpha: 0.22))
        ctx.addPath(slotPath)
        ctx.fillPath()
    }

    guard let img = ctx.makeImage(),
          let dest = CGImageDestinationCreateWithURL(output as CFURL, UTType.png.identifier as CFString, 1, nil)
    else { exit(1) }
    CGImageDestinationAddImage(dest, img, nil)
    guard CGImageDestinationFinalize(dest) else { exit(1) }
}

for points in [16, 32, 128, 256, 512] {
    let stem = "icon_\(points)x\(points)"
    render(points, to: directory.appendingPathComponent(stem + ".png"))
    render(points * 2, to: directory.appendingPathComponent(stem + "@2x.png"))
}
SWIFT
iconutil -c icns "$WORK/AppIcon.iconset" -o "$RESOURCES_DIR/AppIcon.icns"

if [[ -n "${SIGN_IDENTITY:-}" ]]; then
  echo "==> Signing bundle with Developer ID ($SIGN_IDENTITY)..."
  codesign --force --deep --options runtime --timestamp --sign "$SIGN_IDENTITY" "$BUNDLE_DIR"
else
  echo "==> Ad-hoc codesigning bundle..."
  codesign --force --deep --sign - "$BUNDLE_DIR"
fi
codesign --verify --deep --strict --verbose=2 "$BUNDLE_DIR"

rm -rf "$OUTPUT"
mv "$BUNDLE_DIR" "$OUTPUT"
BUNDLE_DIR="$OUTPUT"

echo "==> Built: $BUNDLE_DIR (v$VERSION)"

if [[ "$INSTALL" == "true" ]]; then
  INSTALL_DIR="$HOME/Applications"
  mkdir -p "$INSTALL_DIR"
  rm -rf "$INSTALL_DIR/$APP_NAME.app"
  cp -R "$BUNDLE_DIR" "$INSTALL_DIR/$APP_NAME.app"
  echo "==> Installed to $INSTALL_DIR/$APP_NAME.app"
fi
