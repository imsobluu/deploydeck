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
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

pub fn inspect_deployment(dep: &Deployment, storage: &Arc<Storage>) -> InspectionDetails {
    let mut env_vars = Vec::new();
    let mut open_files = Vec::new();
    let mut log_sources = Vec::new();

    // 1. Managed DeployDeck log if it exists
    let log_id = dep.registry_id.as_deref().unwrap_or(&dep.key);
    let managed = storage.managed_log_path(log_id);
    if managed.exists() {
        log_sources.push(LogSource {
            id: format!("file:{}", managed.to_string_lossy()),
            label: "DeployDeck Managed Log".to_string(),
            kind: "file".to_string(),
            path: Some(managed.to_string_lossy().to_string()),
        });
    }

    // 2. Declared log paths (e.g. LaunchAgent StandardOutPath / StandardErrorPath)
    for lp in &dep.log_paths {
        let id = format!("file:{}", lp);
        if !log_sources.iter().any(|s| s.id == id) {
            let label = Path::new(lp)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(lp)
                .to_string();
            log_sources.push(LogSource {
                id,
                label,
                kind: "file".to_string(),
                path: Some(lp.clone()),
            });
        }
    }

    // 3. Docker logs source
    if dep.source == DeploymentSource::Docker {
        if let Some(cname) = dep.service_ref.as_deref() {
            log_sources.push(LogSource {
                id: format!("docker:{}", cname),
                label: format!("Docker Container Logs ({})", cname),
                kind: "docker".to_string(),
                path: None,
            });
        }
    }

    // 4. Process env vars & open log files
    if let Some(pid) = dep.pid {
        env_vars = read_process_env(pid, dep.command.as_deref());
        let (detected_logs, interesting_files) = read_process_open_files(pid);
        open_files = interesting_files;
        for lp in detected_logs {
            let id = format!("file:{}", lp);
            if !log_sources.iter().any(|s| s.id == id) {
                let label = Path::new(&lp)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&lp)
                    .to_string();
                log_sources.push(LogSource {
                    id,
                    label: format!("Detected: {}", label),
                    kind: "file".to_string(),
                    path: Some(lp),
                });
            }
        }
    }

    InspectionDetails {
        key: dep.key.clone(),
        env_vars,
        log_sources,
        open_files,
    }
}

pub fn read_logs(source_id: &str, max_lines: usize) -> Result<LogsResponse> {
    let max_lines = max_lines.clamp(20, 1000);
    if let Some(cname) = source_id.strip_prefix("docker:") {
        let output = Command::new("docker")
            .args(["logs", "--tail", &max_lines.to_string(), cname])
            .env("PATH", augmented_path())
            .output()
            .context("failed to run docker logs")?;
        let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&stderr);
        }
        let line_count = combined.lines().count();
        return Ok(LogsResponse {
            source_id: source_id.to_string(),
            label: format!("Docker: {}", cname),
            content: combined,
            line_count,
        });
    }

    if let Some(path_str) = source_id.strip_prefix("file:") {
        let path = Path::new(path_str);
        if !path.exists() {
            return Ok(LogsResponse {
                source_id: source_id.to_string(),
                label: path_str.to_string(),
                content: format!("Log file not found: {}", path_str),
                line_count: 1,
            });
        }
        let content = tail_file(path, 256 * 1024, max_lines)?;
        let line_count = content.lines().count();
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path_str)
            .to_string();
        return Ok(LogsResponse {
            source_id: source_id.to_string(),
            label,
            content,
            line_count,
        });
    }

    bail!("Unknown log source: {}", source_id)
}

fn tail_file(path: &Path, max_bytes: u64, max_lines: usize) -> Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > max_bytes {
        file.seek(SeekFrom::End(-(max_bytes as i64)))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    Ok(lines[start..].join("\n"))
}

fn read_process_env(pid: u32, known_command: Option<&str>) -> Vec<EnvVarItem> {
    let Some(raw) = run_cmd(
        "/bin/ps",
        &["eww", "-p", &pid.to_string(), "-o", "command="],
    ) else {
        return Vec::new();
    };
    let line = raw.trim();
    if line.is_empty() {
        return Vec::new();
    }

    // Strip the command prefix if we know it
    let env_slice = if let Some(cmd) = known_command {
        if let Some(rest) = line.strip_prefix(cmd.trim()) {
            rest.trim()
        } else {
            line
        }
    } else {
        line
    };

    // Parse env tokens: split at boundaries where a valid ENV_KEY= begins
    let mut vars = Vec::new();
    let bytes = env_slice.as_bytes();
    let mut starts = Vec::new();

    for i in 0..bytes.len() {
        if i == 0 || bytes[i - 1] == b' ' {
            if let Some(eq_rel) = env_slice[i..].find('=') {
                let key = &env_slice[i..i + eq_rel];
                if is_valid_env_key(key) {
                    starts.push(i);
                }
            }
        }
    }

    for idx in 0..starts.len() {
        let s = starts[idx];
        let e = if idx + 1 < starts.len() {
            starts[idx + 1].saturating_sub(1)
        } else {
            env_slice.len()
        };
        let pair = env_slice[s..e].trim();
        if let Some((k, v)) = pair.split_once('=') {
            if is_valid_env_key(k) {
                vars.push(EnvVarItem {
                    key: k.to_string(),
                    value: v.to_string(),
                    sensitive: is_sensitive_env_key(k),
                });
            }
        }
    }

    vars.sort_by(|a, b| a.key.cmp(&b.key));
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
    let u = key.to_uppercase();
    const PATTERNS: &[&str] = &[
        "SECRET",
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
    PATTERNS.iter().any(|p| u.contains(p))
}

fn read_process_open_files(pid: u32) -> (Vec<String>, Vec<String>) {
    let Some(out) = run_cmd("/usr/sbin/lsof", &["-p", &pid.to_string(), "-Fn", "-Ft"]) else {
        return (Vec::new(), Vec::new());
    };
    let mut logs = Vec::new();
    let mut files = Vec::new();
    let mut current_type = String::new();

    for line in out.lines() {
        if let Some(t) = line.strip_prefix('t') {
            current_type = t.to_string();
        } else if let Some(n) = line.strip_prefix('n') {
            if current_type == "REG" && n.starts_with('/') {
                let lc = n.to_lowercase();
                if (lc.ends_with(".log")
                    || lc.ends_with(".out")
                    || lc.ends_with(".err")
                    || lc.contains("/logs/"))
                    && !lc.starts_with("/system/")
                    && !lc.starts_with("/usr/")
                    && !logs.contains(&n.to_string())
                {
                    logs.push(n.to_string());
                }
                if !lc.starts_with("/system/")
                    && !lc.starts_with("/usr/lib")
                    && !lc.ends_with(".dylib")
                    && !lc.ends_with(".so")
                    && files.len() < 40
                    && !files.contains(&n.to_string())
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
    fn rejects_non_web_url_handlers() {
        assert!(browser_url(" http://localhost:8080 ").is_ok());
        assert!(browser_url("https://example.invalid").is_ok());
        for rejected in ["file:///tmp", "custom://test", "-a", ""] {
            assert!(browser_url(rejected).is_err());
        }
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
}
