# DeployDeck

[![CI](https://github.com/imsobluu/deploydeck/actions/workflows/ci.yml/badge.svg)](https://github.com/imsobluu/deploydeck/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/imsobluu/deploydeck?label=release)](https://github.com/imsobluu/deploydeck/releases/latest)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](LICENSE-MIT)

A native macOS desktop app and menu bar utility written in Rust for discovering, inspecting, and controlling every local deployment running on your Mac.

Tracks listening TCP processes, Docker/Colima containers, Homebrew services, and user LaunchAgents alongside a persistent SQLite registry, HTTP health checks, crash history, and a quick CLI (`deploydeck status`).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/deploydeck-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/deploydeck-light.png">
    <img src="docs/screenshots/deploydeck-dark.png" alt="DeployDeck running on macOS" width="100%">
  </picture>
</p>

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/deploydeck-menubar.png" alt="DeployDeck macOS Menu Bar utility" width="100%"><br>
      <sub><b>Menu Bar Utility</b> — live active count badge, per-service submenus, and quick restart/stop controls</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/deploydeck-health.png" alt="HTTP Health Checks and Latency Sparklines" width="100%"><br>
      <sub><b>Health Checks & Crash History</b> — HTTP pings, latency sparklines, uptime %, and recovery timeline</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/deploydeck-logs.png" alt="Expanded Worker Pools and Live Log Tailing in Light Mode" width="100%"><br>
      <sub><b>Worker Pools & Live Logs (Light Mode)</b> — grouped worker replicas and 3s auto-tailing log inspector</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/deploydeck-appearance.png" alt="macOS 26 Appearance, Liquid Glass, Theme, and MCP Settings" width="100%"><br>
      <sub><b>Appearance, Liquid Glass & MCP</b> — Auto/Light/Dark, Clear/Tinted glass, 8 accent colors, 5 icon styles, and MCP setup</sub>
    </td>
  </tr>
</table>

## Highlights

- **Auto-discovery across runtimes**: Finds listening TCP processes (ports, bind address, `LAN` exposure warning, PID, CPU/RAM, uptime, CWD, Git repo/branch/commit/dirty state), Docker/Colima containers, Homebrew services, and `~/Library/LaunchAgents`. Separates Apple and IDE background listeners into a **System** view.
- **Framework, HTTP `<title>`, and launcher detection**: Identifies common runtimes and frameworks (`Next.js`, `Vite`, `Nuxt`, `FastAPI`, `Axum`, `Actix`, `PostgreSQL`, `Redis`, etc.), probes local HTTP `<title>` tags, and walks the process tree (`PPID`) to show what launched each service (`Terminal`, `Ghostty`, `VS Code`, `Cursor`, `Claude Code`, `Codex`, `T3 Code`, `Docker`, `launchd`).
- **Smart worker grouping**: Collapses multi-instance worker pools (e.g. multiple ports of the same binary) into an expandable row with aggregated RAM/CPU.
- **Persistent pinned registry (SQLite)**: Pin any discovered service or register a new one with a start command, working directory, URL, health endpoint, tags, and notes so stopped or crashed deployments remain tracked.
- **Lifecycle controls & inspector**: Start, stop, force-kill (`SIGKILL`), restart, open URL, copy URL/port, reveal folder in Finder, inspect process lineage, masked environment variables, and open files, and auto-tail managed stdout/stderr, open `.log` files, LaunchAgent logs, or Docker logs.
- **HTTP health checks & native macOS notifications**: Periodic and on-demand HTTP pings with latency sparklines, uptime percentages, crash/recovery event history, and native macOS Notification Center alerts when pinned deployments crash or fail health checks.
- **Built-in MCP server & CLI**: Expose local deployments, logs, events, and health checks directly to AI coding agents over stdio (`deploydeck mcp`), or print a live summary table with `deploydeck status`.
- **Native macOS design & menu bar mode**: Built in Rust with `tao`, `wry`, `tray-icon`, and AppKit `NSVisualEffectView` vibrancy. Follows macOS Auto/Light/Dark appearance, closes cleanly into the menu bar with a live status badge, supports Launch at Login, and uses ~12 MB RAM at idle.

## Quickstart

### Install with Homebrew (recommended)

```sh
brew install --cask imsobluu/tap/deploydeck
```

This installs `DeployDeck.app` into `/Applications` and links the `deploydeck` CLI (`deploydeck status`, `deploydeck mcp`) onto your `PATH`.

### Or download a pre-built release

Download the latest Universal macOS build (Apple Silicon & Intel) from [GitHub Releases](https://github.com/imsobluu/deploydeck/releases/latest):

1. Open `DeployDeck-*-macos-universal.dmg` and drag `DeployDeck.app` into `Applications`.
2. If macOS Gatekeeper warns on first launch (for ad-hoc signed builds), run:
   ```sh
   xattr -dr com.apple.quarantine /Applications/DeployDeck.app
   ```
   or right-click `DeployDeck.app` → **Open**.

### Build and install from source

Requires macOS 13+ and a [Rust toolchain](https://rustup.rs/).

```sh
git clone https://github.com/imsobluu/deploydeck.git
cd deploydeck

# Build dist/DeployDeck.app
./scripts/bundle-macos.sh

# Or build and install into ~/Applications/DeployDeck.app
./scripts/bundle-macos.sh --install
```

### Run

```sh
# Open the desktop window + menu bar item
open dist/DeployDeck.app

# Start minimized in the menu bar only
dist/DeployDeck.app/Contents/MacOS/deploydeck --tray-only

# Print a live status table in your terminal
dist/DeployDeck.app/Contents/MacOS/deploydeck status
```

### Keyboard shortcuts

| Shortcut | Action |
| :--- | :--- |
| `⌘K` | Focus search |
| `⌘R` | Refresh deployments |
| `⌘N` | Register a new deployment |
| `⌘I` | Toggle inspector pane |
| `↑` / `↓` | Move selection |
| `Esc` | Close sheet, context menu, or inspector |

## Use it with your agent

### Connect via MCP (Model Context Protocol)

DeployDeck ships a built-in stdio MCP server (`deploydeck mcp`). By default it is **read-only** (`list_deployments`, `inspect_deployment`, `get_deployment_logs`, `get_deployment_events`, `check_health`); pass `--allow-control` to also expose `start_deployment`, `stop_deployment`, and `restart_deployment`.

Add it to Claude Code, Codex, Cursor, or T3 Code:

```json
{
  "mcpServers": {
    "deploydeck": {
      "command": "/Users/you/Applications/DeployDeck.app/Contents/MacOS/deploydeck",
      "args": ["mcp"]
    }
  }
}
```

### Develop DeployDeck with an agent

[`AGENTS.md`](AGENTS.md) and [`ARCHITECTURE.md`](ARCHITECTURE.md) document the module layout, IPC contract, build commands, and UI rules:

> Inspect `github.com/imsobluu/deploydeck`. Read `AGENTS.md` and `ARCHITECTURE.md`, then implement a feature and verify with `cargo check` and `cargo run -- status`.

## Data storage

Local state is stored outside the repository under:

- `~/Library/Application Support/DeployDeck/deploydeck.db` — SQLite database (`registry`, `health_checks`, `events`, `settings`)
- `~/Library/Application Support/DeployDeck/logs/` — managed stdout/stderr logs for processes started by DeployDeck

## Documentation

[Architecture](ARCHITECTURE.md) · [Agent Guide](AGENTS.md) · [Contributing](CONTRIBUTING.md)

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
