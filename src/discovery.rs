mod command;

use crate::models::{
    AncestorProcess, DashboardSnapshot, Deployment, DeploymentSource, DeploymentStatus, GitInfo,
    HealthSummary, PortBinding, RegistryEntry, SystemSummary,
};
use crate::notify;
use crate::storage::Storage;
use chrono::Utc;
pub(crate) use command::{run_merged, run_probe};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SYSTEM_NOISE_COMMANDS: &[&str] = &[
    "rapportd",
    "controlce",
    "controlcenter",
    "airplayxp",
    "airplayxpchelper",
    "sharingd",
    "mdnsresponder",
    "discord",
    "spotify",
    "dropbox",
    "onedrive",
    "raycast",
    "antigravi",
    "antigravity",
    "language_",
    "language_server",
    "code helper",
    "code\\x20h",
    "t3 code",
    "t3\\x20cod",
    "slack",
    "figma",
    "zoom.us",
    "1password",
    "identitys",
    "siri",
    "coreaudio",
];

const GENERIC_RUNTIMES: &[&str] = &[
    "node", "python", "python3", "ruby", "java", "bun", "deno", "go", "sh", "zsh", "bash", "perl",
    "php", "uv", "uvicorn", "gunicorn",
];

pub(crate) const LOGIN_PLIST_LABEL: &str = "com.deploydeck.app";

pub fn login_plist_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join("Library/LaunchAgents")
            .join(format!("{}.plist", LOGIN_PLIST_LABEL))
    })
}

pub fn is_launch_at_login_enabled() -> bool {
    login_plist_path().map(|p| p.exists()).unwrap_or(false)
}

// PID and command can both be reused between scans. The kernel supplies a
// microsecond-resolution creation time that stays fixed for this process.
pub(crate) fn process_started_at(pid: u32) -> Option<chrono::DateTime<Utc>> {
    let pid = i32::try_from(pid).ok().filter(|&n| n > 0)?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of_val(&info) as i32;
    // SAFETY: The buffer is correctly aligned and sized for PROC_PIDTBSDINFO.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if bytes != size {
        return None;
    }
    // SAFETY: The kernel filled the complete proc_bsdinfo structure.
    let info = unsafe { info.assume_init() };
    chrono::DateTime::from_timestamp(
        i64::try_from(info.pbi_start_tvsec).ok()?,
        u32::try_from(info.pbi_start_tvusec)
            .ok()?
            .checked_mul(1000)?,
    )
}

pub fn augmented_path() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    let home = dirs::home_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut extras = vec![
        "/opt/homebrew/bin".to_string(),
        "/opt/homebrew/sbin".to_string(),
        "/usr/local/bin".to_string(),
        "/usr/local/sbin".to_string(),
        "/usr/bin".to_string(),
        "/bin".to_string(),
        "/usr/sbin".to_string(),
        "/sbin".to_string(),
    ];
    if !home.is_empty() {
        extras.push(format!("{}/.cargo/bin", home));
        extras.push(format!("{}/.local/bin", home));
        extras.push(format!("{}/.nvm/current/bin", home));
    }
    if current.is_empty() {
        extras.join(":")
    } else {
        format!("{}:{}", extras.join(":"), current)
    }
}

const PROBE_BUDGET: Duration = Duration::from_secs(3);

pub fn run_cmd(program: &str, args: &[&str]) -> Option<String> {
    probe_text(program, args, Instant::now() + PROBE_BUDGET)
}

fn probe_text(program: &str, args: &[&str], deadline: Instant) -> Option<String> {
    let output = run_probe(program, args, deadline).ok()?;
    output.status.success().then(|| decoded(output.stdout))
}

fn decoded(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

struct CachedValue<T> {
    fetched_at: Instant,
    value: T,
}

#[derive(Default)]
struct ProbeState<T> {
    generation: u64,
    cached: Option<CachedValue<T>>,
}

impl<T> ProbeState<T> {
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cached = None;
    }
}

fn probe_cached<'scope, T: Clone + Send + 'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    cache: &'scope Mutex<ProbeState<T>>,
    ttl: Duration,
    probe: impl FnOnce() -> T + Send + 'scope,
    result: &'scope mut T,
) {
    let generation = {
        let state = cache.lock().unwrap();
        if let Some(cached) = state
            .cached
            .as_ref()
            .filter(|c| c.fetched_at.elapsed() < ttl)
        {
            *result = cached.value.clone();
            return;
        }
        state.generation
    };
    scope.spawn(move || {
        *result = probe();
        let mut state = cache.lock().unwrap();
        // A completed lifecycle command may have invalidated this probe while
        // it was in flight. The next poll must see the new state immediately.
        if state.generation == generation {
            state.cached = Some(CachedValue {
                fetched_at: Instant::now(),
                value: result.clone(),
            });
        }
    });
}

type ProcessTree = HashMap<u32, (u32, String)>;
type LauncherCache = HashMap<(u32, u32), CachedValue<(Option<String>, Vec<AncestorProcess>)>>;
type HttpTitleCache = HashMap<(u32, u16), CachedValue<Option<String>>>;
type RuntimeCache<T> = Mutex<ProbeState<Option<T>>>;

#[derive(Clone, Default)]
struct LaunchAgents {
    items: Vec<Deployment>,
    invalid: HashSet<String>,
}

pub struct DiscoveryEngine {
    storage: Arc<Storage>,
    git_cache: Mutex<HashMap<String, CachedValue<Option<GitInfo>>>>,
    framework_cache: Mutex<HashMap<String, CachedValue<Option<String>>>>,
    launcher_cache: Mutex<LauncherCache>,
    http_title_cache: Mutex<HttpTitleCache>,
    brew_cache: RuntimeCache<Vec<Deployment>>,
    docker_cache: RuntimeCache<Vec<Deployment>>,
    launchd_cache: RuntimeCache<LaunchAgents>,
    prev_running_keys: Mutex<HashMap<String, String>>,
    intentional_stops: Mutex<HashMap<String, Instant>>,
    crashed_keys: Mutex<HashSet<String>>,
}

impl DiscoveryEngine {
    pub fn new(storage: Arc<Storage>) -> Self {
        Self {
            storage,
            git_cache: Mutex::new(HashMap::new()),
            framework_cache: Mutex::new(HashMap::new()),
            launcher_cache: Mutex::new(HashMap::new()),
            http_title_cache: Mutex::new(HashMap::new()),
            brew_cache: Mutex::default(),
            docker_cache: Mutex::default(),
            launchd_cache: Mutex::default(),
            prev_running_keys: Mutex::new(HashMap::new()),
            intentional_stops: Mutex::new(HashMap::new()),
            crashed_keys: Mutex::new(HashSet::new()),
        }
    }

    pub fn needs_http_title_probe(&self, pid: u32, port: u16) -> bool {
        let guard = self.http_title_cache.lock().unwrap();
        match guard.get(&(pid, port)) {
            Some(c) => c.fetched_at.elapsed() >= Duration::from_secs(300),
            None => true,
        }
    }

    pub fn set_http_title(&self, pid: u32, port: u16, title: Option<String>) {
        let mut guard = self.http_title_cache.lock().unwrap();
        guard.insert(
            (pid, port),
            CachedValue {
                fetched_at: Instant::now(),
                value: title,
            },
        );
        // Keep cache bounded
        if guard.len() > 256 {
            guard.retain(|_, v| v.fetched_at.elapsed() < Duration::from_secs(600));
        }
    }

    fn get_cached_http_title(&self, pid: u32, port: u16) -> Option<String> {
        let guard = self.http_title_cache.lock().unwrap();
        guard
            .get(&(pid, port))
            .filter(|c| c.fetched_at.elapsed() < Duration::from_secs(600))
            .and_then(|c| c.value.clone())
    }

    pub fn mark_intentional_stop(&self, key: &str) {
        let mut map = self.intentional_stops.lock().unwrap();
        map.insert(key.to_string(), Instant::now());
        let mut crashed = self.crashed_keys.lock().unwrap();
        crashed.remove(key);
    }

    pub fn invalidate_slow_caches(&self) {
        self.brew_cache.lock().unwrap().invalidate();
        self.docker_cache.lock().unwrap().invalidate();
        self.launchd_cache.lock().unwrap().invalidate();
        self.launcher_cache.lock().unwrap().clear();
    }

    pub fn scan(&self) -> DashboardSnapshot {
        let registry = self.storage.list_registry().unwrap_or_default();
        // Dropping expired keys also bounds memory as projects are opened and closed.
        self.git_cache
            .lock()
            .unwrap()
            .retain(|_, c| c.fetched_at.elapsed() < Duration::from_secs(20));
        self.framework_cache
            .lock()
            .unwrap()
            .retain(|_, c| c.fetched_at.elapsed() < Duration::from_secs(60));
        // One deadline for the whole set of commands. Multiple slow working
        // trees or plist batches cannot multiply the time spent waiting.
        let deadline = Instant::now() + PROBE_BUDGET;
        let mut docker = None;
        let mut brew = None;
        let mut launchd = None;
        // On a cache miss, overlap independent runtime commands with the process scan.
        // Cache hits do not start worker threads or subprocesses.
        let listeners = thread::scope(|scope| {
            probe_cached(
                scope,
                &self.docker_cache,
                Duration::from_secs(6),
                || discover_docker(deadline),
                &mut docker,
            );
            probe_cached(
                scope,
                &self.brew_cache,
                Duration::from_secs(15),
                || discover_brew_services(deadline),
                &mut brew,
            );
            probe_cached(
                scope,
                &self.launchd_cache,
                Duration::from_secs(15),
                || discover_launch_agents(deadline),
                &mut launchd,
            );
            self.discover_listening_processes(deadline)
        });
        self.finish_scan(&registry, listeners, docker, brew, launchd, deadline)
    }

    fn finish_scan(
        &self,
        registry: &[RegistryEntry],
        listeners: Option<Vec<Deployment>>,
        docker: Option<Vec<Deployment>>,
        brew: Option<Vec<Deployment>>,
        launchd: Option<LaunchAgents>,
        deadline: Instant,
    ) -> DashboardSnapshot {
        let docker_available = docker.is_some();
        let listeners_unavailable = listeners.is_none();
        let unavailable = [
            (DeploymentSource::Process, listeners_unavailable),
            (DeploymentSource::Docker, docker.is_none()),
            (DeploymentSource::Brew, brew.is_none()),
            (DeploymentSource::Launchd, launchd.is_none()),
        ];
        let mut live_items = listeners.unwrap_or_default();
        live_items.extend(docker.unwrap_or_default());
        live_items.extend(brew.unwrap_or_default());
        let agents = launchd.unwrap_or_default();
        live_items.extend(agents.items);

        let mut deployments = self.reconcile_with_registry(live_items, registry, deadline);
        for dep in &mut deployments {
            if unavailable
                .iter()
                .any(|(source, missing)| *missing && source == &dep.source)
                || (dep.source == DeploymentSource::Launchd
                    && dep
                        .service_ref
                        .as_ref()
                        .is_some_and(|path| agents.invalid.contains(path)))
            {
                dep.status = DeploymentStatus::Error;
            }
        }
        self.track_crashes(&mut deployments, listeners_unavailable);
        self.build_snapshot(deployments, docker_available)
    }

    /// Apply new probe results and settings without rescanning processes, rerunning
    /// runtime commands or interpreting an older snapshot as a lifecycle change.
    pub fn refresh_metadata(&self, snap: &mut DashboardSnapshot) {
        *snap = self.build_snapshot(
            std::mem::take(&mut snap.deployments),
            snap.summary.docker_available,
        );
    }

    fn build_snapshot(
        &self,
        mut deployments: Vec<Deployment>,
        docker_available: bool,
    ) -> DashboardSnapshot {
        let http_title_probe_enabled = notify::http_title_probe_enabled(&self.storage);
        let mut health_map = self
            .storage
            .recent_health_by_key(deployments.iter().map(|d| d.key.as_str()), 30)
            .unwrap_or_default();
        for d in &mut deployments {
            d.http_title = match (d.pid, d.primary_port) {
                (Some(pid), Some(port)) if http_title_probe_enabled && !d.is_system_noise => {
                    self.get_cached_http_title(pid, port)
                }
                _ => None,
            };
            // Degraded is derived from the most recent result and can recover in place.
            if d.status == DeploymentStatus::Degraded {
                d.status = DeploymentStatus::Running;
            }
            let records = health_map.remove(&d.key).unwrap_or_default();
            d.health = if let Some(last) = records.last() {
                if d.status == DeploymentStatus::Running
                    && !last.ok
                    && (d.pinned || d.health_url.is_some())
                {
                    d.status = DeploymentStatus::Degraded;
                }
                let ok_count = records.iter().filter(|r| r.ok).count();
                Some(HealthSummary {
                    url: d
                        .health_url
                        .as_ref()
                        .or(d.url.as_ref())
                        .cloned()
                        .unwrap_or_default(),
                    last_ok: Some(last.ok),
                    last_status_code: last.status_code,
                    last_latency_ms: Some(last.latency_ms),
                    last_checked_at: Some(last.checked_at.clone()),
                    last_error: last.error.clone(),
                    uptime_pct: Some(
                        (ok_count as f64 * 1000.0 / records.len() as f64).round() / 10.0,
                    ),
                    recent: records,
                })
            } else {
                d.health_url.as_ref().map(|url| HealthSummary {
                    url: url.clone(),
                    last_ok: None,
                    last_status_code: None,
                    last_latency_ms: None,
                    last_checked_at: None,
                    last_error: None,
                    uptime_pct: None,
                    recent: Arc::default(),
                })
            };
        }

        // Normalize names once. The key breaks ties between equal display names.
        deployments.sort_by_cached_key(|d| {
            (
                !d.pinned,
                d.is_system_noise,
                status_rank(&d.status),
                d.name.to_lowercase(),
                d.primary_port,
                d.key.clone(),
            )
        });
        let mut summary = SystemSummary {
            docker_available,
            launch_at_login: is_launch_at_login_enabled(),
            notifications_enabled: notify::notifications_enabled(&self.storage),
            http_title_probe_enabled,
            updated_at: Utc::now(),
            ..Default::default()
        };
        for d in &deployments {
            let running = matches!(
                d.status,
                DeploymentStatus::Running | DeploymentStatus::Degraded
            );
            summary.total_pinned += usize::from(d.pinned);
            summary.pinned_running += usize::from(d.pinned && running);
            if d.is_system_noise {
                continue;
            }
            if running {
                summary.active_deployments += 1;
                summary.total_memory_mb += d.memory_mb;
                summary.total_cpu_percent += d.cpu_percent;
            }
            if matches!(
                d.status,
                DeploymentStatus::Crashed | DeploymentStatus::Degraded | DeploymentStatus::Error
            ) || (d.pinned && d.status == DeploymentStatus::Stopped)
            {
                summary.attention_count += 1;
            }
        }
        summary.total_memory_mb = (summary.total_memory_mb * 10.0).round() / 10.0;
        summary.total_cpu_percent = (summary.total_cpu_percent * 10.0).round() / 10.0;

        DashboardSnapshot {
            summary,
            deployments,
            events: self.storage.list_events(120).unwrap_or_default(),
        }
    }

    fn discover_listening_processes(&self, deadline: Instant) -> Option<Vec<Deployment>> {
        let output = run_probe(
            "/usr/sbin/lsof",
            &["-iTCP", "-sTCP:LISTEN", "-n", "-P", "-F", "pcn"],
            deadline,
        )
        .ok()?;
        // lsof also exits 1 for an empty selection. A diagnostic or a failed
        // command with partial stdout must not masquerade as an empty scan.
        if !output.status.success()
            && !(output.status.code() == Some(1)
                && output.stdout.is_empty()
                && output.stderr.is_empty())
        {
            return None;
        }
        let lsof_out = decoded(output.stdout);

        let mut pid_ports: HashMap<u32, (String, Vec<PortBinding>)> = HashMap::new();
        let mut current_pid: Option<u32> = None;
        let mut current_comm = String::new();

        for line in lsof_out.lines() {
            if let Some(rest) = line.strip_prefix('p') {
                current_pid = rest.trim().parse::<u32>().ok();
                current_comm.clear();
            } else if let Some(rest) = line.strip_prefix('c') {
                current_comm = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix('n') {
                if let Some(pid) = current_pid {
                    if let Some(binding) = parse_lsof_endpoint(rest.trim()) {
                        let entry = pid_ports
                            .entry(pid)
                            .or_insert_with(|| (current_comm.clone(), Vec::new()));
                        if !entry
                            .1
                            .iter()
                            .any(|b| b.port == binding.port && b.bind_addr == binding.bind_addr)
                        {
                            entry.1.push(binding);
                        }
                    }
                }
            }
        }

        self.launcher_cache.lock().unwrap().retain(|(pid, _), c| {
            pid_ports.contains_key(pid) && c.fetched_at.elapsed() < Duration::from_secs(15)
        });
        self.http_title_cache
            .lock()
            .unwrap()
            .retain(|(pid, port), _| {
                pid_ports
                    .get(pid)
                    .is_some_and(|(_, ports)| ports.iter().any(|p| p.port == *port))
            });
        if pid_ports.is_empty() {
            return lsof_out.trim().is_empty().then(Vec::new);
        }

        let pid_list: Vec<String> = pid_ports.keys().map(|p| p.to_string()).collect();
        let pid_csv = pid_list.join(",");

        let mut ps_map = fetch_ps_details(&pid_csv, deadline)?;
        // A full process table is needed at most once, only for new or reparented
        // listeners and periodic ancestor refreshes. Keep just their short chains.
        let mut proc_tree = None;

        let mut out = Vec::with_capacity(pid_ports.len());
        let my_pid = std::process::id();

        for (pid, (lsof_comm, mut ports)) in pid_ports {
            if pid == my_pid {
                continue;
            }
            ports.sort_by_key(|b| b.port);
            let primary_port = ports.first().map(|b| b.port);

            let details = ps_map.remove(&pid);
            let ps = details.as_ref();
            let ppid = ps.map(|p| p.ppid);
            let cpu_percent = ps.map(|p| p.cpu).unwrap_or(0.0);
            let memory_mb = ps.map(|p| p.rss_kb as f64 / 1024.0).unwrap_or(0.0);
            let uptime_secs = ps.and_then(|p| p.uptime_secs);
            let started_at = process_started_at(pid).map(|time| time.to_rfc3339());
            let command = details.map(|p| p.command);
            let cwd = process_cwd(pid);
            let binary_name = derive_binary_name(command.as_deref(), &lsof_comm);
            let is_system_noise =
                classify_noise(&lsof_comm, &binary_name, command.as_deref(), cwd.as_deref());

            let (name, group_name) =
                derive_friendly_name(&lsof_comm, &binary_name, command.as_deref(), cwd.as_deref());

            let git = if !is_system_noise {
                self.resolve_git_cached(cwd.as_deref(), command.as_deref(), deadline)
            } else {
                None
            };

            let (launcher, process_chain) = if is_system_noise {
                (None, Vec::new())
            } else {
                self.resolve_launcher_cached(pid, ppid.unwrap_or(0), &mut proc_tree, deadline)
            };

            let framework = if !is_system_noise {
                self.resolve_framework_cached(
                    &binary_name,
                    command.as_deref(),
                    cwd.as_deref(),
                    primary_port,
                )
            } else {
                None
            };

            let url = primary_port.map(|port| format!("http://127.0.0.1:{}", port));
            let key = match primary_port {
                Some(port) => format!("proc:{}:{}", sanitize_key_part(&binary_name), port),
                None => format!("proc:{}:pid{}", sanitize_key_part(&binary_name), pid),
            };

            let mut log_paths = Vec::new();
            let managed = self.storage.managed_log_path(&key);
            if managed.exists() {
                log_paths.push(managed.to_string_lossy().to_string());
            }

            out.push(Deployment {
                key,
                registry_id: None,
                pinned: false,
                name,
                group_name,
                notes: String::new(),
                tags: Vec::new(),
                source: DeploymentSource::Process,
                status: DeploymentStatus::Running,
                is_system_noise,
                pid: Some(pid),
                ppid,
                ports,
                primary_port,
                url,
                command,
                // ps flattens argv and loses shell quoting. Only replay a saved start command.
                start_cmd: None,
                binary_name: Some(binary_name),
                cwd,
                service_ref: None,
                cpu_percent: (cpu_percent * 10.0).round() / 10.0,
                memory_mb: (memory_mb * 10.0).round() / 10.0,
                started_at,
                uptime_secs,
                framework,
                http_title: None,
                launcher,
                process_chain,
                git,
                health: None,
                health_url: None,
                health_interval_secs: 30,
                auto_check: false,
                log_paths,
            });
        }

        // Multiple workers can share a binary and listening port. Keep selection,
        // control actions and health history distinct even if lsof order changes.
        let mut counts = HashMap::new();
        for d in &out {
            *counts.entry(d.key.clone()).or_insert(0) += 1;
        }
        for d in &mut out {
            if counts[&d.key] > 1 {
                if let Some(pid) = d.pid {
                    d.key.push_str(&format!(":pid{pid}"));
                }
            }
        }
        Some(out)
    }

    fn resolve_launcher_cached(
        &self,
        pid: u32,
        ppid: u32,
        tree: &mut Option<ProcessTree>,
        deadline: Instant,
    ) -> (Option<String>, Vec<AncestorProcess>) {
        let key = (pid, ppid);
        if let Some(cached) = self.launcher_cache.lock().unwrap().get(&key) {
            return cached.value.clone();
        }
        let value = resolve_launcher_and_chain(
            pid,
            tree.get_or_insert_with(|| fetch_process_tree_table(deadline)),
        );
        self.launcher_cache.lock().unwrap().insert(
            key,
            CachedValue {
                fetched_at: Instant::now(),
                value: value.clone(),
            },
        );
        value
    }

    fn resolve_git_cached(
        &self,
        cwd: Option<&str>,
        command: Option<&str>,
        deadline: Instant,
    ) -> Option<GitInfo> {
        let home = dirs::home_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        let candidate = cwd
            .filter(|c| !c.is_empty() && *c != "/" && *c != home.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                let first_tok = command?.split_whitespace().next()?;
                let p = Path::new(first_tok);
                if p.is_absolute() && p.exists() {
                    p.parent().map(|d| d.to_string_lossy().to_string())
                } else {
                    None
                }
            })?;

        // Skip non-repositories without spawning git. Worktrees and submodules
        // can have a .git file instead of a directory.
        let candidate = Path::new(&candidate);
        if !candidate.is_absolute() || !candidate.is_dir() {
            return None;
        }
        let root = candidate
            .ancestors()
            .find(|p| p.join(".git").exists())?
            .to_str()?;
        if let Some(cached) = self.git_cache.lock().unwrap().get(root) {
            return cached.value.clone();
        }
        if Instant::now() >= deadline {
            return None;
        }
        let info = probe_git(root, deadline.min(Instant::now() + Duration::from_secs(1)));
        let mut guard = self.git_cache.lock().unwrap();
        guard.insert(
            root.to_owned(),
            CachedValue {
                fetched_at: Instant::now(),
                value: info.clone(),
            },
        );
        info
    }

    fn resolve_framework_cached(
        &self,
        binary_name: &str,
        command: Option<&str>,
        cwd: Option<&str>,
        port: Option<u16>,
    ) -> Option<String> {
        if let Some(fw) = detect_framework_from_cmd_and_port(binary_name, command, port) {
            return Some(fw);
        }
        let dir = cwd.filter(|c| !c.is_empty() && *c != "/")?;
        if let Some(cached) = self.framework_cache.lock().unwrap().get(dir) {
            return cached.value.clone();
        }
        let detected = detect_framework_from_dir(dir);
        let mut guard = self.framework_cache.lock().unwrap();
        guard.insert(
            dir.to_string(),
            CachedValue {
                fetched_at: Instant::now(),
                value: detected.clone(),
            },
        );
        detected
    }

    fn reconcile_with_registry(
        &self,
        mut live: Vec<Deployment>,
        registry: &[RegistryEntry],
        deadline: Instant,
    ) -> Vec<Deployment> {
        let mut matched_live_indices = HashSet::new();
        let mut unmatched_registry = Vec::new();

        for reg in registry {
            let matched = find_matching_live(&live, &matched_live_indices, reg);
            if let RegistrationMatch::Found(idx) = matched {
                matched_live_indices.insert(idx);
                let item = &mut live[idx];
                item.key = format!("reg:{}", reg.id);
                item.registry_id = Some(reg.id.clone());
                item.pinned = reg.pinned;
                item.name = reg.name.clone();
                item.notes = reg.notes.clone();
                item.tags = reg.tags.clone();
                item.is_system_noise = false;
                if item.source == DeploymentSource::Process {
                    if let Some(port) = reg.match_port {
                        item.primary_port = Some(port);
                        item.url = Some(format!("http://127.0.0.1:{port}"));
                    }
                }
                if let Some(url) = reg.url.as_ref().filter(|u| !u.trim().is_empty()) {
                    item.url = Some(url.clone());
                }
                if let Some(sc) = reg.start_cmd.as_ref().filter(|s| !s.trim().is_empty()) {
                    item.start_cmd = Some(sc.clone());
                }
                if let Some(cwd) = reg.cwd.as_ref().filter(|s| !s.trim().is_empty()) {
                    item.cwd = Some(cwd.clone());
                }
                item.health_url = reg.health_url.clone().filter(|u| !u.trim().is_empty());
                item.health_interval_secs = reg.health_interval_secs;
                item.auto_check = reg.auto_check;

                let managed = self.storage.managed_log_path(&reg.id);
                if managed.exists() {
                    let p = managed.to_string_lossy().to_string();
                    if !item.log_paths.contains(&p) {
                        item.log_paths.insert(0, p);
                    }
                }
            } else {
                let status = if matched == RegistrationMatch::Incomplete {
                    DeploymentStatus::Error
                } else {
                    DeploymentStatus::Stopped
                };
                unmatched_registry.push((reg, status));
            }
        }

        // Match both original sources first. A saved listener still needs its
        // process constraints, and a saved LaunchAgent needs its plist path.
        merge_launch_agents(&mut live);

        // Keep saved entries visible even when a matching process is absent.
        for (reg, status) in unmatched_registry {
            let key = format!("reg:{}", reg.id);
            let ports = reg
                .match_port
                .map(|p| {
                    vec![PortBinding {
                        port: p,
                        bind_addr: "127.0.0.1".to_string(),
                        protocol: "TCP".to_string(),
                    }]
                })
                .unwrap_or_default();

            let url = reg
                .url
                .clone()
                .filter(|u| !u.trim().is_empty())
                .or_else(|| reg.match_port.map(|p| format!("http://127.0.0.1:{}", p)));

            let git =
                self.resolve_git_cached(reg.cwd.as_deref(), reg.start_cmd.as_deref(), deadline);

            let mut log_paths = Vec::new();
            let managed = self.storage.managed_log_path(&reg.id);
            if managed.exists() {
                log_paths.push(managed.to_string_lossy().to_string());
            }

            live.push(Deployment {
                key,
                registry_id: Some(reg.id.clone()),
                pinned: reg.pinned,
                name: reg.name.clone(),
                group_name: reg
                    .tags
                    .first()
                    .cloned()
                    .unwrap_or_else(|| reg.name.clone()),
                notes: reg.notes.clone(),
                tags: reg.tags.clone(),
                source: reg.source.clone(),
                status,
                is_system_noise: false,
                pid: None,
                ppid: None,
                ports,
                primary_port: reg.match_port,
                url,
                command: reg.start_cmd.clone(),
                start_cmd: reg.start_cmd.clone(),
                binary_name: None,
                cwd: reg.cwd.clone(),
                service_ref: reg.service_ref.clone(),
                cpu_percent: 0.0,
                memory_mb: 0.0,
                started_at: None,
                uptime_secs: None,
                framework: detect_framework_from_cmd_and_port(
                    &reg.name,
                    reg.start_cmd.as_deref(),
                    reg.match_port,
                ),
                http_title: None,
                launcher: None,
                process_chain: Vec::new(),
                git,
                health: None,
                health_url: reg.health_url.clone().filter(|u| !u.trim().is_empty()),
                health_interval_secs: reg.health_interval_secs,
                auto_check: reg.auto_check,
                log_paths,
            });
        }

        live
    }

    fn track_crashes(&self, deployments: &mut [Deployment], listeners_unavailable: bool) {
        let mut prev_running = self.prev_running_keys.lock().unwrap();
        let mut intentional = self.intentional_stops.lock().unwrap();
        let mut crashed = self.crashed_keys.lock().unwrap();

        // Expire old intentional stops after 20 seconds
        intentional.retain(|_, t| t.elapsed() < Duration::from_secs(20));

        let mut now_running: HashMap<String, String> = HashMap::new();
        let previously_crashed = std::mem::take(&mut *crashed);
        for d in deployments.iter_mut().filter(|d| !d.is_system_noise) {
            if d.status == DeploymentStatus::Error {
                // An unavailable probe is not evidence that the service exited.
                // Retain the last confirmed state until we can observe it again.
                if let Some(name) = prev_running.get(&d.key) {
                    now_running.insert(d.key.clone(), name.clone());
                }
                if previously_crashed.contains(&d.key) {
                    crashed.insert(d.key.clone());
                }
            } else if d.status == DeploymentStatus::Running {
                now_running.insert(d.key.clone(), d.name.clone());
            } else if d.status == DeploymentStatus::Stopped && previously_crashed.contains(&d.key) {
                d.status = DeploymentStatus::Crashed;
                crashed.insert(d.key.clone());
            }
        }

        // Detect unexpected disappearances of previously running deployments
        for (old_key, old_name) in prev_running.iter() {
            if !now_running.contains_key(old_key) {
                if listeners_unavailable && old_key.starts_with("proc:") {
                    now_running.insert(old_key.clone(), old_name.clone());
                    continue;
                }
                if intentional.remove(old_key).is_some() {
                    continue;
                }
                // Record crash event for pinned or non-noise deployments
                if let Some(dep) = deployments.iter_mut().find(|d| &d.key == old_key) {
                    if !dep.is_system_noise {
                        dep.status = DeploymentStatus::Crashed;
                        crashed.insert(old_key.clone());
                        let _ = self.storage.record_event(
                            old_key,
                            old_name,
                            "crashed",
                            "Process disappeared unexpectedly between scans",
                        );
                        notify::notify_transition(
                            &self.storage,
                            old_key,
                            old_name,
                            dep.pinned,
                            "crashed",
                            "Deployment Crashed",
                            "Process disappeared unexpectedly between scans",
                        );
                    }
                } else if old_key.starts_with("proc:") {
                    let _ = self.storage.record_event(
                        old_key,
                        old_name,
                        "stopped",
                        "Discovered process exited",
                    );
                }
            }
        }

        // Detect newly started pinned deployments
        if !prev_running.is_empty() {
            for (k, name) in &now_running {
                if !prev_running.contains_key(k) && k.starts_with("reg:") {
                    let _ = self.storage.record_event(
                        k,
                        name,
                        "started",
                        "Tracked deployment is now running",
                    );
                }
            }
        }

        *prev_running = now_running;
    }
}

fn merge_launch_agents(live: &mut Vec<Deployment>) {
    // launchctl list already supplies the live PID. ProgramArguments may only
    // name a wrapper, so neither the command nor the binary name is a join key.
    let mut agents = HashMap::new();
    let mut listeners = HashMap::new();
    let mut children = HashMap::new();
    for (idx, d) in live.iter().enumerate() {
        let Some(pid) = d.pid.filter(|&pid| pid > 1) else {
            continue;
        };
        if d.status != DeploymentStatus::Running {
            continue;
        }
        match d.source {
            DeploymentSource::Launchd => {
                // Multiple plists claiming one PID cannot safely identify the
                // service that would receive a stop or restart.
                agents
                    .entry(pid)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(idx));
            }
            DeploymentSource::Process => {
                listeners.insert(pid, idx);
                if let Some(parent) = d.ppid.filter(|&pid| pid > 1) {
                    children
                        .entry(parent)
                        .and_modify(|v| *v = None)
                        .or_insert(Some(idx));
                }
            }
            _ => {}
        }
    }

    let mut merged = Vec::new();
    for (&pid, &job) in &agents {
        let Some(job) = job else { continue };
        let Some(started) = live[job].started_at.as_deref() else {
            continue;
        };
        // Agent observations are cached between scans. Never attach a new
        // process to an old agent just because macOS reused the PID.
        let idx = if let Some(&idx) = listeners.get(&pid) {
            if live[idx].started_at.as_deref() != Some(started) {
                continue;
            }
            idx
        } else {
            // A shell that didn't exec must still be alive, with one direct
            // listening child that isn't itself another launchd job.
            let Some(&Some(idx)) = children.get(&pid) else {
                continue;
            };
            if live[idx].pid.is_some_and(|p| agents.contains_key(&p))
                || live[idx].started_at.is_none()
                || process_started_at(pid).map(|t| t.to_rfc3339()).as_deref() != Some(started)
            {
                continue;
            }
            idx
        };
        let Ok([agent, listener]) = live.get_disjoint_mut([job, idx]) else {
            continue;
        };
        // Two explicitly saved configurations can have separate health URLs
        // and histories. Neither registration should disappear from the editor.
        if agent.registry_id.is_some() && listener.registry_id.is_some() {
            continue;
        }
        attach_launch_agent(listener, agent);
        merged.push(job);
    }
    merged.sort_unstable();
    for idx in merged.into_iter().rev() {
        live.swap_remove(idx);
    }
}

fn attach_launch_agent(listener: &mut Deployment, agent: &mut Deployment) {
    // Keep the listener's actual PID and creation time together for inspection.
    // The LaunchAgent's plist, not that PID, owns the lifecycle controls.
    listener.source = DeploymentSource::Launchd;
    listener.service_ref = agent.service_ref.take();
    listener.start_cmd = agent.start_cmd.take();
    listener.launcher = agent
        .binary_name
        .take()
        .map(|label| format!("launchd ({label})"));
    if listener.cwd.is_none() {
        listener.cwd = agent.cwd.take();
    }
    if listener.framework.is_none() {
        listener.framework = agent.framework.take();
    }
    if listener.registry_id.is_none() {
        listener.group_name = std::mem::take(&mut agent.group_name);
        listener.notes = std::mem::take(&mut agent.notes);
        listener.tags = std::mem::take(&mut agent.tags);
        listener.is_system_noise = agent.is_system_noise;
    }
    // Keep the process key for unregistered listeners. It owns prior manual
    // health checks and allows missing scans to preserve the last known state.
    if agent.registry_id.is_some() {
        listener.key = std::mem::take(&mut agent.key);
        listener.registry_id = agent.registry_id.take();
        listener.pinned = agent.pinned;
        listener.name = std::mem::take(&mut agent.name);
        if agent.url.is_some() {
            listener.url = agent.url.take();
        }
        listener.health_url = agent.health_url.take();
        listener.health_interval_secs = agent.health_interval_secs;
        listener.auto_check = agent.auto_check;
    }
    for path in agent.log_paths.drain(..) {
        if !listener.log_paths.contains(&path) {
            listener.log_paths.push(path);
        }
    }
}

#[derive(Debug, PartialEq)]
enum RegistrationMatch {
    Found(usize),
    Incomplete,
    Absent,
}

fn find_matching_live(
    live: &[Deployment],
    used: &HashSet<usize>,
    reg: &RegistryEntry,
) -> RegistrationMatch {
    let mut result = RegistrationMatch::Absent;
    let cmd = reg.match_cmd.as_deref().filter(|s| !s.trim().is_empty());
    let cwd = reg.match_cwd.as_deref().filter(|s| !s.trim().is_empty());
    for (idx, item) in live.iter().enumerate() {
        if used.contains(&idx) || item.source != reg.source {
            continue;
        }
        // Every configured constraint must hold. A reused port or display name
        // alone must never direct a lifecycle action at another service.
        let matches = match reg.source {
            DeploymentSource::Docker | DeploymentSource::Brew | DeploymentSource::Launchd => {
                match reg.service_ref.as_deref().filter(|s| !s.trim().is_empty()) {
                    Some(reference) => item.service_ref.as_deref() == Some(reference),
                    None => item.name.eq_ignore_ascii_case(&reg.name),
                }
            }
            DeploymentSource::Process => {
                if (reg.match_port.is_none() && cmd.is_none())
                    || reg
                        .match_port
                        .is_some_and(|p| !item.ports.iter().any(|b| b.port == p))
                    || cmd
                        .zip(item.command.as_deref())
                        .is_some_and(|(s, actual)| !actual.contains(s))
                    || cwd
                        .zip(item.cwd.as_deref())
                        .is_some_and(|(dir, actual)| Path::new(dir) != Path::new(actual))
                {
                    continue;
                }
                if (cmd.is_some() && item.command.is_none())
                    || (cwd.is_some() && item.cwd.is_none())
                {
                    // A matching port or other known field with incomplete
                    // metadata cannot safely authorize a second start.
                    if reg.match_port.is_some()
                        || cmd.zip(item.command.as_deref()).is_some()
                        || cwd.zip(item.cwd.as_deref()).is_some()
                    {
                        result = RegistrationMatch::Incomplete;
                    }
                    continue;
                }
                true
            }
        };
        if matches {
            return RegistrationMatch::Found(idx);
        }
    }
    result
}

fn status_rank(s: &DeploymentStatus) -> u8 {
    match s {
        DeploymentStatus::Crashed => 0,
        DeploymentStatus::Degraded => 1,
        DeploymentStatus::Error => 2,
        DeploymentStatus::Running => 3,
        DeploymentStatus::Stopped => 4,
    }
}

fn parse_lsof_endpoint(raw: &str) -> Option<PortBinding> {
    let cleaned = raw.trim_end_matches(" (LISTEN)").trim();
    let idx = cleaned.rfind(':')?;
    let host = cleaned[..idx].trim_matches(|c| c == '[' || c == ']');
    let port = cleaned[idx + 1..].parse::<u16>().ok()?;
    Some(PortBinding {
        port,
        bind_addr: host.to_string(),
        protocol: "TCP".to_string(),
    })
}

struct PsRow {
    ppid: u32,
    cpu: f32,
    rss_kb: u64,
    uptime_secs: Option<u64>,
    command: String,
}

fn fetch_ps_details(pid_csv: &str, deadline: Instant) -> Option<HashMap<u32, PsRow>> {
    let mut map = HashMap::new();
    let out = probe_text(
        "/bin/ps",
        &[
            "-ww",
            "-p",
            pid_csv,
            "-o",
            "pid=,ppid=,%cpu=,rss=,etime=,command=",
        ],
        deadline,
    )?;

    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_s) = parts.next() else { continue };
        let Some(ppid_s) = parts.next() else { continue };
        let Some(cpu_s) = parts.next() else { continue };
        let Some(rss_s) = parts.next() else { continue };
        let Some(etime_s) = parts.next() else {
            continue;
        };

        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        let ppid = ppid_s.parse::<u32>().unwrap_or(0);
        let cpu = cpu_s.parse::<f32>().unwrap_or(0.0);
        let rss_kb = rss_s.parse::<u64>().unwrap_or(0);
        let uptime_secs = parse_etime_to_secs(etime_s);

        // Extract remaining command string faithfully
        let cmd_start = find_nth_token_offset(trimmed, 5).unwrap_or(trimmed.len());
        let command = trimmed[cmd_start..].trim().to_string();

        map.insert(
            pid,
            PsRow {
                ppid,
                cpu,
                rss_kb,
                uptime_secs,
                command,
            },
        );
    }

    (!map.is_empty()).then_some(map)
}

fn find_nth_token_offset(s: &str, n: usize) -> Option<usize> {
    let mut in_ws = true;
    let mut count = 0;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            in_ws = true;
        } else if in_ws {
            if count == n {
                return Some(idx);
            }
            count += 1;
            in_ws = false;
        }
    }
    None
}

fn parse_etime_to_secs(etime: &str) -> Option<u64> {
    // Formats: mm:ss, hh:mm:ss, dd-hh:mm:ss
    let (days, rest) = if let Some((d, r)) = etime.split_once('-') {
        (d.parse::<u64>().ok()?, r)
    } else {
        (0, etime)
    };
    let mut fields = rest.rsplit(':');
    let seconds = fields.next()?.parse::<u64>().ok()?;
    let minutes = fields.next()?.parse::<u64>().ok()?;
    let hours = fields
        .next()
        .map(str::parse::<u64>)
        .transpose()
        .ok()?
        .unwrap_or(0);
    if fields.next().is_some() || seconds >= 60 || minutes >= 60 {
        return None;
    }
    days.checked_mul(24)?
        .checked_add(hours)?
        .checked_mul(60)?
        .checked_add(minutes)?
        .checked_mul(60)?
        .checked_add(seconds)
}

// Fetch just the cwd of each listener directly. This avoids a second full
// lsof invocation and preserves paths containing spaces or newlines.
fn process_cwd(pid: u32) -> Option<String> {
    let pid = i32::try_from(pid).ok().filter(|&n| n > 0)?;
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of_val(&info) as i32;
    // SAFETY: PROC_PIDVNODEPATHINFO accepts a proc_vnodepathinfo of this size.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if bytes != size {
        return None;
    }
    // SAFETY: the kernel returned the full structure. Bound the string read to
    // the path field even if the kernel cannot fit a trailing NUL.
    let path = unsafe { info.assume_init() }.pvi_cdir.vip_path;
    let bytes = path.as_flattened();
    let end = bytes.iter().position(|&b| b == 0)?;
    if end == 0 {
        return None;
    }
    String::from_utf8(bytes[..end].iter().map(|&b| b as u8).collect()).ok()
}

fn derive_binary_name(command: Option<&str>, lsof_comm: &str) -> String {
    if let Some(cmd) = command {
        if let Some(first) = cmd.split_whitespace().next() {
            if let Some(file) = Path::new(first).file_name().and_then(|s| s.to_str()) {
                if !file.is_empty() {
                    return file.to_string();
                }
            }
        }
    }
    lsof_comm.replace("\\x20", " ")
}

fn classify_noise(
    lsof_comm: &str,
    binary_name: &str,
    command: Option<&str>,
    cwd: Option<&str>,
) -> bool {
    let comm_lc = lsof_comm.to_lowercase();
    let bin_lc = binary_name.to_lowercase();
    let cmd_lc = command.unwrap_or_default().to_lowercase();

    for pat in SYSTEM_NOISE_COMMANDS {
        if comm_lc.starts_with(pat) || bin_lc.starts_with(pat) {
            return true;
        }
    }
    if cmd_lc.contains("/system/library/")
        || cmd_lc.contains("/usr/libexec/")
        || cmd_lc.contains("/applications/visual studio code.app")
        || cmd_lc.contains("/applications/antigravity.app")
        || cmd_lc.contains("/applications/t3 code.app")
        || cmd_lc.contains("/.t3/tools/cloudflared/")
        || cmd_lc.contains("antigravity-acp")
    {
        return true;
    }
    if let Some(c) = cwd {
        if c == "/" && (bin_lc.contains("helper") || bin_lc.contains("agent")) {
            return true;
        }
    }
    false
}

fn derive_friendly_name(
    lsof_comm: &str,
    binary_name: &str,
    command: Option<&str>,
    cwd: Option<&str>,
) -> (String, String) {
    let bin_lc = binary_name.to_lowercase();
    let home = dirs::home_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let cwd_folder = cwd
        .filter(|c| !c.is_empty() && *c != "/" && *c != home.as_str())
        .and_then(|c| Path::new(c).file_name().and_then(|s| s.to_str()))
        .map(|s| s.to_string());

    // Special case: python -m http.server --directory <dir>
    if let Some(cmd) = command {
        if cmd.contains("--directory ") {
            if let Some(after) = cmd.split("--directory ").nth(1) {
                if let Some(dir_tok) = after.split_whitespace().next() {
                    if let Some(base) = Path::new(dir_tok).file_name().and_then(|s| s.to_str()) {
                        return (base.to_string(), base.to_string());
                    }
                }
            }
        }
    }

    if GENERIC_RUNTIMES.contains(&bin_lc.as_str()) {
        if let Some(folder) = &cwd_folder {
            return (folder.clone(), folder.clone());
        }
        // Fallback to script filename
        if let Some(cmd) = command {
            for tok in cmd.split_whitespace().skip(1) {
                if !tok.starts_with('-') {
                    if let Some(f) = Path::new(tok).file_stem().and_then(|s| s.to_str()) {
                        if !f.is_empty() && f != "index" && f != "main" {
                            return (f.to_string(), f.to_string());
                        }
                    }
                }
            }
        }
    }

    let clean_bin = if binary_name.is_empty() {
        lsof_comm.replace("\\x20", " ")
    } else {
        binary_name.to_string()
    };

    let group = cwd_folder.unwrap_or_else(|| clean_bin.clone());
    (clean_bin, group)
}

fn probe_git(root: &str, deadline: Instant) -> Option<GitInfo> {
    // Read branch, revision and dirty state together. Suppress optional index
    // writes and ahead/behind traversal, neither of which is needed to display Git.
    let status = probe_text(
        "git",
        &[
            "--no-optional-locks",
            "-C",
            root,
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
        ],
        deadline,
    )?;
    parse_git_status(root, &status)
}

fn parse_git_status(root: &str, status: &str) -> Option<GitInfo> {
    let mut lines = status.lines();
    let oid = lines.next()?.strip_prefix("# branch.oid ")?;
    let branch = lines.next()?.strip_prefix("# branch.head ")?;
    let repo_name = Path::new(root).file_name()?.to_str()?.to_owned();
    Some(GitInfo {
        repo_name,
        root_path: root.to_owned(),
        branch: if branch == "(detached)" {
            "HEAD"
        } else {
            branch
        }
        .to_owned(),
        commit: if oid == "(initial)" {
            String::new()
        } else {
            oid.get(..7)?.to_owned()
        },
        dirty: lines.any(|line| !line.starts_with("# ")),
    })
}

fn discover_docker(deadline: Instant) -> Option<Vec<Deployment>> {
    let out = probe_text("docker", &["ps", "-a", "--format", "{{json .}}"], deadline)?;
    let mut list = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let v = serde_json::from_str::<Value>(trimmed).ok()?;
        let id = v["ID"].as_str()?.to_string();
        let name = v["Names"].as_str().unwrap_or(&id).to_string();
        let image = v["Image"].as_str().unwrap_or_default().to_string();
        let state = v["State"].as_str()?.to_lowercase();
        let ports_raw = v["Ports"].as_str().unwrap_or_default();
        let labels = v["Labels"].as_str().unwrap_or_default();

        let status = match state.as_str() {
            "running" => DeploymentStatus::Running,
            "exited" | "created" | "paused" => DeploymentStatus::Stopped,
            "dead" | "restarting" => DeploymentStatus::Error,
            _ => DeploymentStatus::Stopped,
        };

        let ports = parse_docker_ports(ports_raw);
        let primary_port = ports.iter().find(|p| p.protocol == "TCP").map(|p| p.port);
        let url = primary_port.map(|p| format!("http://127.0.0.1:{}", p));

        let compose_project = labels.split(',').find_map(|kv| {
            kv.strip_prefix("com.docker.compose.project=")
                .map(|s| s.to_string())
        });

        let framework = detect_framework_from_cmd_and_port(&name, Some(&image), primary_port);
        list.push(Deployment {
            key: format!("docker:{}", name),
            registry_id: None,
            pinned: false,
            name: name.clone(),
            group_name: compose_project.unwrap_or_else(|| "Docker".to_string()),
            notes: format!("Image: {}", image),
            tags: vec!["docker".to_string()],
            source: DeploymentSource::Docker,
            status,
            is_system_noise: false,
            pid: None,
            ppid: None,
            ports,
            primary_port,
            url,
            command: Some(format!("docker container {} ({})", name, image)),
            start_cmd: Some(format!("docker start {}", name)),
            binary_name: Some(image),
            cwd: None,
            service_ref: Some(name),
            cpu_percent: 0.0,
            memory_mb: 0.0,
            started_at: None,
            uptime_secs: None,
            framework,
            http_title: None,
            launcher: Some("Docker".to_string()),
            process_chain: Vec::new(),
            git: None,
            health: None,
            health_url: None,
            health_interval_secs: 30,
            auto_check: false,
            log_paths: Vec::new(),
        });
    }

    Some(list)
}

fn parse_docker_ports(raw: &str) -> Vec<PortBinding> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let Some((host, container)) = part.trim().split_once("->") else {
            continue;
        };
        let Some((addr, port)) = host.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        let protocol = container
            .rsplit_once('/')
            .map_or("tcp", |(_, proto)| proto)
            .to_ascii_uppercase();
        if !out
            .iter()
            .any(|b: &PortBinding| b.port == port && b.protocol == protocol)
        {
            out.push(PortBinding {
                port,
                bind_addr: addr.trim_matches(|c| c == '[' || c == ']').to_string(),
                protocol,
            });
        }
    }
    out
}

fn discover_brew_services(deadline: Instant) -> Option<Vec<Deployment>> {
    let out = probe_text("brew", &["services", "list"], deadline)?;
    let mut list = Vec::new();
    for line in out.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let name = parts[0].to_string();
        let state = parts[1].to_lowercase();
        let status = match state.as_str() {
            "started" => DeploymentStatus::Running,
            "error" => DeploymentStatus::Error,
            _ => DeploymentStatus::Stopped,
        };
        let plist = parts.get(3).map(|s| s.to_string());

        let framework = detect_framework_from_cmd_and_port(&name, None, None);
        list.push(Deployment {
            key: format!("brew:{}", name),
            registry_id: None,
            pinned: false,
            name: name.clone(),
            group_name: "Homebrew".to_string(),
            notes: format!("brew service ({})", state),
            tags: vec!["brew".to_string()],
            source: DeploymentSource::Brew,
            status,
            is_system_noise: false,
            pid: None,
            ppid: None,
            ports: Vec::new(),
            primary_port: None,
            url: None,
            command: Some(format!("brew services start {}", name)),
            start_cmd: Some(format!("brew services start {}", name)),
            binary_name: Some(name.clone()),
            cwd: plist,
            service_ref: Some(name),
            cpu_percent: 0.0,
            memory_mb: 0.0,
            started_at: None,
            uptime_secs: None,
            framework,
            http_title: None,
            launcher: Some("Homebrew".to_string()),
            process_chain: Vec::new(),
            git: None,
            health: None,
            health_url: None,
            health_interval_secs: 30,
            auto_check: false,
            log_paths: Vec::new(),
        });
    }
    Some(list)
}

// plutil streams one JSON value per successful input but skips malformed files.
// Retry only the known-good paths, at most once per batch. Never associate
// partial output with paths by guessing which records were skipped.
fn read_launch_plists<'a>(
    paths: &'a [PathBuf],
    invalid: &mut HashSet<String>,
    deadline: Instant,
) -> Option<Vec<(&'a Path, Value)>> {
    let mut files: Vec<&Path> = paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| path.to_str().is_some())
        .collect();
    for attempt in 0..2 {
        if files.is_empty() {
            return Some(Vec::new());
        }
        let mut args = vec!["-convert", "json", "-o", "-", "--"];
        args.extend(files.iter().filter_map(|p| p.to_str()));
        let output = run_probe("/usr/bin/plutil", &args, deadline).ok()?;
        if output.status.success() {
            let values = serde_json::Deserializer::from_slice(&output.stdout)
                .into_iter::<Value>()
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            if values.len() != files.len() {
                return None;
            }
            return Some(files.into_iter().zip(values).collect());
        }
        if attempt != 0 || output.status.code() != Some(1) {
            return None;
        }
        let errors = std::str::from_utf8(&output.stderr).ok()?;
        let before = files.len();
        files.retain(|path| {
            let name = path.to_string_lossy();
            if errors.lines().any(|line| {
                line.strip_prefix(name.as_ref())
                    .is_some_and(|rest| rest.starts_with(": "))
            }) {
                invalid.insert(name.into_owned());
                return false;
            }
            true
        });
        if files.len() == before {
            return None;
        }
    }
    None
}

fn discover_launch_agents(deadline: Instant) -> Option<LaunchAgents> {
    let mut dirs_to_scan = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs_to_scan.push(home.join("Library/LaunchAgents"));
    }
    dirs_to_scan.push(PathBuf::from("/Library/LaunchAgents"));

    let mut paths = Vec::new();
    for dir in dirs_to_scan {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let path = entry.ok()?.path();
            if path.extension().is_some_and(|e| e == "plist") && path.is_file() {
                paths.push(path);
            }
        }
    }
    let mut result = LaunchAgents::default();
    if paths.is_empty() {
        return Some(result);
    }

    let lc_out = probe_text("/bin/launchctl", &["list"], deadline)?;
    if lc_out.trim().is_empty() {
        return None;
    }
    let mut running_map = HashMap::new();
    for line in lc_out.lines().skip(1) {
        let mut parts = line.split_whitespace();
        if let (Some(pid), Some(code), Some(label)) = (parts.next(), parts.next(), parts.next()) {
            running_map.insert(
                label,
                (pid.parse::<u32>().ok(), code.parse::<i32>().unwrap_or(0)),
            );
        }
    }

    for batch in paths.chunks(32) {
        for (path, v) in read_launch_plists(batch, &mut result.invalid, deadline)? {
            let label = v["Label"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("agent")
                        .to_string()
                });

            if label == LOGIN_PLIST_LABEL {
                continue;
            }

            let cmd = if let Some(arr) = v["ProgramArguments"].as_array() {
                let toks: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
                if toks.is_empty() {
                    v["Program"].as_str().map(|s| s.to_string())
                } else {
                    Some(toks.join(" "))
                }
            } else {
                v["Program"].as_str().map(|s| s.to_string())
            };

            let cwd = v["WorkingDirectory"].as_str().map(|s| s.to_string());
            let mut log_paths = Vec::new();
            if let Some(p) = v["StandardOutPath"].as_str() {
                log_paths.push(p.to_string());
            }
            if let Some(p) = v["StandardErrorPath"].as_str() {
                if !log_paths.iter().any(|path| path == p) {
                    log_paths.push(p.to_string());
                }
            }

            let (pid, status) = match running_map.get(label.as_str()) {
                Some((Some(p), _)) => (Some(*p), DeploymentStatus::Running),
                Some((None, code)) if *code != 0 => (None, DeploymentStatus::Error),
                _ => (None, DeploymentStatus::Stopped),
            };

            let short_name = label.rsplit('.').next().unwrap_or(&label).to_string();
            let is_noise = label.starts_with("com.apple.")
                || label.contains("valvesoftware")
                || label.contains("google.keystone");

            let framework = detect_framework_from_cmd_and_port(&label, cmd.as_deref(), None);
            result.items.push(Deployment {
                key: format!("launchd:{}", label),
                registry_id: None,
                pinned: false,
                name: short_name,
                group_name: "LaunchAgents".to_string(),
                notes: label.clone(),
                tags: vec!["launchd".to_string()],
                source: DeploymentSource::Launchd,
                status,
                is_system_noise: is_noise,
                pid,
                ppid: None,
                ports: Vec::new(),
                primary_port: None,
                url: None,
                command: cmd,
                start_cmd: Some(format!("launchctl load {}", path.to_string_lossy())),
                binary_name: Some(label.clone()),
                cwd,
                service_ref: Some(path.to_string_lossy().to_string()),
                cpu_percent: 0.0,
                memory_mb: 0.0,
                started_at: pid
                    .and_then(process_started_at)
                    .map(|time| time.to_rfc3339()),
                uptime_secs: None,
                framework,
                http_title: None,
                launcher: Some("launchd".to_string()),
                process_chain: Vec::new(),
                git: None,
                health: None,
                health_url: None,
                health_interval_secs: 30,
                auto_check: false,
                log_paths,
            });
        }
    }
    Some(result)
}

fn fetch_process_tree_table(deadline: Instant) -> ProcessTree {
    let mut map = HashMap::new();
    let Some(out) = probe_text("/bin/ps", &["-axo", "pid=,ppid=,comm="], deadline) else {
        return map;
    };
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let comm_offset = find_nth_token_offset(trimmed, 2).unwrap_or(trimmed.len());
        let comm_full = trimmed[comm_offset..].trim();
        let short = Path::new(comm_full)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(comm_full)
            .to_string();
        map.insert(pid, (ppid, short));
    }
    map
}

fn resolve_launcher_and_chain(
    pid: u32,
    tree: &ProcessTree,
) -> (Option<String>, Vec<AncestorProcess>) {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = tree.get(&pid).map(|(ppid, _)| *ppid).unwrap_or(0);

    for _ in 0..16 {
        if cur == 0 || !visited.insert(cur) {
            break;
        }
        if let Some((next_ppid, name)) = tree.get(&cur) {
            chain.push(AncestorProcess {
                pid: cur,
                name: name.clone(),
            });
            if cur == 1 {
                break;
            }
            cur = *next_ppid;
        } else {
            break;
        }
    }

    // Prefer highest-priority launcher: AI coding agents > IDEs > Terminals/Multiplexers > launchd
    let mut best: Option<(u8, String)> = None;
    for anc in &chain {
        if let Some((prio, label)) = classify_launcher(&anc.name) {
            if best.as_ref().map(|(p, _)| prio < *p).unwrap_or(true) {
                best = Some((prio, label.to_string()));
            }
        }
    }

    (best.map(|(_, l)| l), chain)
}

fn classify_launcher(proc_name: &str) -> Option<(u8, &'static str)> {
    let lower = proc_name.to_ascii_lowercase();
    // Priority 1: AI coding agents
    if lower.contains("claude") {
        return Some((1, "Claude Code"));
    }
    if lower.contains("codex") {
        return Some((1, "Codex"));
    }
    if lower.contains("opencode") {
        return Some((1, "OpenCode"));
    }
    if lower.contains("antigravity") {
        return Some((1, "Antigravity"));
    }
    if lower.contains("t3-code") || lower.contains("t3 code") {
        return Some((1, "T3 Code"));
    }
    if lower.contains("aider") {
        return Some((1, "Aider"));
    }

    // Priority 2: IDEs & editors
    if lower.contains("cursor") {
        return Some((2, "Cursor"));
    }
    if lower.contains("windsurf") {
        return Some((2, "Windsurf"));
    }
    if lower == "code" || lower.contains("code helper") || lower.contains("visual studio code") {
        return Some((2, "VS Code"));
    }
    if lower == "zed" || lower.contains("zed-") {
        return Some((2, "Zed"));
    }
    if lower.contains("xcode") {
        return Some((2, "Xcode"));
    }
    if lower.contains("webstorm")
        || lower.contains("intellij")
        || lower.contains("idea")
        || lower.contains("goland")
        || lower.contains("pycharm")
        || lower.contains("rustrover")
    {
        return Some((2, "JetBrains IDE"));
    }

    // Priority 3: Terminals & multiplexers
    if lower.contains("ghostty") {
        return Some((3, "Ghostty"));
    }
    if lower.contains("iterm") {
        return Some((3, "iTerm2"));
    }
    if lower.contains("warp") {
        return Some((3, "Warp"));
    }
    if lower == "terminal" {
        return Some((3, "Terminal"));
    }
    if lower.contains("alacritty") {
        return Some((3, "Alacritty"));
    }
    if lower.contains("wezterm") {
        return Some((3, "WezTerm"));
    }
    if lower == "kitty" {
        return Some((3, "Kitty"));
    }
    if lower == "tmux" || lower.starts_with("tmux:") {
        return Some((4, "tmux"));
    }
    if lower == "screen" {
        return Some((4, "screen"));
    }

    // Priority 5: Process managers / containers / launchd
    if lower.contains("pm2") {
        return Some((5, "PM2"));
    }
    if lower.contains("docker") || lower.contains("colima") || lower.contains("orbstack") {
        return Some((5, "Docker"));
    }
    if lower == "launchd" {
        return Some((6, "launchd"));
    }
    None
}

fn detect_framework_from_cmd_and_port(
    binary: &str,
    command: Option<&str>,
    port: Option<u16>,
) -> Option<String> {
    let hay = format!(
        "{} {}",
        binary.to_ascii_lowercase(),
        command.unwrap_or("").to_ascii_lowercase()
    );

    let rules: &[(&[&str], &str)] = &[
        (
            &["next-server", "next dev", "next start", "/.bin/next"],
            "Next.js",
        ),
        (&["nuxt", "nitropack"], "Nuxt"),
        (&["vite", "/.bin/vite"], "Vite"),
        (&["astro"], "Astro"),
        (&["svelte-kit", "sveltekit"], "SvelteKit"),
        (&["remix"], "Remix"),
        (&["webpack-dev-server"], "Webpack"),
        (&["storybook"], "Storybook"),
        (&["uvicorn", "fastapi"], "FastAPI"),
        (&["gunicorn"], "Gunicorn"),
        (&["manage.py runserver", "django"], "Django"),
        (&["flask"], "Flask"),
        (&["streamlit"], "Streamlit"),
        (&["gradio"], "Gradio"),
        (&["rails", "puma"], "Rails"),
        (&["bun"], "Bun"),
        (&["deno"], "Deno"),
        (&["postgres", "postgresql"], "PostgreSQL"),
        (&["redis-server", "redis"], "Redis"),
        (&["valkey"], "Valkey"),
        (&["mongod", "mongo"], "MongoDB"),
        (&["mysqld", "mariadb", "mysql"], "MySQL"),
        (&["clickhouse"], "ClickHouse"),
        (&["nginx"], "Nginx"),
        (&["caddy"], "Caddy"),
        (&["traefik"], "Traefik"),
        (&["ollama"], "Ollama"),
        (&["llama-server", "vllm", "sglang"], "LLM Server"),
        (&["minio"], "MinIO"),
        (&["rabbitmq"], "RabbitMQ"),
        (&["nats-server"], "NATS"),
        (&["elasticsearch"], "Elasticsearch"),
        (&["meilisearch"], "Meilisearch"),
    ];

    for (needles, label) in rules {
        if needles.iter().any(|n| hay.contains(n)) {
            return Some((*label).to_string());
        }
    }

    if let Some(p) = port {
        match p {
            5432 => return Some("PostgreSQL".to_string()),
            6379 => return Some("Redis".to_string()),
            27017 => return Some("MongoDB".to_string()),
            3306 => return Some("MySQL".to_string()),
            11434 => return Some("Ollama".to_string()),
            _ => {}
        }
    }

    None
}

fn read_manifest(path: PathBuf) -> Option<String> {
    use std::io::Read;
    // These files belong to other processes. Skip pipes, devices and oversized files.
    const MAX_BYTES: u64 = 1024 * 1024;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut contents = String::with_capacity(meta.len() as usize);
    file.take(MAX_BYTES).read_to_string(&mut contents).ok()?;
    contents.make_ascii_lowercase();
    Some(contents)
}

fn detect_framework_from_dir(dir: &str) -> Option<String> {
    let root = Path::new(dir);

    // Inspect package.json dependencies
    if let Some(lower) = read_manifest(root.join("package.json")) {
        let pkg_rules: &[(&str, &str)] = &[
            ("\"next\"", "Next.js"),
            ("\"nuxt\"", "Nuxt"),
            ("\"astro\"", "Astro"),
            ("\"@sveltejs/kit\"", "SvelteKit"),
            ("\"@remix-run/", "Remix"),
            ("\"vite\"", "Vite"),
            ("\"nestjs\"", "NestJS"),
            ("\"@nestjs/core\"", "NestJS"),
            ("\"fastify\"", "Fastify"),
            ("\"hono\"", "Hono"),
            ("\"express\"", "Express"),
            ("\"elysia\"", "Elysia"),
        ];
        for (needle, label) in pkg_rules {
            if lower.contains(needle) {
                return Some((*label).to_string());
            }
        }
    }

    // Inspect Cargo.toml
    if let Some(lower) = read_manifest(root.join("Cargo.toml")) {
        if lower.contains("axum") {
            return Some("Axum".to_string());
        }
        if lower.contains("actix-web") {
            return Some("Actix".to_string());
        }
        if lower.contains("rocket") {
            return Some("Rocket".to_string());
        }
        if lower.contains("poem") {
            return Some("Poem".to_string());
        }
        if lower.contains("tonic") {
            return Some("Tonic gRPC".to_string());
        }
        return Some("Rust".to_string());
    }

    // Inspect pyproject.toml / requirements.txt
    if let Some(lower) = read_manifest(root.join("pyproject.toml")) {
        if lower.contains("fastapi") {
            return Some("FastAPI".to_string());
        }
        if lower.contains("django") {
            return Some("Django".to_string());
        }
        if lower.contains("flask") {
            return Some("Flask".to_string());
        }
        if lower.contains("litestar") {
            return Some("Litestar".to_string());
        }
    }

    if root.join("go.mod").exists() {
        return Some("Go".to_string());
    }
    if root.join("Gemfile").exists() {
        return Some("Rails".to_string());
    }
    None
}

fn sanitize_key_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lsof_endpoint_handles_ipv4_ipv6_and_wildcards() {
        let v4 = parse_lsof_endpoint("127.0.0.1:3000 (LISTEN)").unwrap();
        assert_eq!(v4.port, 3000);
        assert_eq!(v4.bind_addr, "127.0.0.1");

        let star = parse_lsof_endpoint("*:5173 (LISTEN)").unwrap();
        assert_eq!(star.port, 5173);
        assert_eq!(star.bind_addr, "*");

        let v6 = parse_lsof_endpoint("[::1]:8080 (LISTEN)").unwrap();
        assert_eq!(v6.port, 8080);
        assert_eq!(v6.bind_addr, "::1");

        assert!(parse_lsof_endpoint("not-a-port").is_none());
    }

    #[test]
    fn parse_etime_to_secs_parses_all_ps_formats() {
        assert_eq!(parse_etime_to_secs("04:15"), Some(255));
        assert_eq!(parse_etime_to_secs("02:10:05"), Some(7805));
        assert_eq!(parse_etime_to_secs("3-01:02:03"), Some(3 * 86400 + 3723));
        assert_eq!(parse_etime_to_secs("bad"), None);
        assert_eq!(parse_etime_to_secs("01:bad:02"), None);
        assert_eq!(parse_etime_to_secs("18446744073709551615-00:00:00"), None);
    }

    #[test]
    fn find_nth_token_offset_locates_command_column() {
        let row = "  1234  567  1.2  45000  01:20  /usr/local/bin/node server.js --port 3000";
        let off = find_nth_token_offset(row, 5).unwrap();
        assert_eq!(&row[off..], "/usr/local/bin/node server.js --port 3000");
        assert!(find_nth_token_offset("one two", 5).is_none());
    }

    #[test]
    fn parse_docker_ports_deduplicates_ipv4_and_ipv6_bindings() {
        let ports = parse_docker_ports(
            "0.0.0.0:5432->5432/tcp, [::]:5432->5432/tcp, 127.0.0.1:8080->80/tcp, 9000/tcp",
        );
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].port, 5432);
        assert_eq!(ports[0].bind_addr, "0.0.0.0");
        assert_eq!(ports[1].port, 8080);
        assert_eq!(ports[1].bind_addr, "127.0.0.1");
    }

    #[test]
    fn docker_ports_preserve_transports_on_the_same_host_port() {
        let ports = parse_docker_ports("0.0.0.0:53->53/udp, 0.0.0.0:53->53/tcp");
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].protocol, "UDP");
        assert_eq!(ports[1].protocol, "TCP");
    }

    #[test]
    fn git_status_distinguishes_headers_from_file_changes() {
        let status = "# branch.oid 123456789ab\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +1 -0\n";
        let clean = parse_git_status("/test/repo", status).unwrap();
        assert_eq!(clean.branch, "main");
        assert_eq!(clean.commit, "1234567");
        assert!(!clean.dirty);
        let dirty = parse_git_status("/test/repo", &format!("{status}? new file\n")).unwrap();
        assert!(dirty.dirty);
        assert!(parse_git_status("/test/repo", "malformed").is_none());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn batch_plist_conversion_keeps_paths_aligned_when_one_file_is_corrupt() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let paths = [
            root.join("one.plist"),
            root.join("bad.plist"),
            root.join("two.plist"),
        ];
        std::fs::write(&paths[0], r#"{"Label":"first"}"#).unwrap();
        std::fs::write(&paths[1], "invalid plist content").unwrap();
        std::fs::write(&paths[2], r#"{"Label":"last"}"#).unwrap();

        let mut invalid = HashSet::new();
        let plists =
            read_launch_plists(&paths, &mut invalid, Instant::now() + PROBE_BUDGET).unwrap();
        assert_eq!(invalid.len(), 1);
        assert!(invalid.contains(paths[1].to_str().unwrap()));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(plists.len(), 2);
        assert_eq!(plists[0].0, paths[0]);
        assert_eq!(plists[0].1["Label"], "first");
        assert_eq!(plists[1].0, paths[2]);
        assert_eq!(plists[1].1["Label"], "last");
    }

    fn fixture() -> (DiscoveryEngine, RegistryEntry, Deployment) {
        let engine = DiscoveryEngine::new(Arc::new(Storage::open_in_memory().unwrap()));
        let reg = RegistryEntry {
            id: "service".into(),
            name: "Fixture".into(),
            notes: String::new(),
            tags: vec![],
            source: DeploymentSource::Process,
            match_port: Some(8000),
            match_cmd: Some("node".into()),
            match_cwd: Some("/test/app".into()),
            service_ref: None,
            start_cmd: Some("npm start".into()),
            cwd: None,
            url: Some("http://localhost:8000".into()),
            health_url: Some("http://localhost:8000/health".into()),
            health_interval_secs: 75,
            auto_check: true,
            pinned: true,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let mut dep = engine
            .reconcile_with_registry(
                Vec::new(),
                std::slice::from_ref(&reg),
                Instant::now() + PROBE_BUDGET,
            )
            .remove(0);
        dep.pid = Some(42);
        dep.status = DeploymentStatus::Running;
        dep.command = Some("node app.js".into());
        dep.cwd = reg.match_cwd.clone();
        dep.start_cmd = None;
        (engine, reg, dep)
    }

    #[test]
    fn kernel_cwd_matches_current_directory_and_rejects_non_processes() {
        let cwd = process_cwd(std::process::id()).unwrap();
        assert_eq!(Path::new(&cwd), std::env::current_dir().unwrap());
        assert_eq!(process_cwd(0), None);
        assert_eq!(process_cwd(u32::MAX), None);
    }

    fn wrapper_fixture() -> (DiscoveryEngine, RegistryEntry, Deployment, Deployment) {
        let (engine, reg, mut listener) = fixture();
        listener.key = "proc:node:8000".into();
        listener.registry_id = None;
        listener.pinned = false;
        listener.health_url = None;
        listener.auto_check = false;
        listener.started_at = Some("listener-start".into());
        listener.binary_name = Some("node".into());
        listener.cpu_percent = 3.5;
        listener.memory_mb = 47.0;
        listener.uptime_secs = Some(12);
        listener.log_paths = vec!["/tmp/worker.log".into()];
        let mut agent = listener.clone();
        agent.source = DeploymentSource::Launchd;
        agent.key = "launchd:org.example.worker".into();
        agent.name = "worker".into();
        agent.notes = "org.example.worker".into();
        agent.binary_name = Some(agent.notes.clone());
        agent.service_ref = Some("/tmp/worker.plist".into());
        agent.command = Some("/tmp/wrapper.sh".into());
        agent.ports.clear();
        agent.primary_port = None;
        agent.url = None;
        agent.cpu_percent = 0.0;
        agent.memory_mb = 0.0;
        agent.uptime_secs = None;
        agent.log_paths.push("/tmp/stderr.log".into());
        (engine, reg, listener, agent)
    }

    #[test]
    fn exec_wrapper_keeps_agent_controls_and_listener_metrics_once() {
        let (engine, _, listener, agent) = wrapper_fixture();
        let live = engine.reconcile_with_registry(
            vec![listener.clone(), agent.clone()],
            &[],
            Instant::now() + PROBE_BUDGET,
        );
        let snapshot = engine.build_snapshot(live, false);
        assert_eq!(snapshot.deployments.len(), 1);
        let merged = &snapshot.deployments[0];
        assert_eq!(merged.source, DeploymentSource::Launchd);
        assert_eq!(merged.key, listener.key);
        assert_eq!(merged.name, listener.name);
        assert_eq!(merged.notes, agent.notes);
        assert_eq!(merged.service_ref, agent.service_ref);
        assert_eq!(merged.command, listener.command);
        assert_eq!(merged.binary_name, listener.binary_name);
        assert_eq!(merged.ports, listener.ports);
        assert_eq!(merged.primary_port, Some(8000));
        assert_eq!(merged.url, listener.url);
        assert_eq!(merged.uptime_secs, listener.uptime_secs);
        assert_eq!(merged.log_paths, agent.log_paths);
        assert_eq!(snapshot.summary.active_deployments, 1);
        assert_eq!(snapshot.summary.total_memory_mb, 47.0);
        assert_eq!(snapshot.summary.total_cpu_percent, 3.5);
    }

    #[test]
    fn listener_outage_preserves_wrapper_health_and_emits_no_lifecycle_events() {
        for source in [
            None,
            Some(DeploymentSource::Process),
            Some(DeploymentSource::Launchd),
        ] {
            let (engine, mut reg, listener, agent) = wrapper_fixture();
            engine
                .storage
                .set_bool_setting(notify::SETTING_NOTIFICATIONS_ENABLED, false)
                .unwrap();
            let key = if source.is_some() {
                format!("reg:{}", reg.id)
            } else {
                listener.key.clone()
            };
            let registry = source.map(|source| {
                if source == DeploymentSource::Launchd {
                    reg.service_ref = agent.service_ref.clone();
                }
                reg.source = source;
                reg
            });
            let scan = |available: bool| {
                engine.finish_scan(
                    registry.as_slice(),
                    available.then(|| vec![listener.clone()]),
                    Some(vec![]),
                    Some(vec![]),
                    Some(LaunchAgents {
                        items: vec![agent.clone()],
                        ..Default::default()
                    }),
                    Instant::now() + PROBE_BUDGET,
                )
            };
            engine
                .storage
                .record_health_check(&key, Some(200), 7, true, None)
                .unwrap();
            let first = scan(true);
            let missed = scan(false);
            let recovered = scan(true);
            assert!(missed.events.is_empty());
            assert!(recovered.events.is_empty());
            for snapshot in [first, recovered] {
                assert_eq!(snapshot.deployments.len(), 1);
                let row = &snapshot.deployments[0];
                assert_eq!(row.key, key);
                assert_eq!(row.health.as_ref().unwrap().last_latency_ms, Some(7));
            }
        }
    }

    #[test]
    fn wrapper_child_keeps_its_own_identity_and_requires_a_unique_listener() {
        let (_, _, mut listener, mut agent) = wrapper_fixture();
        let wrapper_pid = std::process::id();
        agent.pid = Some(wrapper_pid);
        agent.started_at = Some(process_started_at(wrapper_pid).unwrap().to_rfc3339());
        listener.ppid = agent.pid;
        listener.pid = Some(wrapper_pid + 1);
        let mut live = vec![agent.clone(), listener.clone()];
        merge_launch_agents(&mut live);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].pid, listener.pid);
        assert_eq!(live[0].ppid, agent.pid);
        assert_eq!(live[0].started_at, listener.started_at);
        assert_eq!(live[0].service_ref, agent.service_ref);

        let mut sibling = listener.clone();
        sibling.pid = Some(wrapper_pid + 2);
        let mut ambiguous = vec![listener.clone(), agent.clone(), sibling];
        merge_launch_agents(&mut ambiguous);
        assert_eq!(ambiguous.len(), 3);

        agent.started_at = Some("previous-wrapper".into());
        let mut stale = vec![listener, agent];
        merge_launch_agents(&mut stale);
        assert_eq!(stale.len(), 2);
    }

    #[test]
    fn pid_reuse_unrelated_listeners_and_conflicting_plists_do_not_merge() {
        let (_, _, listener, agent) = wrapper_fixture();
        let mut stale = agent.clone();
        stale.started_at = Some("old-start".into());
        let mut unrelated = agent.clone();
        unrelated.pid = Some(41);
        unrelated.command = listener.command.clone();
        let mut stopped = agent.clone();
        stopped.status = DeploymentStatus::Stopped;
        for other in [stale, unrelated, stopped] {
            let mut live = vec![listener.clone(), other];
            merge_launch_agents(&mut live);
            assert_eq!(live.len(), 2);
        }
        let mut conflict = vec![agent.clone(), listener, agent];
        merge_launch_agents(&mut conflict);
        assert_eq!(conflict.len(), 3);
    }

    #[test]
    fn wrapper_preserves_registrations_and_health_for_either_source() {
        let (engine, reg, listener, agent) = wrapper_fixture();
        let mut job = reg.clone();
        job.id = "job".into();
        job.source = DeploymentSource::Launchd;
        job.service_ref = agent.service_ref.clone();
        job.start_cmd = None;
        for saved in [&reg, &job] {
            let key = format!("reg:{}", saved.id);
            engine
                .storage
                .record_health_check(&key, Some(503), 4, false, None)
                .unwrap();
            let live = engine.reconcile_with_registry(
                vec![agent.clone(), listener.clone()],
                std::slice::from_ref(saved),
                Instant::now() + PROBE_BUDGET,
            );
            let snapshot = engine.build_snapshot(live, false);
            assert_eq!(snapshot.deployments.len(), 1);
            let merged = &snapshot.deployments[0];
            assert_eq!(merged.key, key);
            assert_eq!(merged.registry_id.as_ref(), Some(&saved.id));
            assert_eq!(merged.name, saved.name);
            assert!(merged.pinned && merged.auto_check);
            assert_eq!(merged.source, DeploymentSource::Launchd);
            assert_eq!(merged.service_ref, agent.service_ref);
            assert_eq!(merged.health_url, saved.health_url);
            assert_eq!(merged.health_interval_secs, 75);
            assert_eq!(merged.status, DeploymentStatus::Degraded);
            assert_eq!(merged.health.as_ref().unwrap().last_status_code, Some(503));
        }
        let both = engine.reconcile_with_registry(
            vec![agent, listener],
            &[reg, job],
            Instant::now() + PROBE_BUDGET,
        );
        assert_eq!(both.len(), 2);
        assert!(both
            .iter()
            .all(|d| d.registry_id.is_some() && d.status == DeploymentStatus::Running));
    }

    #[test]
    fn failed_scans_preserve_last_confirmed_state_without_events() {
        let (engine, _, mut pinned) = fixture();
        engine
            .storage
            .set_bool_setting(notify::SETTING_NOTIFICATIONS_ENABLED, false)
            .unwrap();
        let mut discovered = pinned.clone();
        discovered.key = "proc:node:8100".into();
        discovered.pinned = false;
        discovered.registry_id = None;
        engine.track_crashes(&mut [pinned.clone(), discovered.clone()], false);
        let mut unknown = pinned.clone();
        unknown.status = DeploymentStatus::Error;
        engine.track_crashes(std::slice::from_mut(&mut unknown), true);
        assert_eq!(unknown.status, DeploymentStatus::Error);
        assert_eq!(engine.prev_running_keys.lock().unwrap().len(), 2);
        engine.track_crashes(&mut [pinned.clone(), discovered.clone()], false);
        assert!(engine.storage.list_events(10).unwrap().is_empty());

        // Once discovery is conclusive, a real exit must still be detected.
        engine.track_crashes(std::slice::from_mut(&mut unknown), true);
        pinned.status = DeploymentStatus::Stopped;
        let mut recovered = [pinned, discovered];
        engine.track_crashes(&mut recovered, false);
        assert_eq!(recovered[0].status, DeploymentStatus::Crashed);
        let events = engine.storage.list_events(10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "crashed");
    }

    #[test]
    fn invalid_plist_batch_is_isolated_and_respects_expired_deadline() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let paths: Vec<_> = (0..32)
            .map(|i| {
                let path = dir.join(format!("Agent {i}.plist"));
                std::fs::write(&path, b"not a plist").unwrap();
                path
            })
            .collect();
        let mut invalid = HashSet::new();
        let plists =
            read_launch_plists(&paths, &mut invalid, Instant::now() + PROBE_BUDGET).unwrap();
        assert!(plists.is_empty());
        assert_eq!(invalid.len(), paths.len());
        invalid.clear();
        assert!(read_launch_plists(
            &paths,
            &mut invalid,
            Instant::now() - Duration::from_secs(1)
        )
        .is_none());
        assert!(invalid.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn registry_requires_all_constraints_and_preserves_configuration() {
        let (engine, mut reg, dep) = fixture();
        let mut other = dep.clone();
        other.primary_port = Some(9000);
        other.ports[0].port = 9000;
        let mut reused = dep.clone();
        reused.command = Some("different app".into());
        let mut moved = dep.clone();
        moved.cwd = Some("/test/other".into());
        let live = [other, reused, moved, dep.clone()];
        assert_eq!(
            find_matching_live(&live, &HashSet::new(), &reg),
            RegistrationMatch::Found(3)
        );
        assert_eq!(
            find_matching_live(&live, &HashSet::from([3]), &reg),
            RegistrationMatch::Absent
        );

        let reconciled = engine.reconcile_with_registry(
            vec![dep.clone()],
            std::slice::from_ref(&reg),
            Instant::now() + PROBE_BUDGET,
        );
        assert_eq!(reconciled.len(), 1);
        assert_eq!(reconciled[0].start_cmd, reg.start_cmd);
        assert_eq!(reconciled[0].health_interval_secs, 75);
        assert_eq!(reconciled[0].health_url, reg.health_url);

        let mut multi = dep.clone();
        multi
            .ports
            .insert(0, parse_lsof_endpoint("*:3000").unwrap());
        multi.primary_port = Some(3000);
        reg.url = None;
        let reconciled = engine.reconcile_with_registry(
            vec![multi],
            std::slice::from_ref(&reg),
            Instant::now() + PROBE_BUDGET,
        );
        assert_eq!(reconciled[0].primary_port, reg.match_port);
        assert_eq!(reconciled[0].url.as_deref(), Some("http://127.0.0.1:8000"));

        let mut service = dep;
        service.source = DeploymentSource::Docker;
        service.service_ref = Some("other".into());
        reg.source = DeploymentSource::Docker;
        reg.service_ref = Some("target".into());
        assert_eq!(
            find_matching_live(&[service], &HashSet::new(), &reg),
            RegistrationMatch::Absent
        );
    }

    #[test]
    fn missing_required_metadata_never_authorizes_a_new_start() {
        let (engine, reg, known) = fixture();
        let mut unknown = known.clone();
        unknown.cwd = None;
        unknown.key = "proc:node:8000".into();
        unknown.registry_id = None;
        let deployments = engine.reconcile_with_registry(
            vec![unknown.clone()],
            std::slice::from_ref(&reg),
            Instant::now() + PROBE_BUDGET,
        );
        assert_eq!(deployments.len(), 2);
        assert_eq!(deployments[1].status, DeploymentStatus::Error);
        assert_eq!(deployments[1].pid, None);
        let live = [unknown, known];
        assert_eq!(
            find_matching_live(&live, &HashSet::new(), &reg),
            RegistrationMatch::Found(1)
        );
    }

    #[test]
    fn metadata_refresh_applies_probe_results_and_settings_without_lifecycle_changes() {
        let (engine, _, dep) = fixture();
        let key = dep.key.clone();
        let mut snap = engine.build_snapshot(vec![dep], true);
        engine.set_http_title(42, 8000, Some("Recently opened".into()));
        engine
            .storage
            .record_health_check(&key, Some(503), 3, false, None)
            .unwrap();
        engine.refresh_metadata(&mut snap);
        assert_eq!(snap.deployments[0].status, DeploymentStatus::Degraded);
        assert_eq!(snap.summary.attention_count, 1);
        assert_eq!(
            snap.deployments[0].http_title.as_deref(),
            Some("Recently opened")
        );

        engine
            .storage
            .record_health_check(&key, Some(200), 1, true, None)
            .unwrap();
        engine
            .storage
            .set_bool_setting(notify::SETTING_HTTP_TITLE_PROBE_ENABLED, false)
            .unwrap();
        engine.refresh_metadata(&mut snap);
        assert_eq!(snap.deployments[0].status, DeploymentStatus::Running);
        assert_eq!(snap.summary.attention_count, 0);
        assert_eq!(
            snap.deployments[0].health.as_ref().unwrap().uptime_pct,
            Some(50.0)
        );
        assert!(snap.deployments[0].http_title.is_none());
        assert!(snap.summary.docker_available);
        assert!(snap.events.is_empty());
        assert!(engine.prev_running_keys.lock().unwrap().is_empty());
    }

    #[test]
    fn launcher_cache_skips_process_table_until_parent_changes() {
        let (engine, _, _) = fixture();
        let mut tree = Some(HashMap::from([
            (2, (1, "node".into())),
            (1, (0, "launchd".into())),
        ]));
        let first = engine.resolve_launcher_cached(2, 1, &mut tree, Instant::now() + PROBE_BUDGET);
        assert_eq!(first.0.as_deref(), Some("launchd"));
        let mut empty = None;
        assert_eq!(
            engine
                .resolve_launcher_cached(2, 1, &mut empty, Instant::now() + PROBE_BUDGET)
                .0,
            first.0
        );
        assert!(empty.is_none());
        let mut changed = Some(HashMap::from([
            (2, (3, "node".into())),
            (3, (1, "Terminal".into())),
        ]));
        let again =
            engine.resolve_launcher_cached(2, 3, &mut changed, Instant::now() + PROBE_BUDGET);
        assert_eq!(again.0.as_deref(), Some("Terminal"));
    }

    #[test]
    fn runtime_probe_skips_work_on_hits_and_refreshes_expired_values() {
        let cache = Mutex::new(ProbeState::default());
        let mut result = 0;
        thread::scope(|scope| {
            probe_cached(scope, &cache, Duration::from_secs(6), || 1, &mut result)
        });
        thread::scope(|scope| {
            probe_cached(
                scope,
                &cache,
                Duration::from_secs(6),
                || panic!("duplicate probe"),
                &mut result,
            )
        });
        assert_eq!(result, 1);
        thread::scope(|scope| probe_cached(scope, &cache, Duration::ZERO, || 2, &mut result));
        assert_eq!(result, 2);
    }

    #[test]
    fn invalidation_during_a_probe_prevents_stale_cache_writes() {
        let cache = Mutex::new(ProbeState::default());
        let mut result = 0;
        thread::scope(|scope| {
            probe_cached(
                scope,
                &cache,
                Duration::from_secs(6),
                || {
                    cache.lock().unwrap().invalidate();
                    1
                },
                &mut result,
            );
        });
        thread::scope(|scope| {
            probe_cached(scope, &cache, Duration::from_secs(6), || 2, &mut result);
        });
        assert_eq!(result, 2);
    }

    #[test]
    fn classify_noise_filters_macos_daemons_but_keeps_user_apps() {
        assert!(classify_noise(
            "ControlCe",
            "ControlCenter",
            Some("/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter"),
            Some("/")
        ));
        assert!(!classify_noise(
            "node",
            "node",
            Some("node /Users/dev/webapp/server.js"),
            Some("/Users/dev/webapp")
        ));
    }

    #[test]
    fn derive_friendly_name_prefers_project_folder_for_generic_runtimes() {
        let (name, group) = derive_friendly_name(
            "node",
            "node",
            Some("node server.js"),
            Some("/Users/dev/my-api"),
        );
        assert_eq!(name, "my-api");
        assert_eq!(group, "my-api");

        let (dir_name, _) = derive_friendly_name(
            "Python",
            "python3",
            Some("python3 -m http.server 8000 --directory /Users/dev/static-site"),
            Some("/Users/dev"),
        );
        assert_eq!(dir_name, "static-site");
    }

    #[test]
    fn resolve_launcher_and_chain_prefers_highest_priority_ancestor() {
        let mut tree = HashMap::new();
        tree.insert(1, (0, "launchd".to_string()));
        tree.insert(100, (1, "Ghostty".to_string()));
        tree.insert(200, (100, "zsh".to_string()));
        tree.insert(300, (200, "claude".to_string()));
        tree.insert(400, (300, "node".to_string()));

        let (launcher, chain) = resolve_launcher_and_chain(400, &tree);
        // Priority 1 (Claude Code) beats Priority 3 (Ghostty) and Priority 6 (launchd)
        assert_eq!(launcher.as_deref(), Some("Claude Code"));
        assert_eq!(chain.len(), 4);
        assert_eq!(chain[0].pid, 300);
        assert_eq!(chain.last().unwrap().pid, 1);
    }

    #[test]
    fn detect_framework_recognizes_common_stacks_and_well_known_ports() {
        assert_eq!(
            detect_framework_from_cmd_and_port("node", Some("next-server (v16.0.0)"), Some(3000))
                .as_deref(),
            Some("Next.js")
        );
        assert_eq!(
            detect_framework_from_cmd_and_port(
                "node",
                Some("node ./node_modules/.bin/vite"),
                Some(5173)
            )
            .as_deref(),
            Some("Vite")
        );
        assert_eq!(
            detect_framework_from_cmd_and_port("python3", Some("uvicorn app:main"), Some(8000))
                .as_deref(),
            Some("FastAPI")
        );
        assert_eq!(
            detect_framework_from_cmd_and_port("custom-bin", None, Some(5432)).as_deref(),
            Some("PostgreSQL")
        );
        assert_eq!(
            detect_framework_from_cmd_and_port("custom-bin", None, Some(6379)).as_deref(),
            Some("Redis")
        );
    }

    #[test]
    fn derive_binary_name_and_sanitize_key_part() {
        assert_eq!(
            derive_binary_name(Some("/opt/homebrew/bin/redis-server *:6379"), "redis"),
            "redis-server"
        );
        assert_eq!(derive_binary_name(None, "My\\x20App"), "My App");
        assert_eq!(
            sanitize_key_part("My Service/v1:8080"),
            "my_service_v1_8080"
        );
    }
}
