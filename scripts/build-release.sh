#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# file!() and panic locations can retain absolute build paths even after strip.
# Encoded flags keep paths with spaces intact and preserve caller-supplied flags.
if [[ -z "${CARGO_ENCODED_RUSTFLAGS+x}" && -n "${RUSTFLAGS:-}" ]]; then
  read -r -a flags <<< "$RUSTFLAGS"
  CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; echo "${flags[*]}")"
fi
for mapping in "$HOME=/home" "${CARGO_HOME:-$HOME/.cargo}/registry=/registry" "$PWD=/src"; do
  CARGO_ENCODED_RUSTFLAGS="${CARGO_ENCODED_RUSTFLAGS:+$CARGO_ENCODED_RUSTFLAGS$'\x1f'}--remap-path-prefix=$mapping"
done
export CARGO_ENCODED_RUSTFLAGS

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
case "${1:-}" in
  --universal)
    cargo build --locked --release --target aarch64-apple-darwin
    cargo build --locked --release --target x86_64-apple-darwin
    mkdir -p "$TARGET_DIR/universal"
    lipo -create \
      "$TARGET_DIR/aarch64-apple-darwin/release/deploydeck" \
      "$TARGET_DIR/x86_64-apple-darwin/release/deploydeck" \
      -output "$TARGET_DIR/universal/deploydeck"
    lipo "$TARGET_DIR/universal/deploydeck" -verify_arch arm64 x86_64
    ;;
  "") cargo build --locked --release ;;
  *) echo "Usage: $0 [--universal]" >&2; exit 1 ;;
esac
