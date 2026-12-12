use crate::discovery::{augmented_path, run_cmd, DiscoveryEngine};
use crate::models::{
    Deployment, DeploymentSource, EnvVarItem, InspectionDetails, LogSource, LogsResponse,
};
use crate::storage::Storage;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LOGIN_PLIST_LABEL: &str = "com.deploydeck.app";

pub fn login_plist_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join("Library/LaunchAgents")
            .join(format!("{}.plist", LOGIN_PLIST_LABEL))
    })
}

pub fn is_launch_at_login_enabled() -> bool {
    login_plist_path().map(|p| p.exists()).unwrap_or(false)
}

pub fn set_launch_at_login(enabled: bool) -> Result<bool> {
    let plist_path = login_plist_path().context("could not resolve home directory")?;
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
        std::fs::write(&plist_path, plist)?;
        Ok(true)
    } else {
        if plist_path.exists() {
            let _ = Command::new("/bin/launchctl")
                .args(["unload", &plist_path.to_string_lossy()])
                .output();
            std::fs::remove_file(&plist_path)?;
        }
        Ok(false)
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

pub fn open_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        bail!("URL is empty");
    }
    Command::new("/usr/bin/open")
        .arg(trimmed)
        .spawn()
        .context("failed to open URL")?;
    Ok(())
}

pub fn reveal_path(path: &str) -> Result<()> {
    let p = Path::new(path);
    if !p.exists() {
        bail!("Path does not exist: {}", path);
    }
    let mut cmd = Command::new("/usr/bin/open");
    if p.is_file() {
        cmd.arg("-R").arg(p);
    } else {
        cmd.arg(p);
    }
    cmd.spawn().context("failed to reveal path in Finder")?;
    Ok(())
}

pub fn start_deployment(
    dep: &Deployment,
    storage: &Arc<Storage>,
    discovery: &Arc<DiscoveryEngine>,
) -> Result<String> {
    match dep.source {
        DeploymentSource::Docker => {
            let name = dep.service_ref.as_deref().unwrap_or(&dep.name);
            run_checked("docker", &["start", name])?;
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "started", "Started Docker container");
            Ok(format!("Started container {}", name))
        }
        DeploymentSource::Brew => {
            let name = dep.service_ref.as_deref().unwrap_or(&dep.name);
            run_checked("brew", &["services", "start", name])?;
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "started", "Started Homebrew service");
            Ok(format!("Started brew service {}", name))
        }
        DeploymentSource::Launchd => {
            let plist = dep
                .service_ref
                .as_deref()
                .ok_or_else(|| anyhow!("Missing plist path for LaunchAgent"))?;
            run_checked("/bin/launchctl", &["load", "-w", plist])?;
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(&dep.key, &dep.name, "started", "Loaded LaunchAgent");
            Ok(format!("Loaded LaunchAgent {}", dep.name))
        }
        DeploymentSource::Process => {
            let start_cmd = dep
                .start_cmd
                .as_deref()
                .or(dep.command.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("No start command configured for {}", dep.name))?;

            let cwd = dep
                .cwd
                .as_deref()
                .filter(|c| !c.is_empty() && Path::new(c).is_dir())
                .map(PathBuf::from)
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| PathBuf::from("/"));

            let log_id = dep.registry_id.as_deref().unwrap_or(&dep.key);
            let log_path = storage.managed_log_path(log_id);
            let mut log_file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .with_context(|| format!("failed to open log file {:?}", log_path))?;

            let _ = writeln!(
                log_file,
                "\n=== [DeployDeck] Starting '{}' at {} ===\n$ (cd {:?} && {})\n",
                dep.name,
                Utc::now().to_rfc3339(),
                cwd,
                start_cmd
            );

            let stdout_file = log_file.try_clone()?;
            let stderr_file = log_file;

            let mut cmd = Command::new("/bin/zsh");
            cmd.args(["-lc", start_cmd])
                .current_dir(&cwd)
                .env("PATH", augmented_path())
                .stdin(Stdio::null())
                .stdout(Stdio::from(stdout_file))
                .stderr(Stdio::from(stderr_file))
                .process_group(0);

            let child = cmd
                .spawn()
                .with_context(|| format!("failed to spawn start command: {}", start_cmd))?;
            let child_pid = child.id();

            let _ = storage.record_event(
                &dep.key,
                &dep.name,
                "started",
                &format!("Started process (PID {})", child_pid),
            );
            Ok(format!("Started {} (PID {})", dep.name, child_pid))
        }
    }
}

pub fn stop_deployment(
    dep: &Deployment,
    force: bool,
    storage: &Arc<Storage>,
    discovery: &Arc<DiscoveryEngine>,
) -> Result<String> {
    discovery.mark_intentional_stop(&dep.key);

    match dep.source {
        DeploymentSource::Docker => {
            let name = dep.service_ref.as_deref().unwrap_or(&dep.name);
            let sub = if force { "kill" } else { "stop" };
            run_checked("docker", &[sub, name])?;
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "stopped", "Stopped Docker container");
            Ok(format!("Stopped container {}", name))
        }
        DeploymentSource::Brew => {
            let name = dep.service_ref.as_deref().unwrap_or(&dep.name);
            run_checked("brew", &["services", "stop", name])?;
            discovery.invalidate_slow_caches();
            let _ =
                storage.record_event(&dep.key, &dep.name, "stopped", "Stopped Homebrew service");
            Ok(format!("Stopped brew service {}", name))
        }
        DeploymentSource::Launchd => {
            let plist = dep
                .service_ref
                .as_deref()
                .ok_or_else(|| anyhow!("Missing plist path for LaunchAgent"))?;
            run_checked("/bin/launchctl", &["unload", plist])?;
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(&dep.key, &dep.name, "stopped", "Unloaded LaunchAgent");
            Ok(format!("Unloaded LaunchAgent {}", dep.name))
        }
        DeploymentSource::Process => {
            let pid = dep
                .pid
                .ok_or_else(|| anyhow!("Process '{}' is not currently running", dep.name))?;
            let sig = if force { "-KILL" } else { "-TERM" };
            run_checked("/bin/kill", &[sig, &pid.to_string()])?;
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
    discovery.mark_intentional_stop(&dep.key);

    match dep.source {
        DeploymentSource::Docker => {
            let name = dep.service_ref.as_deref().unwrap_or(&dep.name);
            run_checked("docker", &["restart", name])?;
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
            let name = dep.service_ref.as_deref().unwrap_or(&dep.name);
            run_checked("brew", &["services", "restart", name])?;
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
            let plist = dep
                .service_ref
                .as_deref()
                .ok_or_else(|| anyhow!("Missing plist path for LaunchAgent"))?;
            let _ = Command::new("/bin/launchctl")
                .args(["unload", plist])
                .output();
            std::thread::sleep(Duration::from_millis(300));
            run_checked("/bin/launchctl", &["load", "-w", plist])?;
            discovery.invalidate_slow_caches();
            let _ = storage.record_event(&dep.key, &dep.name, "restarted", "Restarted LaunchAgent");
            Ok(format!("Restarted LaunchAgent {}", dep.name))
        }
        DeploymentSource::Process => {
            if let Some(pid) = dep.pid {
                let _ = Command::new("/bin/kill")
                    .args(["-TERM", &pid.to_string()])
                    .output();

                // Wait up to 3.5s for clean shutdown
                let start = Instant::now();
                while start.elapsed() < Duration::from_millis(3500) {
                    let alive = Command::new("/bin/kill")
                        .args(["-0", &pid.to_string()])
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    if !alive {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(120));
                }
            }
            let res = start_deployment(dep, storage, discovery)?;
            let _ = storage.record_event(&dep.key, &dep.name, "restarted", &res);
            Ok(format!("Restarted {}", dep.name))
        }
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
