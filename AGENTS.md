# AGENTS.md

Guidance for AI coding agents working on `deploydeck`. See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the full system design.

## Commands

### Fast iteration

- **Fast compile check (use during iteration):** `cargo check`
- **Lint:** `cargo clippy --all-targets`
- **Debug CLI smoke test (verifies discovery + SQLite end-to-end without GUI):** `cargo run -- status`
- Run `swift scripts/test-ui.swift` for the isolated WebKit tests at narrow and wide window sizes.

### Full verification and packaging

- Run `./scripts/verify.sh` before a PR for Gitleaks, inline JS syntax if Node is installed, WebKit checks, formatting, strict Clippy and Rust tests.
- **Release bundle (`dist/DeployDeck.app`):** `./scripts/bundle-macos.sh`
- **Install into `~/Applications/DeployDeck.app`:** `./scripts/bundle-macos.sh --install`

PREFER `cargo check` and `cargo run -- status` during development. AVOID running `./scripts/bundle-macos.sh` (optimized release build) until changes are ready to test in the macOS app bundle.

## Layout & Module Boundaries

Single Rust binary crate (`src/`) with an embedded single-file frontend (`assets/index.html` via `include_str!`):

- `src/models.rs` — Pure serializable domain types (`Deployment`, `DashboardSnapshot`, `RegistryEntry`, `HealthSummary`, `InspectionDetails`, etc.). No I/O or platform code.
- `src/storage.rs` — SQLite persistence (`rusqlite`, bundled) under `~/Library/Application Support/DeployDeck/deploydeck.db`. Tables: `registry`, `health_checks`, `events`, `settings`. Owns `Mutex<Connection>`.
- `src/notify.rs` — Native macOS Notification Center alerts (`osascript`) with 60s per-event cooldown and SQLite-backed preferences (`notifications_enabled`, `notifications_pinned_only`, `http_title_probe_enabled`).
- `src/discovery.rs` — Read-only OS/runtime probing (`lsof`, `ps`, `git`, `docker`, `brew services`, `launchctl` / `~/Library/LaunchAgents`), process-tree launcher classification, framework detection, noise classification, registry reconciliation, and short-TTL caching. Never mutates processes.
- [src/discovery/command.rs](src/discovery/command.rs) — Bounded subprocess capture. Respect the shared scan deadline and keep a failed probe distinct from a healthy empty result.
- `src/health.rs` — Async HTTP health checks and lightweight `GET /` HTML `<title>` probes (`reqwest` with `rustls-tls`), transition detection (`health_degraded` / `health_recovered`), desktop alert triggers, and result persistence via `Storage`.
- `src/control.rs` — All side effects: starting/stopping/restarting processes, Docker containers, Homebrew services, and LaunchAgents; managed log capture; env/open-file inspection; `open_url` / `reveal_path`; Login Item plist management.
- [src/control/managed.rs](src/control/managed.rs) — Appends logs by default. Opt-in rotation uses separate files and must preserve pre-existing logs.
- [src/dashboard.rs](src/dashboard.rs) — Serializes full snapshots and changes since the last visible revision.
- [src/updates.rs](src/updates.rs) — Desktop update state. [Release downloads](src/updates/release.rs) use GitHub and SHA-256. The [standalone installer](src/updates/install.rs) stages, verifies and swaps app bundles on the blocking pool.
- `src/mcp.rs` — Built-in stdio JSON-RPC 2.0 MCP server (`deploydeck mcp`, optional `--allow-control` for start/stop/restart).
- `src/tray.rs` — macOS menu bar icon (`tray-icon`) and dynamic `muda` menu generation with signature-based diffing to avoid rebuilding the menu on unchanged ticks.
- `src/main.rs` — Event loop (`tao`), webview (`wry`) custom protocol (`deploydeck://localhost/`), AppKit vibrancy (`NSVisualEffectView`) & appearance sync, Tokio background poll/health/title loop, IPC dispatch (`handle_ipc_message`), CLI `status` mode, and `mcp` mode.
- `assets/index.html` — Self-contained HTML/CSS/JS UI using Apple macOS HIG styling and `window.ipc.postMessage` RPC.
- [scripts/build-release.sh](scripts/build-release.sh) — Builds locked release binaries and remaps local compiler paths.
- [scripts/bundle-macos.sh](scripts/bundle-macos.sh) — Packages the app and verifies its signature. [scripts/package-dmg.sh](scripts/package-dmg.sh) creates architecture-specific archives.

Keep dependencies acyclic. `models` has no dependencies on other modules. Storage and read-only discovery support health checks and controls. The event loop coordinates the app, tray and dashboard.

## IPC Contract

- Requests from JS: `window.ipc.postMessage(JSON.stringify({ id, cmd, payload }))`.
- Responses from Rust: `window.__deploydeckResolve({ id, ok, data?, error? })`.
- Rust pushes full state via `window.__deploydeckSnapshot(DashboardSnapshot)`. The `get_snapshot` command uses the same push and returns an acknowledgment.
- Apply `window.__deploydeckPatch(patch)` only to its base revision. Request full state if a revision is missing.
- Reopening calls `window.__deploydeckResume(key)`. Native menu shortcuts use `window.__deploydeckMenu(command)`.
- The desktop app pushes `window.__deploydeckUpdate(status)`. `get_update_status` and `check_for_updates` return that same shape. `install_update` accepts only the confirmed version. Rust chooses the download and installation paths.
- When adding a new IPC command, register it in `dispatch_ipc_request` in `src/main.rs` and handle errors by returning `anyhow::Result<Value>` (do not panic inside the async handler).

## Invariants & Conventions

1. **Keep the UI thread non-blocking**: Run subprocess discovery (`lsof`, `ps`, `docker`, `brew`, `git`), log reads, and start/stop commands on Tokio's blocking pool (`tokio::task::spawn_blocking`), never on the `tao` event loop thread.
2. **macOS `PATH` augmentation**: GUI `.app` bundles launch with a minimal `PATH`. Always invoke external tools (`brew`, `docker`, `colima`, `git`, etc.) through `discovery::run_cmd` or with `discovery::augmented_path()`.
3. **No external runtime assets**: `assets/index.html` must stay self-contained (inline CSS, JS, and SVG icons; no CDN links or external fonts).
4. **Apple macOS HIG**:
   - Preserve transparent `html`/`body`/`.app` backgrounds and translucent `.sidebar` so the native `NSVisualEffectView` shines through.
   - Support all three appearance modes (`system`, `light`, `dark`) and keep `set_appearance` synced with `NSWindow.setAppearance`.
   - Use Apple semantic system colors and SF-style monoline SVGs—avoid raw Unicode/emoji button glyphs.
   - Test split-pane responsiveness when the right Inspector is open (`@container` breakpoints on `.canvas-pane`).
5. Keep discovery independent of slow HTTP checks. Apply probe results through `Refresh::Metadata` on the latest snapshot.
6. Include the selected `pid` and `started_at` with control, inspection and log requests. Send explicit `null` values when absent. Only use saved start commands to launch local processes.
7. **Sensitive env masking**: Never reveal secret environment variables by default; keep `is_sensitive_env_key` in `src/control.rs` conservative.
8. **Rust hygiene**: Avoid `.unwrap()` on fallible OS/IPC inputs; prefer `anyhow::Result` or graceful fallbacks. Check that `cargo check` produces zero new warnings.
9. **Updates** require explicit confirmation before installation. Keep checks out of CLI and MCP sessions. Test replacements against disposable bundles and keep checksum, signature and rollback checks intact.

## This repo is public

Everything pushed stays in public git history. Before committing, scan staged changes for personal paths, local project names, tokens, or secrets:

```sh
git diff --cached | grep -nE '/Users/[^/]+/(Downloads|Desktop|Documents)|gho_|sk-|Bearer |\.ts\.net' || true
```

Keep these out of commits and docs:
- Real home directory paths or personal machine names (use `/Users/dev/...` or `/Users/you/...` in examples).
- Private service names, tokens, credentials, or local `.db` / `.log` files.
- Conversation history or internal scratch notes in code comments or commit messages.
