use crate::control;
use crate::discovery::DiscoveryEngine;
use crate::health::HealthEngine;
use crate::models::{Deployment, DeploymentSource, DeploymentStatus};
use crate::storage::Storage;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

pub fn run_mcp_stdio(allow_control: bool) -> anyhow::Result<()> {
    let storage = Arc::new(Storage::open()?);
    let discovery = Arc::new(DiscoveryEngine::new(Arc::clone(&storage)));
    let health = Arc::new(HealthEngine::new(Arc::clone(&storage))?);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                });
                writeln!(out, "{}", err)?;
                out.flush()?;
                continue;
            }
        };

        // Notifications have no id and expect no response
        if req.id.is_none() || req.method.starts_with("notifications/") {
            continue;
        }
        let id = req.id.unwrap();

        let response = match req.method.as_str() {
            "initialize" => {
                let proto = req
                    .params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2024-11-05");
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": proto,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "deploydeck",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_schemas(allow_control) }
            }),
            "tools/call" => {
                let name = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let args = req
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                let result = rt.block_on(execute_tool(
                    name,
                    &args,
                    allow_control,
                    &storage,
                    &discovery,
                    &health,
                ));

                match result {
                    Ok(payload) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
                            }]
                        }
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{
                                "type": "text",
                                "text": e.to_string()
                            }]
                        }
                    }),
                }
            }
            other => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {}", other) }
            }),
        };

        writeln!(out, "{}", response)?;
        out.flush()?;
    }

    Ok(())
}

fn tool_schemas(allow_control: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "list_deployments",
            "description": "List local deployments discovered on this Mac (listening TCP processes, Docker containers, Homebrew services, LaunchAgents, and pinned registry entries) with ports, framework, launcher, git info, resource usage, and health status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filter": {
                        "type": "string",
                        "enum": ["active", "pinned", "attention", "system", "all"],
                        "description": "Which subset of deployments to return. Defaults to 'active'."
                    },
                    "source": {
                        "type": "string",
                        "enum": ["process", "docker", "brew", "launchd"],
                        "description": "Optional runtime source filter."
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive filter matching name, port, framework, launcher, git branch, or path."
                    }
                }
            }
        }),
        json!({
            "name": "inspect_deployment",
            "description": "Inspect a single deployment in detail, returning its process ancestor chain, masked environment variables, open files, and available log sources.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "Deployment key from list_deployments." },
                    "name": { "type": "string", "description": "Deployment name (if key is omitted)." },
                    "port": { "type": "integer", "description": "Listening TCP port (if key is omitted)." }
                }
            }
        }),
        json!({
            "name": "get_deployment_logs",
            "description": "Read recent log lines for a deployment (managed stdout/stderr, open .log files, LaunchAgent logs, or Docker container logs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_id": { "type": "string", "description": "Specific log source ID from inspect_deployment." },
                    "key": { "type": "string", "description": "Deployment key (auto-selects first available log source)." },
                    "name": { "type": "string", "description": "Deployment name (if key and source_id are omitted)." },
                    "port": { "type": "integer", "description": "Listening TCP port (if key and source_id are omitted)." },
                    "max_lines": { "type": "integer", "description": "Maximum trailing lines to return (default 150, max 1000)." }
                }
            }
        }),
        json!({
            "name": "get_deployment_events",
            "description": "Return recent lifecycle and health transition events (starts, stops, crashes, health degradations/recoveries).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "deployment_key": { "type": "string", "description": "Optional filter for a specific deployment key." },
                    "limit": { "type": "integer", "description": "Max events to return (default 40, max 200)." }
                }
            }
        }),
        json!({
            "name": "check_health",
            "description": "Run an on-demand HTTP health check against a deployment's health/HTTP URL and record the result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "Deployment key." },
                    "name": { "type": "string", "description": "Deployment name (if key is omitted)." },
                    "port": { "type": "integer", "description": "Listening port (if key is omitted)." },
                    "url": { "type": "string", "description": "Optional explicit HTTP URL override." }
                }
            }
        }),
    ];

    if allow_control {
        tools.push(json!({
            "name": "start_deployment",
            "description": "Start a stopped deployment (requires --allow-control).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "name": { "type": "string" },
                    "port": { "type": "integer" }
                }
            }
        }));
        tools.push(json!({
            "name": "stop_deployment",
            "description": "Stop a running deployment (requires --allow-control).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "name": { "type": "string" },
                    "port": { "type": "integer" },
                    "force": { "type": "boolean", "description": "Send SIGKILL instead of SIGTERM for processes." }
                }
            }
        }));
        tools.push(json!({
            "name": "restart_deployment",
            "description": "Restart a deployment (requires --allow-control).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "name": { "type": "string" },
                    "port": { "type": "integer" }
                }
            }
        }));
    }

    tools
}

fn find_deployment<'a>(deployments: &'a [Deployment], args: &Value) -> Option<&'a Deployment> {
    if let Some(key) = args.get("key").and_then(|v| v.as_str()) {
        if let Some(d) = deployments.iter().find(|d| d.key == key) {
            return Some(d);
        }
    }
    if let Some(port) = args.get("port").and_then(|v| v.as_u64()) {
        let p = port as u16;
        if let Some(d) = deployments
            .iter()
            .find(|d| d.primary_port == Some(p) || d.ports.iter().any(|b| b.port == p))
        {
            return Some(d);
        }
    }
    if let Some(name) = args.get("name").and_then(|v| v.as_str()) {
        let lower = name.to_ascii_lowercase();
        if let Some(d) = deployments
            .iter()
            .find(|d| d.name.to_ascii_lowercase() == lower)
        {
            return Some(d);
        }
        if let Some(d) = deployments
            .iter()
            .find(|d| d.name.to_ascii_lowercase().contains(&lower))
        {
            return Some(d);
        }
    }
    None
}

async fn execute_tool(
    name: &str,
    args: &Value,
    allow_control: bool,
    storage: &Arc<Storage>,
    discovery: &Arc<DiscoveryEngine>,
    health: &Arc<HealthEngine>,
) -> anyhow::Result<Value> {
    match name {
        "list_deployments" => {
            let mut snap = discovery.scan();
            let filter = args
                .get("filter")
                .and_then(|v| v.as_str())
                .unwrap_or("active");
            let source = args.get("source").and_then(|v| v.as_str());
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());

            snap.deployments.retain(|d| {
                let pass_filter = match filter {
                    "pinned" => d.pinned,
                    "attention" => {
                        !d.is_system_noise
                            && (d.status == DeploymentStatus::Crashed
                                || d.status == DeploymentStatus::Degraded
                                || d.status == DeploymentStatus::Error
                                || (d.pinned && d.status == DeploymentStatus::Stopped))
                    }
                    "system" => d.is_system_noise,
                    "all" => true,
                    _ => !d.is_system_noise && (d.status != DeploymentStatus::Stopped || d.pinned),
                };
                if !pass_filter {
                    return false;
                }
                if let Some(src) = source {
                    let matches_src = match src {
                        "process" => d.source == DeploymentSource::Process,
                        "docker" => d.source == DeploymentSource::Docker,
                        "brew" => d.source == DeploymentSource::Brew,
                        "launchd" => d.source == DeploymentSource::Launchd,
                        _ => true,
                    };
                    if !matches_src {
                        return false;
                    }
                }
                if let Some(q) = &query {
                    let hay = format!(
                        "{} {} {} {} {} {} {}",
                        d.name,
                        d.primary_port.map(|p| p.to_string()).unwrap_or_default(),
                        d.framework.as_deref().unwrap_or(""),
                        d.launcher.as_deref().unwrap_or(""),
                        d.http_title.as_deref().unwrap_or(""),
                        d.cwd.as_deref().unwrap_or(""),
                        d.git.as_ref().map(|g| g.branch.as_str()).unwrap_or("")
                    )
                    .to_ascii_lowercase();
                    if !hay.contains(q) {
                        return false;
                    }
                }
                true
            });

            Ok(json!({
                "summary": snap.summary,
                "count": snap.deployments.len(),
                "deployments": snap.deployments
            }))
        }
        "inspect_deployment" => {
            let snap = discovery.scan();
            let dep = find_deployment(&snap.deployments, args)
                .ok_or_else(|| anyhow::anyhow!("Deployment not found"))?;
            let details = control::inspect_deployment(dep, storage, false);
            Ok(json!({
                "deployment": dep,
                "inspection": details
            }))
        }
        "get_deployment_logs" => {
            let max_lines = args
                .get("max_lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(150)
                .clamp(10, 1000) as usize;
            let logs = if let Some(sid) = args.get("source_id").and_then(|v| v.as_str()) {
                control::read_inspected_logs(sid, max_lines)?
            } else {
                let snap = discovery.scan();
                let dep = find_deployment(&snap.deployments, args)
                    .ok_or_else(|| anyhow::anyhow!("Deployment not found"))?;
                control::read_deployment_logs(dep, storage, None, max_lines)?
            };
            Ok(serde_json::to_value(logs)?)
        }
        "get_deployment_events" => {
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(40)
                .clamp(1, 200) as usize;
            let key_filter = args.get("deployment_key").and_then(|v| v.as_str());
            let events = match key_filter {
                Some(key) => storage.list_events_for_key(key, limit)?,
                None => storage.list_events(limit)?,
            };
            Ok(json!({ "events": events }))
        }
        "check_health" => {
            let snap = discovery.scan();
            let dep = find_deployment(&snap.deployments, args);
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| dep.and_then(|d| d.health_url.clone().or_else(|| d.url.clone())))
                .ok_or_else(|| {
                    anyhow::anyhow!("Provide a deployment with an HTTP URL or an explicit url")
                })?;
            let key = dep.map(|d| d.key.as_str()).unwrap_or("mcp:adhoc");
            let label = dep.map(|d| d.name.as_str()).unwrap_or(&url);
            let rec = health.check_one(key, label, &url).await?;
            Ok(serde_json::to_value(rec)?)
        }
        "start_deployment" | "stop_deployment" | "restart_deployment" => {
            if !allow_control {
                anyhow::bail!("Lifecycle control tools are disabled. Start the MCP server with `deploydeck mcp --allow-control` to enable them.");
            }
            let snap = discovery.scan();
            let dep = find_deployment(&snap.deployments, args)
                .ok_or_else(|| anyhow::anyhow!("Deployment not found"))?;
            let msg = match name {
                "start_deployment" => control::start_deployment(dep, storage, discovery)?,
                "stop_deployment" => {
                    let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
                    control::stop_deployment(dep, force, storage, discovery)?
                }
                "restart_deployment" => control::restart_deployment(dep, storage, discovery)?,
                _ => unreachable!(),
            };
            Ok(json!({ "ok": true, "key": dep.key, "name": dep.name, "message": msg }))
        }
        other => anyhow::bail!("Unknown tool: {}", other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PortBinding;

    fn dummy_deployment(key: &str, name: &str, port: u16) -> Deployment {
        Deployment {
            key: key.to_string(),
            registry_id: None,
            pinned: false,
            name: name.to_string(),
            group_name: name.to_string(),
            notes: String::new(),
            tags: Vec::new(),
            source: DeploymentSource::Process,
            status: DeploymentStatus::Running,
            is_system_noise: false,
            pid: Some(1234),
            ppid: Some(1),
            ports: vec![PortBinding {
                port,
                bind_addr: "127.0.0.1".to_string(),
                protocol: "TCP".to_string(),
            }],
            primary_port: Some(port),
            url: Some(format!("http://127.0.0.1:{}", port)),
            command: Some("node server.js".to_string()),
            start_cmd: None,
            binary_name: Some("node".to_string()),
            cwd: Some("/Users/dev/app".to_string()),
            service_ref: None,
            cpu_percent: 0.0,
            memory_mb: 32.0,
            started_at: None,
            uptime_secs: Some(60),
            framework: Some("Next.js".to_string()),
            http_title: None,
            launcher: None,
            process_chain: Vec::new(),
            git: None,
            health: None,
            health_url: None,
            health_interval_secs: 30,
            auto_check: false,
            log_paths: Vec::new(),
        }
    }

    #[test]
    fn tool_schemas_gate_lifecycle_control_tools() {
        let ro_names: Vec<String> = tool_schemas(false)
            .into_iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect();
        assert_eq!(ro_names.len(), 5);
        assert!(!ro_names.contains(&"start_deployment".to_string()));
        assert!(!ro_names.contains(&"stop_deployment".to_string()));
        assert!(!ro_names.contains(&"restart_deployment".to_string()));

        let rw_names: Vec<String> = tool_schemas(true)
            .into_iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect();
        assert_eq!(rw_names.len(), 8);
        assert!(rw_names.contains(&"start_deployment".to_string()));
        assert!(rw_names.contains(&"stop_deployment".to_string()));
        assert!(rw_names.contains(&"restart_deployment".to_string()));
    }

    #[test]
    fn find_deployment_matches_by_key_port_and_name() {
        let deps = vec![
            dummy_deployment("proc:3000", "Frontend Web", 3000),
            dummy_deployment("proc:8080", "Backend API", 8080),
        ];

        assert_eq!(
            find_deployment(&deps, &json!({ "key": "proc:8080" }))
                .unwrap()
                .name,
            "Backend API"
        );
        assert_eq!(
            find_deployment(&deps, &json!({ "port": 3000 }))
                .unwrap()
                .name,
            "Frontend Web"
        );
        assert_eq!(
            find_deployment(&deps, &json!({ "name": "backend api" }))
                .unwrap()
                .key,
            "proc:8080"
        );
        assert_eq!(
            find_deployment(&deps, &json!({ "name": "front" }))
                .unwrap()
                .key,
            "proc:3000"
        );
        assert!(find_deployment(&deps, &json!({ "port": 9999 })).is_none());
    }

    #[tokio::test]
    async fn execute_tool_blocks_control_actions_without_flag() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let discovery = Arc::new(DiscoveryEngine::new(Arc::clone(&storage)));
        let health = Arc::new(HealthEngine::new(Arc::clone(&storage)).unwrap());

        for tool in ["start_deployment", "stop_deployment", "restart_deployment"] {
            let err = execute_tool(
                tool,
                &json!({ "port": 3000 }),
                false,
                &storage,
                &discovery,
                &health,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("--allow-control"),
                "expected --allow-control error for {}, got: {}",
                tool,
                err
            );
        }
    }

    #[test]
    fn log_source_belongs_to_inspected_deployment() {
        let storage = Storage::open_in_memory().unwrap();
        let path = std::env::temp_dir().join(format!("test-{}.log", uuid::Uuid::new_v4()));
        std::fs::write(&path, "first\nsecond\n").unwrap();
        let mut dep = dummy_deployment("logs", "Logs", 1234);
        dep.pid = None;
        dep.log_paths.push(path.to_string_lossy().into_owned());
        let id = format!("file:{}", path.display());
        assert!(control::read_inspected_logs(&id, 1).is_err());
        let inspection = control::inspect_deployment(&dep, &storage, false);
        assert!(inspection.log_sources.iter().any(|s| s.id == id));
        assert_eq!(
            control::read_inspected_logs(&id, 1).unwrap().content,
            "second"
        );
        // Reusing the same path must not let a cached ID read a different file.
        let archive = path.with_extension("old");
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, "replacement\n").unwrap();
        assert!(control::read_inspected_logs(&id, 1).is_err());
        // The dashboard supplies a selector, so it can re-inspect rotated logs.
        assert_eq!(
            control::read_deployment_logs(&dep, &storage, Some(&id), 1)
                .unwrap()
                .content,
            "replacement"
        );
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&archive, &path).unwrap();
        assert!(control::read_inspected_logs(&id, 1).is_err());
        assert!(control::read_deployment_logs(&dep, &storage, Some(&id), 1).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&archive, &path).unwrap();
        dep.key = "other".into();
        dep.log_paths.clear();
        assert!(control::read_deployment_logs(&dep, &storage, Some(&id), 1).is_err());
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn stale_process_identity_and_missing_restart_command_leave_child_running() {
        use std::process::{Command, Stdio};

        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let discovery = Arc::new(DiscoveryEngine::new(Arc::clone(&storage)));
        // This child reads only our pipe and exits when the parent closes stdin.
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut dep = dummy_deployment("test-child", "Test", 3000);
        dep.pid = Some(child.id());
        dep.started_at =
            crate::discovery::process_started_at(child.id()).map(|time| time.to_rfc3339());
        let rejected = control::stop_deployment(&dep, false, &storage, &discovery);
        assert!(rejected
            .unwrap_err()
            .to_string()
            .contains("Process changed"));
        dep.command = Some("/bin/cat".into());
        assert!(control::restart_deployment(&dep, &storage, &discovery).is_err());
        let started_at = dep.started_at.replace("2000-01-01T00:00:00Z".into());
        assert!(control::stop_deployment(&dep, false, &storage, &discovery).is_err());
        let inspection = control::inspect_deployment(&dep, &storage, true);
        assert!(inspection.env_vars.is_empty() && inspection.open_files.is_empty());
        dep.started_at = started_at;
        assert!(child.try_wait().unwrap().is_none());
        control::stop_deployment(&dep, false, &storage, &discovery).unwrap();
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn managed_process_start_restart_stop_and_reap() {
        use std::process::Command;

        // Run the real login shell with a disposable home, environment and
        // startup files. No global environment changes race other tests.
        if std::env::var_os("DEPLOYDECK_LIFECYCLE_FIXTURE").is_none() {
            let home =
                std::env::temp_dir().join(format!("deploydeck-shell-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&home).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "mcp::tests::managed_process_start_restart_stop_and_reap",
                    "--nocapture",
                ])
                .env_clear()
                .env("DEPLOYDECK_LIFECYCLE_FIXTURE", "1")
                .env("HOME", &home)
                .env("TMPDIR", &home)
                .env("ZDOTDIR", &home)
                .current_dir(&home)
                .status();
            std::fs::remove_dir_all(&home).unwrap();
            assert!(status.unwrap().success());
            return;
        }
        exercise_managed_lifecycle(false);
        exercise_managed_lifecycle(true);
    }

    fn exercise_managed_lifecycle(rolling: bool) {
        use std::time::{Duration, Instant};

        fn wait_until(mut condition: impl FnMut() -> bool) {
            let end = Instant::now() + Duration::from_secs(4);
            while !condition() {
                assert!(Instant::now() < end, "Timed out waiting for test child");
                std::thread::sleep(Duration::from_millis(15));
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        std::fs::create_dir_all(&storage.logs_dir).unwrap();
        if rolling {
            storage
                .set_bool_setting(control::managed::LIMIT_SETTING, true)
                .unwrap();
        }
        let discovery = Arc::new(DiscoveryEngine::new(Arc::clone(&storage)));
        let cwd = std::env::current_dir().unwrap();
        let saved = storage.upsert_registry(serde_json::from_value(json!({
            "name":"Fixture", "source":"process", "tags":[], "notes":"",
            "match_cmd":"sleep", "cwd":cwd,
            "start_cmd":"echo ready-$$ > fixture.pid; echo test-output-$$; echo test-error-$$ >&2; exec /bin/sleep 15"
        })).unwrap()).unwrap();
        let log_path = storage.managed_log_path(&saved.id);
        if rolling {
            std::fs::write(&log_path, "existing archive").unwrap();
        }
        let mut dep = dummy_deployment(&format!("reg:{}", saved.id), &saved.name, 1234);
        dep.pid = None;
        dep.status = DeploymentStatus::Error;
        dep.cwd = saved.cwd;
        dep.registry_id = Some(saved.id.clone());
        dep.start_cmd = saved.start_cmd;
        assert!(control::start_deployment(&dep, &storage, &discovery).is_err());
        dep.status = DeploymentStatus::Stopped;

        let read_pid = |previous: Option<u32>| {
            let mut found = None;
            wait_until(|| {
                let Ok(s) = std::fs::read_to_string(cwd.join("fixture.pid")) else {
                    return false;
                };
                let Some(pid) = s
                    .trim()
                    .strip_prefix("ready-")
                    .and_then(|p| p.parse::<u32>().ok())
                else {
                    return false;
                };
                if Some(pid) == previous {
                    return false;
                }
                let args = crate::discovery::run_cmd(
                    "/bin/ps",
                    &["-ww", "-p", &pid.to_string(), "-o", "command="],
                );
                if !args.is_some_and(|s| s.trim() == "/bin/sleep 15") {
                    return false;
                }
                found = Some(pid);
                true
            });
            found.unwrap()
        };
        let select = |dep: &mut Deployment, pid| {
            dep.status = DeploymentStatus::Running;
            dep.pid = Some(pid);
            dep.command = Some("/bin/sleep 15".into());
            dep.started_at =
                crate::discovery::process_started_at(pid).map(|time| time.to_rfc3339());
        };
        control::start_deployment(&dep, &storage, &discovery).unwrap();
        // The dashboard may still show the old stopped snapshot until the
        // first socket opens. A repeated Start must not spawn a second child.
        assert!(control::start_deployment(&dep, &storage, &discovery)
            .unwrap_err()
            .to_string()
            .contains("already in progress"));
        let first = read_pid(None);
        select(&mut dep, first);
        let read_log = |dep: &Deployment| {
            control::read_deployment_logs(dep, &storage, None, 100)
                .unwrap()
                .content
        };
        wait_until(|| read_log(&dep).contains(&format!("test-error-{first}")));
        assert!(control::start_deployment(&dep, &storage, &discovery).is_err());
        control::restart_deployment(&dep, &storage, &discovery).unwrap();
        let second = read_pid(Some(first));
        assert!(crate::discovery::process_started_at(first).is_none());
        select(&mut dep, second);
        wait_until(|| read_log(&dep).contains(&format!("test-error-{second}")));
        let log = read_log(&dep);
        assert!(log.contains(&format!("test-output-{second}")));
        if rolling {
            assert_eq!(
                std::fs::read_to_string(&log_path).unwrap(),
                "existing archive"
            );
        } else {
            assert_eq!(log.matches("test-output").count(), 2);
            assert_eq!(log.matches("test-error").count(), 2);
        }
        assert!(!log.contains("exec /bin/sleep"));
        storage.delete_registry(&saved.id).unwrap();
        assert!(control::restart_deployment(&dep, &storage, &discovery).is_err());
        assert!(crate::discovery::process_started_at(second).is_some());
        control::stop_deployment(&dep, false, &storage, &discovery).unwrap();
        wait_until(|| crate::discovery::process_started_at(second).is_none());
        std::fs::remove_file(cwd.join("fixture.pid")).unwrap();
        let events = storage.list_events(10).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|e| e.event_type.as_str())
                .collect::<Vec<_>>(),
            ["stopped", "restarted", "started"]
        );

        // A command that fails before opening a socket has no discovered PID
        // and would otherwise leave only a misleading successful start event.
        let failed = storage
            .upsert_registry(
                serde_json::from_value(json!({
                    "name":"Fixture", "source":"process", "tags":[], "notes":"",
                    "match_cmd":"fixture", "cwd":cwd, "start_cmd":"exit 42"
                }))
                .unwrap(),
            )
            .unwrap();
        dep.pid = None;
        dep.status = DeploymentStatus::Stopped;
        dep.key = format!("reg:{}", failed.id);
        dep.registry_id = Some(failed.id);
        dep.start_cmd = failed.start_cmd;
        control::start_deployment(&dep, &storage, &discovery).unwrap();
        wait_until(|| {
            storage
                .list_events(1)
                .unwrap()
                .first()
                .is_some_and(|event| {
                    event.event_type == "start_failed" && event.message.contains("42")
                })
        });
    }
}
