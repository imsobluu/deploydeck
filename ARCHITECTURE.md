# DeployDeck Architecture

DeployDeck is a single-binary native macOS application written in Rust. It pairs a native AppKit window and menu bar item (`tao` + `muda` + `tray-icon` + `objc2-app-kit`) with a transparent `WKWebView` (`wry`) serving an embedded HTML/CSS/JS UI over a custom `deploydeck://` protocol.

## System Overview

```text
+-----------------------------------------------------------------------+
|  macOS Event Loop (tao) & AppKit Layer (src/main.rs, src/tray.rs)     |
|  - NSWindow + NSVisualEffectView (Sidebar vibrancy)                   |
|  - NSWindow appearance sync (Auto / Light / Dark)                     |
|  - Menu bar status item & dynamic NSMenu (tray-icon + muda)           |
|  - WKWebView (wry) <-> JSON-RPC IPC <-> assets/index.html             |
+---------------------------------+-------------------------------------+
                                  |
                  Tokio multi-threaded runtime
          +-----------------------+-----------------------+
          v                       v                       v
+-------------------+   +-------------------+   +-------------------+
| DiscoveryEngine   |   | HealthEngine      |   | Control & Inspect |
| (src/discovery.rs)|   | (src/health.rs)   |   | (src/control.rs)  |
| - lsof / ps / git |   | - reqwest (rustls)|   | - start/stop/kill |
| - docker / colima |   | - transition diff |   | - managed logs    |
| - brew services   |   | - latency history |   | - env & open files|
| - launchctl/plist |   |                   |   | - LaunchAtLogin   |
+---------+---------+   +---------+---------+   +---------+---------+
          |                       |                       |
          +-----------------------+-----------------------+
                                  v
                     +-------------------------+
                     | Storage (src/storage.rs)|
                     | SQLite (rusqlite)       |
                     | ~/Library/Application   |
                     | Support/DeployDeck/     |
                     +-------------------------+
```

## Module Responsibilities

### `src/models.rs`
Defines the shared serializable contract between backend subsystems and the frontend UI:
- `DeploymentSource`: `Process`, `Docker`, `Brew`, `Launchd`
- `DeploymentStatus`: `Running`, `Stopped`, `Crashed`, `Degraded`, `Error`
- `Deployment`: unified row representing either a live discovered service, a pinned registry entry, or a reconciled combination of both.
- `DashboardSnapshot`: full state frame (`summary`, `deployments`, `events`) pushed to the webview and menu bar on each scan.

### `src/discovery.rs`
Runs on a background ticker (~3.5s) and on manual refresh via `tokio::task::spawn_blocking`:
1. **Listening TCP processes**: Runs `lsof -nP -iTCP -sTCP:LISTEN` to gather listening PIDs and bind endpoints (`127.0.0.1`, `0.0.0.0`, `*`, `::`), then enriches them in batch with `ps` (PPID, RSS, `%cpu`, elapsed uptime, full command), `lsof -a -d cwd` (working directory), and `git rev-parse` / `git status --porcelain` (repo name, branch, short commit, dirty state).
2. **Noise classification**: Separates macOS daemons and IDE background helpers (`ControlCenter`, `rapportd`, Electron helpers, etc.) via `is_system_noise` so developer services stay front and center while system listeners remain inspectable under **System**.
3. **Runtime probes (cached with short TTLs)**:
   - Docker / Colima containers (`docker ps -a`, `docker stats`)
   - Homebrew services (`brew services list`)
   - User LaunchAgents (`~/Library/LaunchAgents/*.plist` + `launchctl list`)
4. **Registry reconciliation**: Matches pinned SQLite `RegistryEntry` rows against live discoveries by `service_ref`, `match_port`, `match_cmd`, and `match_cwd`. Detects unexpected transitions from `running` to `stopped` and marks pinned deployments as `crashed`, recording an event in SQLite.

### `src/storage.rs`
Manages a bundled SQLite database in WAL mode at `~/Library/Application Support/DeployDeck/deploydeck.db`:
- `registry`: pinned/registered deployments (name, match rules, start command, CWD, URL, health URL, interval, tags, notes).
- `health_checks`: recent HTTP probe results (status code, latency ms, ok/error, timestamp) pruned per deployment.
- `events`: lifecycle and health transition log (`started`, `stopped`, `restarted`, `crashed`, `health_degraded`, `health_recovered`).
- `settings`: key-value user preferences (`notifications_enabled`, `notifications_pinned_only`, `http_title_probe_enabled`).

### `src/health.rs` & `src/notify.rs`
Uses `reqwest` (`rustls-tls`) to run periodic and on-demand HTTP health checks and lightweight `GET /` HTML `<title>` probes (capped at 16 KB, 800 ms timeout, cached per `(pid, port)`). Computes rolling uptime percentage, records `health_degraded` / `health_recovered` events on state transitions, and dispatches debounced native macOS Notification Center alerts via `src/notify.rs`.

### `src/mcp.rs`
Implements a line-delimited JSON-RPC 2.0 MCP server over stdio (`deploydeck mcp`). Exposes read-only tools (`list_deployments`, `inspect_deployment`, `get_deployment_logs`, `get_deployment_events`, `check_health`) by default, and gates mutating lifecycle tools (`start_deployment`, `stop_deployment`, `restart_deployment`) behind `--allow-control`.

### `src/control.rs`
Handles all mutating operations and deep inspection:
- **Start / Stop / Restart**: Dispatches by `DeploymentSource` (`sh -lc` with managed log redirection to `~/Library/Application Support/DeployDeck/logs/<key>.log` for processes; `docker start/stop/restart`; `brew services`; `launchctl kickstart/bootout`).
- **Inspector data**: Reads process environment via `ps eww` (masking sensitive keys like `*TOKEN*`, `*SECRET*`, `*KEY*`, `*PASSWORD*`), open files and `.log` paths via `lsof`, LaunchAgent stdout/stderr plist paths, and `docker logs`.
- **Launch at Login**: Writes/removes a user LaunchAgent plist (`com.deploydeck.app.plist`) pointing to the persistent executable with `--tray-only`.

### `src/tray.rs`
Builds the monochrome template menu bar icon and dynamic `muda` menu. Computes a `menu_signature` string over the active counts and top deployments so the native `NSMenu` is only rebuilt when visible state actually changes.

### `src/main.rs` & `assets/index.html`
- **Native macOS chrome**: Configures a borderless transparent titlebar with full-size content view, attaches an `NSVisualEffectView` (`NSVisualEffectMaterial::Sidebar`, `BehindWindow` blending) beneath a transparent `WKWebView`, and exposes `set_appearance` to keep AppKit `NSWindow.appearance` in sync with `Auto | Light | Dark`.
- **Background lifecycle**: Closing the window hides it (`window.set_visible(false)`) so DeployDeck remains active in the menu bar; clicking the Dock icon (`Event::Reopen`) or menu bar restores it.
- **CLI mode**: Invoking `deploydeck status` (or `list` / `--cli`) skips the GUI event loop entirely, runs a single `DiscoveryEngine::scan()`, prints a formatted table, and exits.
