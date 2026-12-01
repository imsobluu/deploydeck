# DeployDeck

A native macOS desktop app and menu bar utility written in Rust for discovering, inspecting, and controlling every local deployment running on your Mac.

Tracks listening TCP processes, Docker/Colima containers, Homebrew services, and user LaunchAgents alongside a persistent SQLite registry, HTTP health checks, crash history, and a quick CLI (`deploydeck status`).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/deploydeck-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/deploydeck-light.png">
    <img src="docs/screenshots/deploydeck-dark.png" alt="DeployDeck running on macOS" width="100%">
  </picture>
</p>

<p align="center">
  <img src="docs/screenshots/deploydeck-light.png" alt="DeployDeck in macOS Light Mode" width="49%">
  <img src="docs/screenshots/deploydeck-dark.png" alt="DeployDeck in macOS Dark Mode" width="49%">
</p>

## Highlights

- **Auto-discovery across runtimes**: Finds listening TCP processes (ports, bind address, `LAN` exposure warning, PID, CPU/RAM, uptime, CWD, Git repo/branch/commit/dirty state), Docker/Colima containers, Homebrew services, and `~/Library/LaunchAgents`. Separates Apple and IDE background listeners into a **System** view.
- **Smart worker grouping**: Collapses multi-instance worker pools (e.g. multiple ports of the same binary) into an expandable row with aggregated RAM/CPU.
- **Persistent pinned registry (SQLite)**: Pin any discovered service or register a new one with a start command, working directory, URL, health endpoint, tags, and notes so stopped or crashed deployments remain tracked.
- **Lifecycle controls & inspector**: Start, stop, force-kill (`SIGKILL`), restart, open URL, copy URL/port, reveal folder in Finder, inspect masked environment variables and open files, and auto-tail managed stdout/stderr, open `.log` files, LaunchAgent logs, or Docker logs.
- **HTTP health checks & activity timeline**: Periodic and on-demand HTTP pings with latency sparklines, uptime percentages, and crash/recovery event history.
- **Native macOS design & menu bar mode**: Built in Rust with `tao`, `wry`, `tray-icon`, and AppKit `NSVisualEffectView` vibrancy. Follows macOS Auto/Light/Dark appearance, closes cleanly into the menu bar with a live status badge, supports Launch at Login, and uses ~12 MB RAM at idle.

## Quickstart

### Build and install `DeployDeck.app`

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

Give your coding agent this repo—[`AGENTS.md`](AGENTS.md) and [`ARCHITECTURE.md`](ARCHITECTURE.md) document the module layout, IPC contract, build commands, and UI rules.

> Inspect `github.com/imsobluu/deploydeck`. Read `AGENTS.md` and `ARCHITECTURE.md`, then implement issue `#<n>` and verify with `cargo check` and `deploydeck status`.

You can also query your Mac's active deployments from any agent or script without opening the UI:

```sh
~/Applications/DeployDeck.app/Contents/MacOS/deploydeck status
```

## Data storage

Local state is stored outside the repository under:

- `~/Library/Application Support/DeployDeck/deploydeck.db` — SQLite database (`registry`, `health_checks`, `events`)
- `~/Library/Application Support/DeployDeck/logs/` — managed stdout/stderr logs for processes started by DeployDeck

## Roadmap

Open feature issues on GitHub:

- [#1 — HTTP page title & framework detection](https://github.com/imsobluu/deploydeck/issues/1)
- [#2 — Launcher & parent process detection (IDE, terminal, launchd, AI agent)](https://github.com/imsobluu/deploydeck/issues/2)
- [#3 — Native macOS desktop notifications for crashes and health changes](https://github.com/imsobluu/deploydeck/issues/3)
- [#4 — Built-in MCP server for AI coding agents](https://github.com/imsobluu/deploydeck/issues/4)

## Documentation

[Architecture](ARCHITECTURE.md) · [Agent Guide](AGENTS.md) · [Contributing](CONTRIBUTING.md)

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
