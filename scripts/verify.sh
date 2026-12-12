#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> [1/5] Secret & leak scan (gitleaks)"
command -v gitleaks >/dev/null 2>&1 || { echo "FAIL: install gitleaks (brew install gitleaks)" >&2; exit 1; }
gitleaks git --redact --no-banner --no-color .
gitleaks git --staged --redact --no-banner --no-color .
gitleaks dir --redact --no-banner --no-color .

echo "==> [2/5] Shell syntax, inline JS and WebKit checks"
for script in scripts/*.sh; do
  bash -n "$script"
done
if command -v node >/dev/null 2>&1; then
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/deploydeck-ui.XXXXXX")"
  trap 'rm -rf "$TMP_DIR"' EXIT
  node -e '
    const fs = require("fs");
    const html = fs.readFileSync("assets/index.html", "utf8");
    const blocks = [...html.matchAll(/<script(?:\s[^>]*)?>([\s\S]*?)<\/script>/gi)].map(m => m[1]);
    if (!blocks.length) { console.error("No <script> block found"); process.exit(1); }
    fs.writeFileSync(process.argv[1], blocks.join("\n;\n"));
  ' "$TMP_DIR/ui.js"
  node --check "$TMP_DIR/ui.js"
fi
swift scripts/test-ui.swift

echo "==> [3/5] Rust formatting"
cargo fmt --check

echo "==> [4/5] Rust lints"
cargo clippy --locked --all-targets -- -D warnings

echo "==> [5/5] Rust tests & architectural invariants"
cargo test --locked

echo "==> All deploydeck verification gates PASSED."
