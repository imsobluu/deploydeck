# DeployDeck

A native macOS desktop app and menu bar utility written in Rust to track, inspect, and control all local deployments running on your Mac.

## Features

- **Auto-Discovery**: Detects listening TCP processes (ports, PID/PPID, CPU/RAM, uptime, CWD, Git repo/branch/commit/dirty status), Docker/Colima containers, Homebrew services, and macOS LaunchAgents. Filters Apple/IDE background listeners into a separate *System / Hidden* view.
- **Smart Grouping**: Automatically groups identical multi-instance workers (e.g. multiple ports of the same binary) with one-click expand/collapse.
- **Saved Deployment Registry (SQLite)**: Pin discovered services or register new ones with custom labels, tags, notes, start commands, URLs, and health endpoints so stopped or crashed deployments stay visible.
- **Lifecycle Controls & Inspector**: Start, stop, force-kill, restart, open URL in browser, reveal folder in Finder, inspect environment variables (with sensitive-value masking), and live-tail managed logs, detected open `.log` files, LaunchAgent logs, or Docker container logs.
- **Health Checks & Crash History**: Periodic HTTP health checks with latency sparklines, uptime percentage, and a persistent event timeline for crashes, stops, starts, and health degradations/recoveries.
- **Native macOS Menu Bar + App**: Stays running in the top menu bar with a live active/attention badge and quick per-deployment submenu (`Open URL`, `Restart`, `Stop`/`Start`, `Inspect`), plus an optional **Launch at Login** toggle and CLI status command.

## Usage

### Build & Bundle `DeployDeck.app`

```bash
./scripts/bundle-macos.sh
# Or build and install to ~/Applications/DeployDeck.app:
./scripts/bundle-macos.sh --install
```

### Run

- **GUI + Menu Bar**: `open dist/DeployDeck.app` (or `open ~/Applications/DeployDeck.app`)
- **Start minimized in Menu Bar only**: `dist/DeployDeck.app/Contents/MacOS/deploydeck --tray-only`
- **Quick CLI status table**: `dist/DeployDeck.app/Contents/MacOS/deploydeck status`

## Data Location

SQLite database and managed process logs are stored in:
`~/Library/Application Support/DeployDeck/`
