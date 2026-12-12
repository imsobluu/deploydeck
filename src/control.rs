pub mod managed;
use crate::discovery::{
    augmented_path, login_plist_path, process_started_at, run_cmd, DiscoveryEngine,
    LOGIN_PLIST_LABEL,
};
use crate::models::{
    Deployment, DeploymentSource, DeploymentStatus, EnvVarItem, InspectionDetails, LogSource,
    LogsResponse,
};
use crate::storage::Storage;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_LOG_BYTES: usize = 256 * 1024;
pub fn set_launch_at_login(enabled: bool) -> Result<bool> {
    let plist_path = login_plist_path().context("could not resolve home directory")?;
    update_login_plist(&plist_path, enabled)
}

fn update_login_plist(plist_path: &Path, enabled: bool) -> Result<bool> {
    if enabled {
        let exe = resolve_persistent_executable()?;
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--tray-only</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
</dict>
</plist>
"#,
            label = LOGIN_PLIST_LABEL,
            exe = xml_escape(&exe.to_string_lossy()),
        );
        let temporary = plist_path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        if let Err(error) = file
            .write_all(plist.as_bytes())
            .and_then(|_| std::fs::rename(&temporary, plist_path))
        {
            let _ = std::fs::remove_file(&temporary);
            return Err(error.into());
        }
        Ok(true)
    } else {
        // A RunAtLoad-only job has no further triggers this session. Unloading
        // it here could terminate this app before the setting is saved.
        match std::fs::remove_file(plist_path) {
            Ok(()) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

fn resolve_persistent_executable() -> Result<PathBuf> {
    if let Some(home) = dirs::home_dir() {
        let user_app = home.join("Applications/DeployDeck.app/Contents/MacOS/deploydeck");
        if user_app.exists() {
            return Ok(user_app);
        }
    }
    let sys_app = PathBuf::from("/Applications/DeployDeck.app/Contents/MacOS/deploydeck");
    if sys_app.exists() {
        return Ok(sys_app);
    }
    std::env::current_exe().context("failed to determine current executable path")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn browser_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url.trim()).context("Invalid URL")?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        bail!("Enter an HTTP or HTTPS URL");
    }
    Ok(parsed)
}

// URLs can also carry credentials in user info, query strings and fragments.
pub fn public_url(raw: &str) -> Option<String> {
    let mut url = browser_url(raw).ok()?;
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

pub fn open_url(url: &str) -> Result<()> {
    let url = browser_url(url)?;
    run_checked("/usr/bin/open", &[url.as_str()])
}

pub fn reveal_path(path: &str) -> Result<()> {
    let p = Path::new(path);
    if !p.is_absolute() || !p.exists() {
        bail!("Path does not exist: {}", path);
    }
    // Reveal files and app bundles without launching them.
    if p.is_file()
        || p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        run_checked("/usr/bin/open", &["-R", path])
    } else {
        run_checked("/usr/bin/open", &["-a", "Finder", path])
    }
}

fn service_name(dep: &Deployment) -> Result<&str> {
    let name = dep.service_ref.as_deref().unwrap_or(&dep.name).trim();
    if name.is_empty() || name.starts_with('-') || name.contains(char::is_whitespace) {
        bail!("Invalid service name");
    }
    Ok(name)
}

fn launch_agent_path(dep: &Deployment) -> Result<&str> {
    let plist = dep
        .service_ref
        .as_deref()
        .context("Missing plist path for LaunchAgent")?;
    let path = Path::new(plist);
    if !path.is_absolute() || path.extension().is_none_or(|ext| ext != "plist") {
        bail!("Invalid LaunchAgent path");
    }
    Ok(plist)
}

fn current_pid(dep: &Deployment) -> Option<u32> {
    let pid = dep.pid?;
    let expected = dep.started_at.as_deref()?;
    (process_started_at(pid)?.to_rfc3339() == expected).then_some(pid)
}

// A service can take a few seconds to open its first socket. Protect that
// window against duplicate Start clicks without blocking a deliberate Restart
// or depending on the lifetime of a shell wrapper.
const STARTUP_WINDOW: Duration = Duration::from_secs(5);
static STARTING: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

struct Startup(String, Instant);

impl Startup {
    fn reserve(key: &str, restart: bool) -> Result<Self> {
        let mut starts = STARTING.lock().unwrap_or_else(|e| e.into_inner());
        starts.retain(|(_, at)| at.elapsed() < STARTUP_WINDOW);
        if !restart && starts.iter().any(|(k, _)| k == key) {
            bail!("A start command is already in progress for this deployment.");
        }
        let now = Instant::now();
        starts.push((key.into(), now));
        Ok(Self(key.into(), now))
    }

    fn release(&self) -> bool {
        let mut starts = STARTING.lock().unwrap_or_else(|e| e.into_inner());
        let old_len = starts.len();
        starts.retain(|(key, at)| *key != self.0 || *at != self.1);
        starts.len() < old_len
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        self.release();
    }
}

fn signal_process(dep: &Deployment, force: bool) -> Result<i32> {
    let pid = dep
        .pid
        .and_then(|n| i32::try_from(n).ok())
        .filter(|&n| n > 1 && n as u32 != std::process::id())
        .context("No valid running process selected")?;
    // Selection can outlive a process. Check its identity again before signaling.
    let current = run_cmd(
        "/bin/ps",
        &["-ww", "-p", &pid.to_string(), "-o", "command="],
    )
    .context("Process exited. Refresh the deployment list.")?;
    let mut starts = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    if current.trim().is_empty()
        || Some(current.trim()) != dep.command.as_deref().map(str::trim)
        || current_pid(dep).is_none()
    {
        bail!("Process changed. Refresh the deployment list.");
    }
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: Only positive, single-process IDs validated above are sent to kill.
    if unsafe { libc::kill(pid, sig) } == -1 {
        return Err(io::Error::last_os_error()).context("Failed to stop process");
    }
    starts.retain(|(key, _)| *key != dep.key);
    Ok(pid)
}

fn wait_for_exit(pid: i32) -> Result<()> {
    let start = Instant::now();
    loop {
        // SAFETY: Signal zero only tests existence of the validated process.
        if unsafe { libc::kill(pid, 0) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            return Err(error).context("Could not check process status");
        }
        if start.elapsed() >= Duration::from_millis(3500) {
            bail!("PID {} is still running. No replacement was started.", pid);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start_process(
    dep: &Deployment,
    storage: &Arc<Storage>,
    discovery: &DiscoveryEngine,
    restart: bool,
) -> Result<String> {
    if !restart && dep.pid.is_some() {
        bail!("{} is already running", dep.name);
    }
    if dep.pid.is_none() && dep.status == DeploymentStatus::Error {
        bail!("Process state is unknown. Refresh before starting another instance.");
    }
    // A snapshot may predate a concurrent edit or deletion. Never stop an
    // existing service for a command that is no longer saved.
    let log_id = dep
        .registry_id
        .as_deref()
        .context("Save a start command before starting or restarting this process.")?;
    let saved = storage
        .get_registry(log_id)?
        .filter(|entry| {
            entry.source == DeploymentSource::Process
                && entry.start_cmd == dep.start_cmd
                && entry
                    .cwd
                    .as_ref()
                    .is_none_or(|cwd| Some(cwd) == dep.cwd.as_ref())
        })
        .context("Registration changed. Refresh the deployment list.")?;
    // ps joins argv with spaces. Its output is neither a command line nor trusted shell input.
    let start_cmd = saved
        .start_cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .context("Save a start command before starting or restarting this process.")?;
    let cwd = saved
        .cwd
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .context("Missing working directory")?;
    if !cwd.is_absolute() || !cwd.is_dir() {
        bail!("Working directory is unavailable: {}", cwd.display());
    }

    let runtime =
        tokio::runtime::Handle::try_current().context("Deployment runtime unavailable")?;
    let mut startup = if restart && dep.pid.is_some() {
        None
    } else {
        Some(Startup::reserve(&dep.key, restart)?)
    };
    let mut log_file = managed::open(storage, log_id)?;
    let mut cmd = Command::new("/bin/zsh");
    cmd.args(["-lc", start_cmd])
        .current_dir(&cwd)
        .env("PATH", augmented_path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file.try_clone()?))
        .stderr(Stdio::from(log_file.try_clone()?))
        .process_group(0);

    // Validate the entire launch configuration before stopping a working service.
    if restart && dep.pid.is_some() {
        let pid = signal_process(dep, false)?;
        discovery.mark_intentional_stop(&dep.key);
        wait_for_exit(pid)?;
        startup = Some(Startup::reserve(&dep.key, true)?);
    }
    // Do not copy shell commands (which can contain credentials) into logs or errors.
    let _ = writeln!(
        log_file,
        "\n=== [DeployDeck] Starting '{}' at {} ===",
        dep.name,
        Utc::now().to_rfc3339()
    );
    // Reap children on the shared Tokio runtime. Dropping the runtime should
    // leave the service running, so retain the default kill_on_drop(false).
    let mut child = tokio::process::Command::from(cmd)
        .spawn()
        .context("Failed to spawn start command")?;
    let pid = child.id().context("Missing deployment PID")?;
    let (verb, kind) = if restart {
        ("Restarted", "restarted")
    } else {
        ("Started", "started")
    };
    let msg = format!("{} {} (PID {})", verb, dep.name, pid);
    let _ = storage.record_event(&dep.key, &dep.name, kind, &msg);
    let st = Arc::clone(storage);
    let name = dep.name.clone();
    runtime.spawn(async move {
        let status = child.wait().await;
        let Some(startup) = startup else { return };
        if let Some(code) = status
            .ok()
            .and_then(|status| status.code())
            .filter(|&code| code != 0)
        {
            if startup.1.elapsed() < STARTUP_WINDOW && startup.release() {
                tokio::task::spawn_blocking(move || {
                    let message = format!(
                        "Start command exited with status {code}. Check the deployment logs."
                    );
                    let _ = st.record_event(&startup.0, &name, "start_failed", &message);
                });
            }
        }
    });
    Ok(msg)
}

pub fn start_deployment(
    dep: &Deployment,
    storage: &Arc<Storage>,
    discovery: &Arc<DiscoveryEngine>,
) -> Result<String> {
    match dep.source {
        DeploymentSource::Docker => {
            let name = service_name(dep)?;
            run_checked("docker", &["start", name])?;
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "started", "Started Docker container");
            Ok(format!("Started container {}", name))
        }
        DeploymentSource::Brew => {
            let name = service_name(dep)?;
            run_checked("brew", &["services", "start", name])?;
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "started", "Started Homebrew service");
            Ok(format!("Started brew service {}", name))
        }
        DeploymentSource::Launchd => {
            let plist = launch_agent_path(dep)?;
            run_checked("/bin/launchctl", &["load", "-w", plist])?;
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(&dep.key, &dep.name, "started", "Loaded LaunchAgent");
            Ok(format!("Loaded LaunchAgent {}", dep.name))
        }
        DeploymentSource::Process => start_process(dep, storage, discovery, false),
    }
}

pub fn stop_deployment(
    dep: &Deployment,
    force: bool,
    storage: &Arc<Storage>,
    discovery: &Arc<DiscoveryEngine>,
) -> Result<String> {
    match dep.source {
        DeploymentSource::Docker => {
            let name = service_name(dep)?;
            let sub = if force { "kill" } else { "stop" };
            run_checked("docker", &[sub, name])?;
            discovery.mark_intentional_stop(&dep.key);
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "stopped", "Stopped Docker container");
            Ok(format!("Stopped container {}", name))
        }
        DeploymentSource::Brew => {
            let name = service_name(dep)?;
            run_checked("brew", &["services", "stop", name])?;
            discovery.mark_intentional_stop(&dep.key);
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "stopped", "Stopped Homebrew service");
            Ok(format!("Stopped brew service {}", name))
        }
        DeploymentSource::Launchd => {
            let plist = launch_agent_path(dep)?;
            run_checked("/bin/launchctl", &["unload", plist])?;
            discovery.mark_intentional_stop(&dep.key);
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(&dep.key, &dep.name, "stopped", "Unloaded LaunchAgent");
            Ok(format!("Unloaded LaunchAgent {}", dep.name))
        }
        DeploymentSource::Process => {
            let pid = signal_process(dep, force)?;
            discovery.mark_intentional_stop(&dep.key);
            let msg = if force {
                format!("Force killed PID {}", pid)
            } else {
                format!("Sent SIGTERM to PID {}", pid)
            };
            let _ = storage.record_event(&dep.key, &dep.name, "stopped", &msg);
            Ok(msg)
        }
    }
}

pub fn restart_deployment(
    dep: &Deployment,
    storage: &Arc<Storage>,
    discovery: &Arc<DiscoveryEngine>,
) -> Result<String> {
    match dep.source {
        DeploymentSource::Docker => {
            let name = service_name(dep)?;
            run_checked("docker", &["restart", name])?;
            discovery.mark_intentional_stop(&dep.key);
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(
                &dep.key,
                &dep.name,
                "restarted",
                "Restarted Docker container",
            );
            Ok(format!("Restarted container {}", name))
        }
        DeploymentSource::Brew => {
            let name = service_name(dep)?;
            run_checked("brew", &["services", "restart", name])?;
            discovery.mark_intentional_stop(&dep.key);
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(
                &dep.key,
                &dep.name,
                "restarted",
                "Restarted Homebrew service",
            );
            Ok(format!("Restarted brew service {}", name))
        }
        DeploymentSource::Launchd => {
            let plist = launch_agent_path(dep)?;
            if dep.pid.is_some() {
                run_checked("/bin/launchctl", &["unload", plist])?;
                discovery.mark_intentional_stop(&dep.key);
            }
            run_checked("/bin/launchctl", &["load", "-w", plist])?;
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(&dep.key, &dep.name, "restarted", "Restarted LaunchAgent");
            Ok(format!("Restarted LaunchAgent {}", dep.name))
        }
        DeploymentSource::Process => start_process(dep, storage, discovery, true),
    }
}

// Keep only the log IDs reported by recent inspections, never environment values.
// The GUI polls these IDs every three seconds. Refresh process file descriptors
// periodically instead of spawning lsof on every tail read.
struct InspectedLogs {
    key: String,
    pid: Option<u32>,
    started_at: Option<String>,
    ids: Vec<(String, LogIdentity)>,
    fetched: Instant,
}
static INSPECTED_LOGS: Mutex<VecDeque<InspectedLogs>> = Mutex::new(VecDeque::new());

#[derive(Copy, Clone, PartialEq, Eq)]
enum LogIdentity {
    File(u64, u64),
    Docker,
}

impl LogIdentity {
    fn for_source(id: &str) -> Option<Self> {
        if id.starts_with("docker:") {
            return Some(Self::Docker);
        }
        let metadata = std::fs::symlink_metadata(id.strip_prefix("file:")?).ok()?;
        metadata
            .is_file()
            .then_some(Self::File(metadata.dev(), metadata.ino()))
    }
}

fn log_sources(dep: &Deployment, storage: &Storage) -> (Vec<LogSource>, Vec<String>) {
    let mut sources = Vec::<LogSource>::new();
    let mut add_file = |path: &str, label: Option<&str>| {
        let file = Path::new(path);
        if !file.is_absolute() || sources.iter().any(|s| s.path.as_deref() == Some(path)) {
            return;
        }
        let name = file.file_name().and_then(|s| s.to_str()).unwrap_or(path);
        sources.push(LogSource {
            id: format!("file:{}", path),
            label: label.unwrap_or(name).to_string(),
            kind: "file".to_string(),
            path: Some(path.to_string()),
        });
    };

    let managed = storage.managed_log_path(dep.registry_id.as_deref().unwrap_or(&dep.key));
    let rolling = managed::rolling_path(&managed);
    let prefer_rolling = storage.get_bool_setting(managed::LIMIT_SETTING, false);
    let mut paths = [
        (&managed, "DeployDeck Managed Log"),
        (&rolling, "DeployDeck Rolling Log"),
    ];
    if prefer_rolling {
        paths.reverse();
    }
    for (path, label) in paths {
        if path.is_file() {
            add_file(&path.to_string_lossy(), Some(label));
        }
    }
    for path in &dep.log_paths {
        add_file(path, None);
    }
    let mut open_files = Vec::new();
    if let Some(pid) = current_pid(dep) {
        let (logs, files) = read_process_open_files(pid);
        // lsof can race a process exiting or being replaced.
        if current_pid(dep).is_some() {
            open_files = files;
            for path in logs {
                add_file(&path, None);
            }
        }
    }
    if dep.source == DeploymentSource::Docker {
        if let Ok(name) = service_name(dep) {
            sources.push(LogSource {
                id: format!("docker:{}", name),
                label: format!("Docker Container Logs ({})", name),
                kind: "docker".to_string(),
                path: None,
            });
        }
    }
    // A cached path alone would allow a replacement file to be read without a
    // fresh inspection. Capture the underlying file identity, including hard links.
    let mut ids = Vec::with_capacity(sources.len());
    sources.retain(|source| {
        if let Some(identity) = LogIdentity::for_source(&source.id) {
            ids.push((source.id.clone(), identity));
            true
        } else {
            false
        }
    });
    if let Ok(mut cache) = INSPECTED_LOGS.lock() {
        cache.retain(|entry| entry.key != dep.key);
        cache.truncate(15);
        cache.push_front(InspectedLogs {
            key: dep.key.clone(),
            pid: dep.pid,
            started_at: dep.started_at.clone(),
            ids,
            fetched: Instant::now(),
        });
    }
    (sources, open_files)
}

pub fn inspect_logs(dep: &Deployment, storage: &Storage) -> InspectionDetails {
    let (log_sources, _) = log_sources(dep, storage);
    InspectionDetails {
        key: dep.key.clone(),
        env_vars: Vec::new(),
        log_sources,
        open_files: Vec::new(),
    }
}

pub fn inspect_deployment(
    dep: &Deployment,
    storage: &Storage,
    reveal_secrets: bool,
) -> InspectionDetails {
    let (log_sources, open_files) = log_sources(dep, storage);
    InspectionDetails {
        key: dep.key.clone(),
        env_vars: current_pid(dep)
            .map(|pid| read_process_env(pid, reveal_secrets))
            .filter(|_| current_pid(dep).is_some())
            .unwrap_or_default(),
        log_sources,
        open_files,
    }
}

fn inspected_identity(dep: Option<&Deployment>, source_id: &str) -> Option<LogIdentity> {
    let cache = INSPECTED_LOGS.lock().ok()?;
    cache
        .iter()
        .filter(|entry| {
            entry.fetched.elapsed() < Duration::from_secs(60)
                && dep.is_none_or(|d| {
                    d.key == entry.key && d.pid == entry.pid && d.started_at == entry.started_at
                })
        })
        .find_map(|entry| {
            entry
                .ids
                .iter()
                .find(|(id, _)| id == source_id)
                .map(|(_, identity)| *identity)
        })
}

// MCP accepts a source ID from inspect_deployment without a separate selector.
pub fn read_inspected_logs(source_id: &str, max_lines: usize) -> Result<LogsResponse> {
    let identity = inspected_identity(None, source_id)
        .context("Unknown or expired log source. Inspect the deployment first.")?;
    read_logs(source_id, identity, max_lines)
}

pub fn read_deployment_logs(
    dep: &Deployment,
    storage: &Storage,
    source_id: Option<&str>,
    max_lines: usize,
) -> Result<LogsResponse> {
    if let Some(id) = source_id {
        if let Some(identity) = inspected_identity(Some(dep), id) {
            // Rotated logs need a new inspection before following the new file.
            if LogIdentity::for_source(id) == Some(identity) {
                return read_logs(id, identity, max_lines);
            }
        }
    }
    let (sources, _) = log_sources(dep, storage);
    let source = sources
        .iter()
        .find(|s| source_id.is_none_or(|id| id == s.id))
        .ok_or_else(|| anyhow!("No matching log source for {}", dep.name))?;
    let identity = inspected_identity(Some(dep), &source.id)
        .context("Log source changed. Retry inspection.")?;
    read_logs(&source.id, identity, max_lines)
}

fn read_logs(source_id: &str, identity: LogIdentity, max_lines: usize) -> Result<LogsResponse> {
    let max_lines = max_lines.clamp(1, 1000);
    let (label, content) = if let Some(name) = source_id.strip_prefix("docker:") {
        let output = run_output(
            "docker",
            &["logs", "--tail", &max_lines.to_string(), name],
            Duration::from_secs(8),
            MAX_LOG_BYTES,
        )?;
        (
            format!("Docker: {}", name),
            tail_text(output.into(), max_lines),
        )
    } else if let Some(path_str) = source_id.strip_prefix("file:") {
        let path = Path::new(path_str);
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path_str);
        (
            label.to_string(),
            tail_inspected_file(path, MAX_LOG_BYTES, max_lines, identity)?,
        )
    } else {
        bail!("Unknown log source");
    };
    Ok(LogsResponse {
        source_id: source_id.to_string(),
        label,
        line_count: content.lines().count(),
        content,
    })
}

fn tail_inspected_file(
    path: &Path,
    max_bytes: usize,
    max_lines: usize,
    expected: LogIdentity,
) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || expected != LogIdentity::File(meta.dev(), meta.ino()) {
        bail!("Log source changed. Inspect the deployment again.");
    }
    // Snapshot the length and read backwards. Even a constantly growing file
    // can't make this read more than max_bytes. Typical short tails need one read.
    let limit = max_bytes.min(meta.len() as usize);
    let mut target = 4096.min(limit);
    let mut buf = Vec::new();
    let mut breaks = 0;
    while target > buf.len() {
        let old_len = buf.len();
        let size = target - old_len;
        buf.resize(target, 0);
        buf.copy_within(..old_len, size);
        file.read_exact_at(&mut buf[..size], meta.len() - target as u64)?;
        breaks += memchr::memchr_iter(b'\n', &buf[..size]).count();
        if breaks > max_lines || target == limit {
            break;
        }
        // Estimate the remaining bytes from the line density seen so far.
        // At least double the window so uneven lengths cannot cause tiny reads.
        let estimate = ((max_lines + 2) * target).div_ceil(breaks.max(1));
        target = estimate.max(target * 2).min(limit);
    }
    Ok(tail_text(buf, max_lines))
}

fn tail_text(mut bytes: Vec<u8>, max_lines: usize) -> String {
    if bytes.ends_with(b"\n") {
        bytes.pop();
        if bytes.ends_with(b"\r") {
            bytes.pop();
        }
    }
    if let Some(boundary) = memchr::memrchr_iter(b'\n', &bytes).nth(max_lines.saturating_sub(1)) {
        bytes.drain(..=boundary);
    }
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    if memchr::memchr(b'\r', text.as_bytes()).is_some() {
        text.replace("\r\n", "\n")
    } else {
        text
    }
}

fn read_process_env(pid: u32, reveal_secrets: bool) -> Vec<EnvVarItem> {
    // macOS exposes argv and envp as distinct NUL-delimited entries. Unlike
    // ps eww, this preserves spaces and cannot mistake a secret's value for a key.
    let Ok(pid) = i32::try_from(pid) else {
        return Vec::new();
    };
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len = 0usize;
    // SAFETY: mib points to three initialized integers. The first read-only
    // query supplies no output buffer to ask the kernel for the required size.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len == 0 || len > 1024 * 1024 {
        return Vec::new();
    }
    let mut buf = vec![0u8; len];
    // SAFETY: len matches the length of the writable buffer passed to sysctl.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len > buf.len() {
        return Vec::new();
    }
    parse_process_env(&buf[..len], reveal_secrets)
}

fn parse_process_env(buf: &[u8], reveal_secrets: bool) -> Vec<EnvVarItem> {
    let Some((argc, rest)) = buf.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let argc = i32::from_ne_bytes(*argc);
    let Some(first_arg) = rest
        .iter()
        .position(|&b| b == 0)
        .and_then(|end| rest[end..].iter().position(|&b| b != 0).map(|i| end + i))
    else {
        return Vec::new();
    };
    if argc < 1 || argc as usize > rest.len() {
        return Vec::new();
    }
    let mut vars = Vec::new();
    for entry in rest[first_arg..]
        .split(|&b| b == 0)
        .skip(argc as usize)
        .take_while(|s| !s.is_empty())
    {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let Ok(key) = std::str::from_utf8(&entry[..eq]) else {
            continue;
        };
        if !is_valid_env_key(key) {
            continue;
        }
        let value = &entry[eq + 1..];
        let sensitive = is_sensitive_env_key(key)
            || (value.contains(&b'@') && value.windows(3).any(|s| s == b"://"));
        vars.push(EnvVarItem {
            key: key.to_string(),
            value: if sensitive && !reveal_secrets {
                String::new()
            } else {
                String::from_utf8_lossy(value).into_owned()
            },
            sensitive,
        });
    }
    vars.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    vars
}

fn is_valid_env_key(s: &str) -> bool {
    if s.is_empty() || s.len() > 80 {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_sensitive_env_key(key: &str) -> bool {
    let u = key.to_ascii_uppercase();
    const PATTERNS: &[&str] = &[
        "SECRET",
        "PASSCODE",
        "PASSPHRASE",
        "SESSION",
        "SIGNING_KEY",
        "ENCRYPTION_KEY",
        "CONNECTION_STRING",
        "WEBHOOK",
        "BEARER",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "PRIVATE",
        "AUTH",
        "COOKIE",
        "CREDENTIAL",
        "JWT",
        "DATABASE_URL",
        "REDIS_URL",
        "DSN",
        "ACCESS_KEY",
    ];
    u == "KEY"
        || u == "PASS"
        || u.ends_with("_KEY")
        || u.ends_with("_PASS")
        || PATTERNS.iter().any(|p| u.contains(p))
}

fn read_process_open_files(pid: u32) -> (Vec<String>, Vec<String>) {
    let Ok(result) = crate::discovery::run_probe(
        "/usr/sbin/lsof",
        &["-nP", "-p", &pid.to_string(), "-Ftn"],
        Instant::now() + Duration::from_secs(3),
    ) else {
        return (Vec::new(), Vec::new());
    };
    let output = &result.stdout[..result.stdout.len().min(512 * 1024)];
    let mut logs = Vec::new();
    let mut files = Vec::new();
    let mut regular = false;

    for line in output.split_inclusive(|&b| b == b'\n') {
        // Discard truncated names rather than treating a prefix as a real path.
        let Some(line) = line.strip_suffix(b"\n") else {
            break;
        };
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        if line.starts_with('t') {
            regular = line == "tREG";
        } else if let Some(n) = line.strip_prefix('n') {
            if regular && n.starts_with('/') {
                let lc = n.to_ascii_lowercase();
                if (lc.ends_with(".log")
                    || lc.ends_with(".out")
                    || lc.ends_with(".err")
                    || lc.contains("/logs/"))
                    && !lc.starts_with("/system/")
                    && !lc.starts_with("/usr/")
                    && logs.len() < 40
                    && !logs.iter().any(|log| log == n)
                {
                    logs.push(n.to_string());
                }
                if !lc.starts_with("/system/")
                    && !lc.starts_with("/usr/lib")
                    && !lc.ends_with(".dylib")
                    && !lc.ends_with(".so")
                    && files.len() < 40
                    && !files.iter().any(|file| file == n)
                {
                    files.push(n.to_string());
                }
            }
        }
    }

    (logs, files)
}

fn run_checked(program: &str, args: &[&str]) -> Result<()> {
    // Runtime tools can take time to shut services down gracefully. Keep a
    // short diagnostic tail while allowing more time than a read-only probe.
    run_output(program, args, Duration::from_secs(60), 8192).map(|_| ())
}

fn run_output(
    program: &str,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Result<VecDeque<u8>> {
    let (status, mut output) =
        crate::discovery::run_merged(program, args, Instant::now() + timeout, max_bytes).map_err(
            |err| {
                if err.kind() == io::ErrorKind::TimedOut {
                    anyhow!("{program} timed out. Refresh to check the current state.")
                } else {
                    anyhow!("Could not run {program}: {err}")
                }
            },
        )?;
    if !status.success() {
        bail!(
            "{} failed ({}): {}",
            program,
            status,
            String::from_utf8_lossy(output.make_contiguous()).trim()
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn login_preference_replaces_symlinks_and_can_be_disabled_twice() {
        let folder = std::env::temp_dir().join(format!("deploydeck-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        let target = folder.join("other");
        let plist = folder.join("test.plist");
        std::fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, &plist).unwrap();
        assert!(update_login_plist(&plist, true).unwrap());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "untouched");
        assert!(std::fs::read_to_string(&plist)
            .unwrap()
            .contains("--tray-only"));
        assert!(!update_login_plist(&plist, false).unwrap());
        assert!(!plist.exists());
        assert!(!update_login_plist(&plist, false).unwrap());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn sensitive_env_keys_are_conservatively_masked() {
        let sensitive = [
            "API_KEY",
            "OPENAI_API_KEY",
            "MY_APIKEY",
            "GITHUB_TOKEN",
            "SESSION_SECRET",
            "DB_PASSWORD",
            "ROOT_PASSWD",
            "SSH_PRIVATE_KEY",
            "OAUTH_CLIENT_AUTH",
            "SESSION_COOKIE",
            "AWS_CREDENTIAL_FILE",
            "JWT_SIGNING_KEY",
            "DATABASE_URL",
            "REDIS_URL",
            "SENTRY_DSN",
            "AWS_ACCESS_KEY_ID",
            "lowercase_secret_value",
        ];
        for key in sensitive {
            assert!(
                is_sensitive_env_key(key),
                "expected {} to be classified as sensitive",
                key
            );
        }

        let safe = [
            "PATH",
            "HOME",
            "PORT",
            "HOST",
            "NODE_ENV",
            "RUST_LOG",
            "PUBLIC_BASE_URL",
            "TZ",
        ];
        for key in safe {
            assert!(
                !is_sensitive_env_key(key),
                "expected {} NOT to be classified as sensitive",
                key
            );
        }
    }

    #[test]
    fn valid_env_key_checks_posix_bounds() {
        assert!(is_valid_env_key("PATH"));
        assert!(is_valid_env_key("_PRIVATE_1"));
        assert!(!is_valid_env_key(""));
        assert!(!is_valid_env_key("1LEADING_DIGIT"));
        assert!(!is_valid_env_key("BAD-DASH"));
        assert!(!is_valid_env_key("HAS SPACE"));
        assert!(!is_valid_env_key(&"A".repeat(81)));
    }

    #[test]
    fn xml_escape_escapes_plist_special_chars() {
        assert_eq!(
            xml_escape(r#"/Users/dev/A&B <"app">"#),
            "/Users/dev/A&amp;B &lt;&quot;app&quot;&gt;"
        );
    }

    fn tail_file(path: &Path, max_bytes: usize, max_lines: usize) -> Result<String> {
        let identity = LogIdentity::for_source(&format!("file:{}", path.display()))
            .context("Not a log file")?;
        tail_inspected_file(path, max_bytes, max_lines, identity)
    }

    #[test]
    fn tail_file_respects_max_lines_and_max_bytes() {
        let path =
            std::env::temp_dir().join(format!("deploydeck-tail-{}.log", uuid::Uuid::new_v4()));
        let content = (1..=50)
            .map(|i| format!("line-{:02}", i))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &content).unwrap();

        let last5 = tail_file(&path, 1024 * 64, 5).unwrap();
        assert_eq!(last5, "line-46\nline-47\nline-48\nline-49\nline-50");

        let small_window = tail_file(&path, 24, 10).unwrap();
        assert!(small_window.ends_with("line-50"));
        assert!(!small_window.contains("line-01"));

        let _ = std::fs::remove_file(&path);
    }
    #[test]
    fn rejects_non_web_url_handlers() {
        assert!(browser_url(" http://localhost:8080 ").is_ok());
        assert!(browser_url("https://example.invalid").is_ok());
        for rejected in ["file:///tmp", "custom://test", "-a", ""] {
            assert!(browser_url(rejected).is_err());
        }
    }

    #[test]
    fn process_env_keeps_spaces_in_values_and_never_returns_sensitive_defaults() {
        let mut input = 2i32.to_ne_bytes().to_vec();
        input.extend_from_slice(
            b"/bin/app\0\0app\0ARG=ignored\0DB_PASS=one TWO=three\0HOST=local name\0\0",
        );
        let hidden = parse_process_env(&input, false);
        assert_eq!(hidden.len(), 2);
        assert!(hidden[0].sensitive && hidden[0].value.is_empty());
        assert_eq!(hidden[1].value, "local name");
        let revealed = parse_process_env(&input, true);
        assert_eq!(revealed[0].value, "one TWO=three");
        assert!(parse_process_env(&input[..3], false).is_empty());
    }

    #[test]
    fn inspect_only_a_test_childs_environment() {
        // macOS omits the environment for system-protected executables.
        // Start a copy of this test with a minimal synthetic environment.
        if std::env::var_os("DEPLOYDECK_TEST_WAIT").is_some() {
            let _ = io::stdin().read(&mut [0]);
            return;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "control::tests::inspect_only_a_test_childs_environment",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .env_clear()
            .env("DEPLOYDECK_TEST_WAIT", "1")
            .env("EXAMPLE_TOKEN", "synthetic")
            .env("EXAMPLE_MODE", "sample text")
            .spawn()
            .unwrap();
        let vars = read_process_env(child.id(), false);
        child.wait().unwrap();
        assert!(vars
            .iter()
            .any(|v| v.key == "EXAMPLE_TOKEN" && v.sensitive && v.value.is_empty()));
        assert!(vars
            .iter()
            .any(|v| v.key == "EXAMPLE_MODE" && v.value == "sample text"));
    }

    #[test]
    fn log_output_is_bounded_and_regular_files_only() {
        let output = run_output(
            "/bin/sh",
            &[
                "-c",
                r"head -c 786432 /dev/zero; printf '\nlast line\r\n' >&2",
            ],
            Duration::from_secs(3),
            MAX_LOG_BYTES,
        )
        .unwrap();
        assert_eq!(output.len(), MAX_LOG_BYTES);
        assert_eq!(tail_text(output.into(), 1), "last line");
        assert!(tail_file(Path::new("/dev/null"), 4096, 1).is_err());
        assert!(tail_file(&std::env::temp_dir(), 4096, 1).is_err());
        assert!(read_inspected_logs("file:/example/unregistered.log", 1).is_err());
    }
    #[test]
    fn tail_remains_correct_across_read_windows_and_line_endings() {
        let path = std::env::temp_dir().join(format!("deploydeck-{}.log", uuid::Uuid::new_v4()));
        let content = (1..=5000)
            .map(|i| format!("line {i} {}\r\n", "x".repeat(i % 90)))
            .collect::<String>();
        std::fs::write(&path, &content).unwrap();
        let lines: Vec<_> = content.lines().collect();
        for n in [1, 300, 1000] {
            assert_eq!(
                tail_file(&path, MAX_LOG_BYTES, n).unwrap(),
                lines[lines.len() - n..].join("\n")
            );
        }
        std::fs::write(&path, "x".repeat(MAX_LOG_BYTES * 2)).unwrap();
        assert_eq!(
            tail_file(&path, MAX_LOG_BYTES, 1).unwrap().len(),
            MAX_LOG_BYTES
        );
        std::fs::remove_file(path).unwrap();
    }
}
