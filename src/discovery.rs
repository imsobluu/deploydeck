mod command;

use crate::models::{
    AncestorProcess, DashboardSnapshot, Deployment, DeploymentSource, DeploymentStatus, GitInfo,
    HealthCheckRecord, HealthSummary, PortBinding, RegistryEntry, SystemSummary,
};
use crate::notify;
use crate::storage::Storage;
use chrono::{Duration as ChronoDuration, Utc};
pub(crate) use command::{run_merged, run_probe};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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

type HttpTitleCache = HashMap<(u32, u16), CachedValue<Option<String>>>;
type DockerCacheEntry = CachedValue<(bool, Vec<Deployment>)>;

pub struct DiscoveryEngine {
    storage: Arc<Storage>,
    git_cache: Mutex<HashMap<String, CachedValue<Option<GitInfo>>>>,
    framework_cache: Mutex<HashMap<String, CachedValue<Option<String>>>>,
    http_title_cache: Mutex<HttpTitleCache>,
    brew_cache: Mutex<Option<CachedValue<Vec<Deployment>>>>,
    docker_cache: Mutex<Option<DockerCacheEntry>>,
    launchd_cache: Mutex<Option<CachedValue<Vec<Deployment>>>>,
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
            http_title_cache: Mutex::new(HashMap::new()),
            brew_cache: Mutex::new(None),
            docker_cache: Mutex::new(None),
            launchd_cache: Mutex::new(None),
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
        *self.brew_cache.lock().unwrap() = None;
        *self.docker_cache.lock().unwrap() = None;
        *self.launchd_cache.lock().unwrap() = None;
    }

    pub fn scan(&self) -> DashboardSnapshot {
        let registry = self.storage.list_registry().unwrap_or_default();

        let mut live_items = self.discover_listening_processes();
        let (docker_available, docker_items) = self.discover_docker_cached();
        let brew_items = self.discover_brew_cached();
        let launchd_items = self.discover_launchd_cached();

        live_items.extend(docker_items);
        live_items.extend(brew_items);
        live_items.extend(launchd_items);

        let mut deployments = self.reconcile_with_registry(live_items, &registry);
        let health_map = self
            .storage
            .recent_health_by_key(deployments.iter().map(|d| d.key.as_str()), 30)
            .unwrap_or_default();
        self.apply_health_and_crash_tracking(&mut deployments, &health_map);

        // Sort: pinned first, then non-noise running, then crashed/stopped, then noise
        deployments.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| a.is_system_noise.cmp(&b.is_system_noise))
                .then_with(|| status_rank(&a.status).cmp(&status_rank(&b.status)))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.primary_port.cmp(&b.primary_port))
        });

        let active_deployments = deployments
            .iter()
            .filter(|d| {
                !d.is_system_noise
                    && (d.status == DeploymentStatus::Running
                        || d.status == DeploymentStatus::Degraded)
            })
            .count();
        let total_pinned = deployments.iter().filter(|d| d.pinned).count();
        let pinned_running = deployments
            .iter()
            .filter(|d| {
                d.pinned
                    && (d.status == DeploymentStatus::Running
                        || d.status == DeploymentStatus::Degraded)
            })
            .count();
        let attention_count = deployments
            .iter()
            .filter(|d| {
                !d.is_system_noise
                    && (d.status == DeploymentStatus::Crashed
                        || d.status == DeploymentStatus::Degraded
                        || d.status == DeploymentStatus::Error
                        || (d.pinned && d.status == DeploymentStatus::Stopped))
            })
            .count();

        let total_memory_mb: f64 = deployments
            .iter()
            .filter(|d| {
                !d.is_system_noise
                    && (d.status == DeploymentStatus::Running
                        || d.status == DeploymentStatus::Degraded)
            })
            .map(|d| d.memory_mb)
            .sum();
        let total_cpu_percent: f32 = deployments
            .iter()
            .filter(|d| {
                !d.is_system_noise
                    && (d.status == DeploymentStatus::Running
                        || d.status == DeploymentStatus::Degraded)
            })
            .map(|d| d.cpu_percent)
            .sum();

        let events = self.storage.list_events(120).unwrap_or_default();

        DashboardSnapshot {
            summary: SystemSummary {
                active_deployments,
                total_pinned,
                pinned_running,
                attention_count,
                total_memory_mb: (total_memory_mb * 10.0).round() / 10.0,
                total_cpu_percent: (total_cpu_percent * 10.0).round() / 10.0,
                docker_available,
                launch_at_login: crate::control::is_launch_at_login_enabled(),
                notifications_enabled: notify::notifications_enabled(&self.storage),
                http_title_probe_enabled: notify::http_title_probe_enabled(&self.storage),
                updated_at: Utc::now(),
            },
            deployments,
            events,
        }
    }

    fn discover_listening_processes(&self) -> Vec<Deployment> {
        let Some(lsof_out) = run_cmd(
            "/usr/sbin/lsof",
            &["-iTCP", "-sTCP:LISTEN", "-n", "-P", "-F", "pcn"],
        ) else {
            return Vec::new();
        };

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

        if pid_ports.is_empty() {
            return Vec::new();
        }

        let pid_list: Vec<String> = pid_ports.keys().map(|p| p.to_string()).collect();
        let pid_csv = pid_list.join(",");

        let ps_map = fetch_ps_details(&pid_csv);
        let cwd_map = fetch_cwd_map(&pid_csv);
        let proc_tree = fetch_process_tree_table();

        let mut out = Vec::new();
        let my_pid = std::process::id();

        for (pid, (lsof_comm, mut ports)) in pid_ports {
            if pid == my_pid {
                continue;
            }
            ports.sort_by_key(|b| b.port);
            let primary_port = ports.first().map(|b| b.port);

            let ps = ps_map.get(&pid);
            let command = ps.map(|p| p.command.clone());
            let ppid = ps.map(|p| p.ppid);
            let cpu_percent = ps.map(|p| p.cpu).unwrap_or(0.0);
            let memory_mb = ps.map(|p| p.rss_kb as f64 / 1024.0).unwrap_or(0.0);
            let uptime_secs = ps.and_then(|p| p.uptime_secs);
            let started_at = uptime_secs
                .map(|secs| (Utc::now() - ChronoDuration::seconds(secs as i64)).to_rfc3339());

            let cwd = cwd_map.get(&pid).cloned();
            let binary_name = derive_binary_name(command.as_deref(), &lsof_comm);
            let is_system_noise =
                classify_noise(&lsof_comm, &binary_name, command.as_deref(), cwd.as_deref());

            let (name, group_name) =
                derive_friendly_name(&lsof_comm, &binary_name, command.as_deref(), cwd.as_deref());

            let git = if !is_system_noise {
                self.resolve_git_cached(cwd.as_deref(), command.as_deref())
            } else {
                None
            };

            let (launcher, process_chain) = if !is_system_noise {
                resolve_launcher_and_chain(pid, &proc_tree)
            } else {
                (None, Vec::new())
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

            let http_title = if !is_system_noise {
                primary_port.and_then(|port| self.get_cached_http_title(pid, port))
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
                command: command.clone(),
                start_cmd: command,
                binary_name: Some(binary_name),
                cwd,
                service_ref: None,
                cpu_percent: (cpu_percent * 10.0).round() / 10.0,
                memory_mb: (memory_mb * 10.0).round() / 10.0,
                started_at,
                uptime_secs,
                framework,
                http_title,
                launcher,
                process_chain,
                git,
                health: None,
                health_url: None,
                auto_check: false,
                log_paths,
            });
        }

        out
    }

    fn discover_docker_cached(&self) -> (bool, Vec<Deployment>) {
        {
            let guard = self.docker_cache.lock().unwrap();
            if let Some(cached) = guard.as_ref() {
                if cached.fetched_at.elapsed() < Duration::from_secs(6) {
                    return cached.value.clone();
                }
            }
        }

        let res = discover_docker();
        let mut guard = self.docker_cache.lock().unwrap();
        *guard = Some(CachedValue {
            fetched_at: Instant::now(),
            value: res.clone(),
        });
        res
    }

    fn discover_brew_cached(&self) -> Vec<Deployment> {
        {
            let guard = self.brew_cache.lock().unwrap();
            if let Some(cached) = guard.as_ref() {
                if cached.fetched_at.elapsed() < Duration::from_secs(15) {
                    return cached.value.clone();
                }
            }
        }

        let res = discover_brew_services();
        let mut guard = self.brew_cache.lock().unwrap();
        *guard = Some(CachedValue {
            fetched_at: Instant::now(),
            value: res.clone(),
        });
        res
    }

    fn discover_launchd_cached(&self) -> Vec<Deployment> {
        {
            let guard = self.launchd_cache.lock().unwrap();
            if let Some(cached) = guard.as_ref() {
                if cached.fetched_at.elapsed() < Duration::from_secs(15) {
                    return cached.value.clone();
                }
            }
        }

        let res = discover_launch_agents();
        let mut guard = self.launchd_cache.lock().unwrap();
        *guard = Some(CachedValue {
            fetched_at: Instant::now(),
            value: res.clone(),
        });
        res
    }

    fn resolve_git_cached(&self, cwd: Option<&str>, command: Option<&str>) -> Option<GitInfo> {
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

        {
            let guard = self.git_cache.lock().unwrap();
            if let Some(cached) = guard.get(&candidate) {
                if cached.fetched_at.elapsed() < Duration::from_secs(20) {
                    return cached.value.clone();
                }
            }
        }

        let info = probe_git(&candidate);
        let mut guard = self.git_cache.lock().unwrap();
        guard.insert(
            candidate,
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
        {
            let guard = self.framework_cache.lock().unwrap();
            if let Some(cached) = guard.get(dir) {
                if cached.fetched_at.elapsed() < Duration::from_secs(60) {
                    return cached.value.clone();
                }
            }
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
    ) -> Vec<Deployment> {
        let mut matched_live_indices = HashSet::new();
        let mut unmatched_registry = Vec::new();

        for reg in registry {
            if let Some(idx) = find_matching_live(&live, &matched_live_indices, reg) {
                matched_live_indices.insert(idx);
                let item = &mut live[idx];
                item.key = format!("reg:{}", reg.id);
                item.registry_id = Some(reg.id.clone());
                item.pinned = reg.pinned;
                item.name = reg.name.clone();
                item.notes = reg.notes.clone();
                item.tags = reg.tags.clone();
                item.is_system_noise = false;
                if let Some(url) = reg.url.as_ref().filter(|u| !u.trim().is_empty()) {
                    item.url = Some(url.clone());
                }
                if let Some(sc) = reg.start_cmd.as_ref().filter(|s| !s.trim().is_empty()) {
                    item.start_cmd = Some(sc.clone());
                }
                if let Some(cwd) = reg.cwd.as_ref().filter(|s| !s.trim().is_empty()) {
                    if item.cwd.is_none() {
                        item.cwd = Some(cwd.clone());
                    }
                }
                item.health_url = reg.health_url.clone().filter(|u| !u.trim().is_empty());
                item.auto_check = reg.auto_check;

                let managed = self.storage.managed_log_path(&reg.id);
                if managed.exists() {
                    let p = managed.to_string_lossy().to_string();
                    if !item.log_paths.contains(&p) {
                        item.log_paths.insert(0, p);
                    }
                }
            } else {
                unmatched_registry.push(reg);
            }
        }

        // Add unmatched registry entries as Stopped deployments so the user sees them & can start them!
        for reg in unmatched_registry {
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

            let git = self.resolve_git_cached(reg.cwd.as_deref(), reg.start_cmd.as_deref());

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
                status: DeploymentStatus::Stopped,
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
                auto_check: reg.auto_check,
                log_paths,
            });
        }

        live
    }

    fn apply_health_and_crash_tracking(
        &self,
        deployments: &mut [Deployment],
        health_map: &HashMap<String, Arc<[HealthCheckRecord]>>,
    ) {
        let mut prev_running = self.prev_running_keys.lock().unwrap();
        let mut intentional = self.intentional_stops.lock().unwrap();
        let mut crashed = self.crashed_keys.lock().unwrap();

        // Expire old intentional stops after 20 seconds
        intentional.retain(|_, t| t.elapsed() < Duration::from_secs(20));

        let mut now_running: HashMap<String, String> = HashMap::new();

        for d in deployments.iter_mut() {
            if d.status == DeploymentStatus::Running {
                now_running.insert(d.key.clone(), d.name.clone());
                crashed.remove(&d.key);
            } else if d.status == DeploymentStatus::Stopped && crashed.contains(&d.key) {
                d.status = DeploymentStatus::Crashed;
            }

            // Attach health summary if health history or health_url exists
            if let Some(records) = health_map.get(&d.key) {
                if !records.is_empty() {
                    let last = records.last().unwrap();
                    let ok_count = records.iter().filter(|r| r.ok).count();
                    let uptime_pct = (ok_count as f64 / records.len() as f64) * 100.0;
                    let url = d
                        .health_url
                        .clone()
                        .or_else(|| d.url.clone())
                        .unwrap_or_default();

                    // Only promote failed HTTP checks to Degraded when the user explicitly
                    // pinned the deployment or configured a dedicated health_url.
                    if d.status == DeploymentStatus::Running
                        && !last.ok
                        && (d.pinned || d.health_url.is_some())
                    {
                        d.status = DeploymentStatus::Degraded;
                    }

                    d.health = Some(HealthSummary {
                        url,
                        last_ok: Some(last.ok),
                        last_status_code: last.status_code,
                        last_latency_ms: Some(last.latency_ms),
                        last_checked_at: Some(last.checked_at.clone()),
                        last_error: last.error.clone(),
                        uptime_pct: Some((uptime_pct * 10.0).round() / 10.0),
                        recent: records.clone(),
                    });
                }
            } else if let Some(hurl) = &d.health_url {
                d.health = Some(HealthSummary {
                    url: hurl.clone(),
                    last_ok: None,
                    last_status_code: None,
                    last_latency_ms: None,
                    last_checked_at: None,
                    last_error: None,
                    uptime_pct: None,
                    recent: Arc::default(),
                });
            }
        }

        // Detect unexpected disappearances of previously running deployments
        for (old_key, old_name) in prev_running.iter() {
            if !now_running.contains_key(old_key) {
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

fn find_matching_live(
    live: &[Deployment],
    used: &HashSet<usize>,
    reg: &RegistryEntry,
) -> Option<usize> {
    for (idx, item) in live.iter().enumerate() {
        if used.contains(&idx) || item.source != reg.source {
            continue;
        }
        match reg.source {
            DeploymentSource::Docker | DeploymentSource::Brew | DeploymentSource::Launchd => {
                if let (Some(a), Some(b)) = (&reg.service_ref, &item.service_ref) {
                    if a == b {
                        return Some(idx);
                    }
                }
                if item.name.eq_ignore_ascii_case(&reg.name) {
                    return Some(idx);
                }
            }
            DeploymentSource::Process => {
                // Strongest match: port match + optional cmd/cwd
                if let Some(port) = reg.match_port {
                    if item.ports.iter().any(|p| p.port == port) {
                        return Some(idx);
                    }
                }
                // Secondary match: match_cmd substring + optional cwd
                if let Some(mc) = reg.match_cmd.as_ref().filter(|s| !s.trim().is_empty()) {
                    if let Some(cmd) = &item.command {
                        if cmd.contains(mc) {
                            if let Some(mcwd) =
                                reg.match_cwd.as_ref().filter(|s| !s.trim().is_empty())
                            {
                                if item.cwd.as_deref() == Some(mcwd.as_str()) {
                                    return Some(idx);
                                }
                            } else {
                                return Some(idx);
                            }
                        }
                    }
                }
            }
        }
    }
    None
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

fn fetch_ps_details(pid_csv: &str) -> HashMap<u32, PsRow> {
    let mut map = HashMap::new();
    let Some(out) = run_cmd(
        "/bin/ps",
        &[
            "-ww",
            "-p",
            pid_csv,
            "-o",
            "pid=,ppid=,%cpu=,rss=,etime=,command=",
        ],
    ) else {
        return map;
    };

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

    map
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
    let nums: Vec<u64> = rest
        .split(':')
        .filter_map(|p| p.parse::<u64>().ok())
        .collect();
    match nums.as_slice() {
        [m, s] => Some(days * 86400 + m * 60 + s),
        [h, m, s] => Some(days * 86400 + h * 3600 + m * 60 + s),
        _ => None,
    }
}

fn fetch_cwd_map(pid_csv: &str) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let Some(out) = run_cmd(
        "/usr/sbin/lsof",
        &["-a", "-d", "cwd", "-p", pid_csv, "-F", "pn"],
    ) else {
        return map;
    };
    let mut current_pid: Option<u32> = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix('p') {
            current_pid = p.trim().parse::<u32>().ok();
        } else if let Some(n) = line.strip_prefix('n') {
            if let Some(pid) = current_pid {
                let path = n.trim().to_string();
                if !path.is_empty() {
                    map.insert(pid, path);
                }
            }
        }
    }
    map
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

fn probe_git(dir: &str) -> Option<GitInfo> {
    let out = run_cmd(
        "git",
        &[
            "-C",
            dir,
            "rev-parse",
            "--show-toplevel",
            "--abbrev-ref",
            "HEAD",
        ],
    )?;
    let lines: Vec<&str> = out.lines().map(|l| l.trim()).collect();
    if lines.len() < 2 {
        return None;
    }
    let root_path = lines[0].to_string();
    let repo_name = Path::new(&root_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo")
        .to_string();
    let branch = lines[1].to_string();
    let commit = run_cmd("git", &["-C", &root_path, "rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let dirty = run_cmd("git", &["-C", &root_path, "status", "--porcelain"])
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    Some(GitInfo {
        repo_name,
        root_path,
        branch,
        commit,
        dirty,
    })
}

fn discover_docker() -> (bool, Vec<Deployment>) {
    let Some(out) = run_cmd("docker", &["ps", "-a", "--format", "{{json .}}"]) else {
        return (false, Vec::new());
    };

    let mut list = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = v["ID"].as_str().unwrap_or_default().to_string();
        let name = v["Names"].as_str().unwrap_or(&id).to_string();
        let image = v["Image"].as_str().unwrap_or_default().to_string();
        let state = v["State"].as_str().unwrap_or_default().to_lowercase();
        let ports_raw = v["Ports"].as_str().unwrap_or_default();
        let labels = v["Labels"].as_str().unwrap_or_default();

        let status = match state.as_str() {
            "running" => DeploymentStatus::Running,
            "exited" | "created" | "paused" => DeploymentStatus::Stopped,
            "dead" | "restarting" => DeploymentStatus::Error,
            _ => DeploymentStatus::Stopped,
        };

        let ports = parse_docker_ports(ports_raw);
        let primary_port = ports.first().map(|p| p.port);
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
            auto_check: false,
            log_paths: Vec::new(),
        });
    }

    (true, list)
}

fn parse_docker_ports(raw: &str) -> Vec<PortBinding> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if let Some((host_side, _container_side)) = part.split_once("->") {
            if let Some((addr, port_s)) = host_side.rsplit_once(':') {
                if let Ok(port) = port_s.parse::<u16>() {
                    if !out.iter().any(|b: &PortBinding| b.port == port) {
                        out.push(PortBinding {
                            port,
                            bind_addr: addr.trim_matches(|c| c == '[' || c == ']').to_string(),
                            protocol: "TCP".to_string(),
                        });
                    }
                }
            }
        }
    }
    out
}

fn discover_brew_services() -> Vec<Deployment> {
    let Some(out) = run_cmd("brew", &["services", "list"]) else {
        return Vec::new();
    };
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
            auto_check: false,
            log_paths: Vec::new(),
        });
    }
    list
}

fn discover_launch_agents() -> Vec<Deployment> {
    let mut dirs_to_scan = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs_to_scan.push(home.join("Library/LaunchAgents"));
    }
    dirs_to_scan.push(PathBuf::from("/Library/LaunchAgents"));

    // Parse launchctl list for live PID & status
    let mut running_map: HashMap<String, (Option<u32>, i32)> = HashMap::new();
    if let Some(lc_out) = run_cmd("/bin/launchctl", &["list"]) {
        for line in lc_out.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                let pid = parts[0].parse::<u32>().ok();
                let exit_code = parts[1].parse::<i32>().unwrap_or(0);
                let label = parts[2].to_string();
                running_map.insert(label, (pid, exit_code));
            }
        }
    }

    let mut out = Vec::new();
    for dir in dirs_to_scan {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("plist") {
                continue;
            }
            let Some(json_str) = run_cmd(
                "/usr/bin/plutil",
                &["-convert", "json", "-o", "-", &path.to_string_lossy()],
            ) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&json_str) else {
                continue;
            };
            let label = v["Label"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("agent")
                        .to_string()
                });

            if label == "com.deploydeck.app" {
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
                if !log_paths.contains(&p.to_string()) {
                    log_paths.push(p.to_string());
                }
            }

            let (pid, status) = match running_map.get(&label) {
                Some((Some(p), _)) => (Some(*p), DeploymentStatus::Running),
                Some((None, code)) if *code != 0 => (None, DeploymentStatus::Error),
                _ => (None, DeploymentStatus::Stopped),
            };

            let short_name = label.rsplit('.').next().unwrap_or(&label).to_string();
            let is_noise = label.starts_with("com.apple.")
                || label.contains("valvesoftware")
                || label.contains("google.keystone");

            let framework = detect_framework_from_cmd_and_port(&label, cmd.as_deref(), None);
            out.push(Deployment {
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
                started_at: None,
                uptime_secs: None,
                framework,
                http_title: None,
                launcher: Some("launchd".to_string()),
                process_chain: Vec::new(),
                git: None,
                health: None,
                health_url: None,
                auto_check: false,
                log_paths,
            });
        }
    }
    out
}

fn fetch_process_tree_table() -> HashMap<u32, (u32, String)> {
    let mut map = HashMap::new();
    let Some(out) = run_cmd("/bin/ps", &["-axo", "pid=,ppid=,comm="]) else {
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
    tree: &HashMap<u32, (u32, String)>,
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

fn detect_framework_from_dir(dir: &str) -> Option<String> {
    let root = Path::new(dir);

    // Inspect package.json dependencies
    if let Ok(raw) = std::fs::read_to_string(root.join("package.json")) {
        let lower = raw.to_ascii_lowercase();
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
    if let Ok(raw) = std::fs::read_to_string(root.join("Cargo.toml")) {
        let lower = raw.to_ascii_lowercase();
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
    if let Ok(raw) = std::fs::read_to_string(root.join("pyproject.toml")) {
        let lower = raw.to_ascii_lowercase();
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
