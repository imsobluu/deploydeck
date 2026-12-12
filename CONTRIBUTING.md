# Contributing to DeployDeck

Thanks for your interest in contributing to DeployDeck!

## Before Opening a Pull Request

- **Issues first for new features**: Please open an issue (or comment on an existing one) before investing time in a large feature or architectural change so we can align on scope and UX.
- **Small fixes welcome**: Bug fixes, typo corrections, and targeted improvements can go straight to a PR.
- **AI-assisted contributions**: Coding agents are welcome here—see [`AGENTS.md`](AGENTS.md) for the repo's exact build commands, invariants, and public-repo hygiene checks. Please test your changes locally on macOS and keep PR descriptions concise and accurate to what was verified.

## Local Development

### Prerequisites
- macOS 13 or later
- Rust toolchain (`rustup`)
- Xcode Command Line Tools (`xcode-select --install`)
- Gitleaks (`brew install gitleaks`) for the verification suite
- Optional Node.js for an extra inline JavaScript syntax check

### Workflow

Read the [architecture](ARCHITECTURE.md) and [agent guide](AGENTS.md) before changing discovery, process controls or the native bridge.

```sh
# Fast compile check
cargo check

# Lint
cargo clippy --all-targets

# Verify live discovery + SQLite via CLI (no GUI launch)
cargo run -- status

# Run the same verification suite as CI, including the WebKit tests
./scripts/verify.sh

# Build and launch the macOS app bundle
./scripts/bundle-macos.sh
open dist/DeployDeck.app
```

## Guidelines

- Keep `assets/index.html` self-contained (no external CDN dependencies) and aligned with Apple's macOS Human Interface Guidelines across both Light and Dark appearances.
- Keep subprocess and disk work off the `tao` UI thread (use `tokio::task::spawn_blocking`).
- Never commit personal file paths, tokens, local SQLite databases, or `dist/` build outputs.

## Releases & Optional Code Signing

For a local distribution check, run `./scripts/package-dmg.sh` after bundling. The script checks the executable architecture, version and signature before writing the disk image, ZIP and checksums to `dist/release/`. The [build script](scripts/build-release.sh) uses the Cargo lockfile and remaps local source paths in the executable.

Pushing a semver tag matching `Cargo.toml` (`git tag v0.1.0 && git push origin v0.1.0`) triggers [`.github/workflows/release.yml`](.github/workflows/release.yml), which builds a Universal macOS binary (`arm64` + `x86_64`), packages `.dmg`, `.zip`, and `SHA256SUMS.txt`, and publishes a GitHub Release.

By default, releases are ad-hoc signed. To enable Apple Developer ID signing and notarization automatically, add these repository secrets in GitHub:

- `APPLE_CERTIFICATE_BASE64` — base64-encoded Developer ID Application `.p12`
- `APPLE_CERTIFICATE_PASSWORD` — password for the `.p12`
- `APPLE_SIGNING_IDENTITY` — e.g. `Developer ID Application: Your Name (TEAMID)`
- `APPLE_ID` — Apple ID email (for `notarytool`)
- `APPLE_APP_SPECIFIC_PASSWORD` — app-specific password (for `notarytool`)
- `APPLE_TEAM_ID` — 10-character Apple Team ID

To also auto-bump [`imsobluu/homebrew-tap`](https://github.com/imsobluu/homebrew-tap) on each release, add:

- `HOMEBREW_TAP_TOKEN` — fine-grained GitHub PAT with `Contents: Read and write` access on `imsobluu/homebrew-tap`

## Licensing

By contributing to DeployDeck, you agree that your contributions will be dual-licensed under both the [MIT License](LICENSE-MIT) and the [Apache License, Version 2.0](LICENSE-APACHE).
