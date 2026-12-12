# DeployDeck

[![CI](https://github.com/imsobluu/deploydeck/actions/workflows/ci.yml/badge.svg)](https://github.com/imsobluu/deploydeck/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/imsobluu/deploydeck?label=release)](https://github.com/imsobluu/deploydeck/releases/latest)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](LICENSE-MIT)

DeployDeck shows which services are running on your Mac, what started them and whether they are healthy. Control them from one window or the menu bar.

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

- **Find local services.** See listening ports, network exposure, CPU, memory, working directories and Git state. The System view keeps macOS and IDE helpers separate.
- **Trace a process.** Identify frameworks, local page titles and the app that launched a service. Expand worker groups to inspect individual processes. When a LaunchAgent owns a listener, one row shows its ports and resource use alongside LaunchAgent controls.
- **Keep track of stopped projects.** Pin a deployment or register it with a start command, working directory, health endpoint, tags and notes.
- **Inspect and control services.** Open a URL, reveal a folder, inspect masked environment variables, follow logs or restart a service.
- **Monitor health.** Track latency, recent uptime and crashes. Get macOS notifications when a service fails or recovers.
- **Work from the terminal.** Run `deploydeck status` for a summary or connect an agent over stdio with `deploydeck mcp`.
- **Stay in the menu bar.** Launch at login, follow the system appearance or choose Light or Dark. Menu-bar-only startup defers loading the dashboard until you open the window.

## Quickstart

### Install with Homebrew (recommended)

```sh
brew install --cask imsobluu/tap/deploydeck
```

This installs `DeployDeck.app` into `/Applications` and links the `deploydeck` CLI (`deploydeck status`, `deploydeck mcp`) onto your `PATH`.

### Or download a pre-built release

Download a Universal macOS build for Apple Silicon and Intel from [GitHub Releases](https://github.com/imsobluu/deploydeck/releases/latest). Open the disk image and drag `DeployDeck.app` into Applications. If macOS blocks an ad-hoc signed release, you can build locally from source.

### Build and install from source

Requires macOS 13 or later, Xcode Command Line Tools and a [Rust toolchain](https://rustup.rs/).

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

### Update DeployDeck

The desktop app checks [GitHub Releases](https://github.com/imsobluu/deploydeck/releases) on launch and every 24 hours. The request identifies the app version and sends no deployment details. The CLI and MCP server skip these checks. Choose **Check for Updates…** in either native menu or open **Settings → Software Update** to check manually and read the release notes.

- **Homebrew** users can copy `brew upgrade --cask deploydeck` from Settings when an update is available.
- **Standalone copies** in `/Applications` or `~/Applications` offer **Install and Relaunch…** for compatible releases. DeployDeck asks for confirmation, verifies the download and stages the new app beside the original. If macOS rejects the relaunch, DeployDeck restores the original. The database and logs stay in Application Support.
- **Other locations** link to the release downloads. If a folder is read-only or verification fails, the app reports the problem in Settings.

### Register a local process

Press **⌘N** and enter a port or a distinctive part of the command. If you supply multiple match rules, including a working directory, all must match. Add a trusted start command to enable Start and Restart. DeployDeck runs the saved command in a login shell and never replays the command line it discovered.

### Keyboard shortcuts

| Shortcut | Action |
| :--- | :--- |
| `⌘F` / `⌘K` | Focus search |
| `⌘,` | Open Settings |
| `⌘R` | Refresh deployments |
| `⌘N` | Register a new deployment |
| `⌘I` | Toggle inspector pane |
| `↑` / `↓` | Move selection in the list |
| `→` | Open Inspector tabs or expand a worker group |
| `←` | Return to the parent group or collapse it |
| `Shift-F10` | Open actions for a focused deployment |
| `Esc` | Close sheet, context menu, or inspector |

## Use it with your agent

### Connect via MCP (Model Context Protocol)

In Settings, choose **Copy Config** to copy the path of the running executable for Claude Code, Codex, Cursor or another MCP client.

Only connect trusted clients. The five default tools list and inspect deployments, read logs and events, and run HTTP health checks that write local history. Logs can contain sensitive data. Pass `--allow-control` to enable Start, Stop and Restart as well.

A configuration for an app installed under your home directory looks like this.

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

DeployDeck stores its data outside the repository.

- `~/Library/Application Support/DeployDeck/deploydeck.db` — SQLite database (`registry`, `health_checks`, `events`, `settings`)
- `~/Library/Application Support/DeployDeck/logs/` — stdout and stderr for processes started by DeployDeck

Logs append indefinitely by default. To keep two rotating files of about 5 MiB each per process, enable **Settings → Discovery & General → Limit managed logs**. This applies the next time DeployDeck starts a process. It leaves old logs and external service logs untouched.

## Verify a local build

Run `./scripts/verify.sh` on macOS with Gitleaks installed. The suite covers Rust, the JavaScript bridge, WebKit at two window sizes and an isolated process lifecycle. See [Contributing](CONTRIBUTING.md) for prerequisites and packaging.

## Documentation

[Architecture](ARCHITECTURE.md) · [Agent Guide](AGENTS.md) · [Contributing](CONTRIBUTING.md)

## License

Choose either the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT License](LICENSE-MIT).
