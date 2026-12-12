# DeployDeck Architecture

DeployDeck is a Rust binary with three entry points in [src/main.rs](src/main.rs). The desktop app runs an AppKit event loop. `deploydeck status` scans once and prints a table. `deploydeck mcp` serves line-delimited JSON-RPC over stdio. Both command-line modes skip window creation.

## Data flow

```mermaid
flowchart TD
    UI["Embedded HTML in WKWebView"] <-->|IPC| Main["AppKit and tao event loop"]
    Tray["Menu bar and app menus"] <--> Main
    Main <-->|Requests and snapshots| Runtime["Tokio background tasks"]
    CLI["CLI and MCP"] --> Discovery["Discovery and registry matching"]
    CLI -->|MCP| Actions["Control and inspection"]
    CLI -->|MCP| Health["HTTP health and title probes"]
    Runtime --> Updates["Release checks and confirmed updates"]
    Updates --> Releases["GitHub Releases"]
    Runtime --> Discovery
    Runtime --> Health
    Runtime --> Actions
    Discovery <--> DB["SQLite and managed log paths"]
    Actions <--> DB
    Health <--> DB
    Health --> Alerts["Notification Center"]
    Discovery --> Alerts
```

[Models](src/models.rs) define the serializable types. A `Deployment` represents a live service, a saved registration or both. A `DashboardSnapshot` contains the deployments, summary and recent events. The app and menu bar share the latest snapshot through an `Arc`.

## Window and menu bar

The macOS window uses an AppKit sidebar material behind a transparent Wry webview. The custom protocol serves only [assets/index.html](assets/index.html) at `deploydeck://localhost/`. CSS, JavaScript and SVG are embedded. The webview restricts navigation and IPC to the app page. Browser links open externally.

- In `--tray-only` mode DeployDeck creates the window, app menus and webview only when first requested. The Dock icon appears while the window is open. Closing the window hides it and returns to the menu bar. A regular launch keeps the Dock icon available for reopening.
- The [tray](src/tray.rs) rebuilds its native menu only when the displayed state or action targets change. Hidden windows skip dashboard serialization.
- JavaScript sends `{ id, cmd, payload }` through `window.ipc.postMessage`. Rust routes requests through `dispatch_ipc_request` and returns `{ id, ok, data?, error? }` via `window.__deploydeckResolve`. See the [IPC contract](AGENTS.md#ipc-contract) for push events.
- The [dashboard bridge](src/dashboard.rs) sends a full snapshot on first load or when keys change order. Otherwise it sends a revision, new summary, metric updates and any changed rows or events. The webview requests a fresh snapshot if it misses a revision.
- The list patches live metrics in place when the row structure is unchanged. The inspector loads detail on demand and discards late results after a selection change. The visible Logs tab requests up to 300 lines every three seconds.

## Software updates

The [desktop updater](src/updates.rs) checks on startup and every 24 hours, including in menu-bar mode. Manual checks share the same state. A check and an installation cannot run concurrently. The [release client](src/updates/release.rs) compares stable versions by SemVer precedence. It constructs URLs for this repository, rejects API redirects and permits one HTTPS download redirect to a GitHub release CDN. It prefers a Universal ZIP, then a ZIP for the running architecture. A missing archive or checksum file leaves the manual release link available.

Homebrew installations offer the cask upgrade command. For a standalone installation, the user confirms a specific version. Rust chooses the destination and verifies the archive against the exact filename in the release checksum manifest and any GitHub asset digests. The checksum and package come from the same release. For ad-hoc builds, trust in the publisher depends on the GitHub repository.

The [installer](src/updates/install.rs) runs on the blocking pool. It extracts only expected files into a private sibling directory, checks the bundle identity, version, architecture and code signature, and requires the same Apple team for a team-signed installation. It locks the current bundle and checks for changes before an atomic directory exchange. If macOS rejects the launch, it reverses the exchange. If restoration fails, it preserves the backup and reports its path. The old process exits when macOS accepts the launch.

## Discovery and refresh

The app starts the first [scan](src/discovery.rs) on Tokio's blocking pool. It polls every 3.5 seconds with the window open and every 15 seconds in the menu bar. Reopening wakes discovery immediately. Health checks follow their own deadlines. A lock orders refreshes through publication. Checks run separately, with one automatic batch at a time. A completed probe batch updates metadata on the latest snapshot without repeating OS discovery or generating duplicate lifecycle events.

1. Collect TCP listeners with `lsof`. Batch process metrics with `ps` and read working directories and process creation times directly from the macOS kernel. Cache launcher information for 15 seconds, Git status for 20 seconds and framework detection for 60 seconds.
2. In parallel, refresh expired results from `docker ps -a` (6 seconds), `brew services list` (15 seconds) and LaunchAgents (15 seconds). Match plist records to `launchctl list`. Manual refresh invalidates the runtime and launcher caches.
3. Match each registration to at most one live service of the same kind. Processes require a port or command substring and must satisfy **every** configured condition, including the working directory. Other sources use the service reference, falling back to the name only when no reference is saved.
4. Combine a LaunchAgent and a TCP listener when their live PID and kernel start time agree. A wrapper can also match a single direct listening child while its own identity remains valid. The row uses the listener for inspection, the plist for controls and the saved registration for health history. Ambiguous matches and two separately saved registrations remain distinct.
5. Give [discovery commands](src/discovery/command.rs) a shared three-second deadline. A failed probe leaves the last confirmed lifecycle state intact and marks affected registrations as unavailable.
6. Track transitions, distinguish intentional stops from unexpected exits and merge health history. System listeners remain accessible in the System view.

## Health and persistence

[Health checks](src/health.rs) use a four-second timeout and up to eight concurrent requests per batch. Automatic checks require a configured health URL and enabled checks on a running or degraded deployment. The optional local title probe shares one request per port, probes up to six ports per batch, stays on the same origin and reads at most 16 KiB within 800 ms. Its cache is keyed by PID and port. [Notifications](src/notify.rs) honor saved preferences and a per-event cooldown.

[Storage](src/storage.rs) owns a mutex-protected SQLite connection at `~/Library/Application Support/DeployDeck/deploydeck.db`. WAL mode uses a 64-page checkpoint threshold and a 256 KiB journal size target after reset. Active transactions can temporarily exceed that target. Consecutive snapshots share immutable history. Writes invalidate the affected cache entries, and SQLite’s `data_version` detects commits from other connections.

| Table | Contents | Retention |
| --- | --- | --- |
| `registry` | Match rules, launch settings, URLs, tags and notes | Until removed |
| `health_checks` | Status, latency and errors | 120 per key, latest 30 in the dashboard |
| `events` | Lifecycle and health transitions | 400 total, latest 120 in the dashboard |
| `settings` | Notification and probe preferences | Until changed |

## Control and privacy

[Control](src/control.rs) checks the PID, kernel creation time and command before signaling a process. Starting or restarting a local process requires a saved command. DeployDeck validates the configuration before stopping a running process, waits for exit on restart, then runs the command with `/bin/zsh -lc` in a new process group. Docker, Homebrew and LaunchAgent operations use their own command-line tools. Launch at Login uses a user LaunchAgent with `--tray-only`.

[Managed logs](src/control/managed.rs) append to files in the database's sibling `logs/` directory by default. Enabling **Limit managed logs** routes future launches through the macOS `rotatelogs` utility. It keeps two segments of about 5 MiB in a private directory per registration. The logger follows its process even if DeployDeck quits. Existing unlimited logs stay separate.

The inspector limits log reads to 1,000 lines and 256 KiB. It reads process arguments and environment data via `KERN_PROCARGS2`. Sensitive values stay masked unless explicitly revealed in the app.

The [MCP server](src/mcp.rs) omits raw commands and strips credentials, queries and fragments from deployment URLs. Its default tools can read logs and issue health requests that update local history. Only grant trusted clients access. Starting, stopping and restarting require `--allow-control`.
