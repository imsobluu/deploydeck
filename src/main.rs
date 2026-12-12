mod control;
mod dashboard;
mod discovery;
mod health;
mod mcp;
mod models;
mod notify;
mod storage;
mod tray;
mod updates;

use crate::discovery::DiscoveryEngine;
use crate::health::HealthEngine;
use crate::models::{DashboardSnapshot, DeploymentStatus, UpsertRegistryRequest};
use crate::storage::Storage;
use crate::tray::{TrayAction, TrayController};
use muda::MenuEvent;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
#[cfg(target_os = "macos")]
use tao::platform::macos::{
    ActivationPolicy, EventLoopExtMacOS, WindowBuilderExtMacOS, WindowExtMacOS,
};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

const INDEX_HTML: &str = include_str!("../assets/index.html");

#[derive(Debug)]
enum UserEvent {
    SnapshotUpdated(Arc<DashboardSnapshot>, Option<String>),
    EvalJs(String),
    IpcMessage(String),
    MenuActivated(String),
    ShowWindow {
        key: Option<String>,
        menu: Option<String>,
    },
    UpdateChanged,
    Relaunched,
    DragWindow,
    ToggleMaximize,
    SetAppearance(String),
}

#[derive(Debug, Deserialize)]
struct IpcRequest {
    id: u64,
    cmd: String,
    #[serde(default)]
    payload: Value,
}

#[derive(Debug, Serialize)]
struct IpcResponse {
    id: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct AppContext {
    updates: updates::Updater,
    storage: Arc<Storage>,
    discovery: Arc<DiscoveryEngine>,
    health: Arc<HealthEngine>,
    snapshot: RwLock<Arc<DashboardSnapshot>>,
    refresh_lock: tokio::sync::Mutex<()>,
    visible: AtomicBool,
    wake_discovery: tokio::sync::Notify,
    wake_probes: tokio::sync::Notify,
    pending_controls: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl AppContext {
    fn snapshot(&self) -> Arc<DashboardSnapshot> {
        Arc::clone(&self.snapshot.read().unwrap_or_else(|e| e.into_inner()))
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "mcp" || a == "--mcp") {
        let allow_control = args.iter().any(|a| a == "--allow-control");
        return mcp::run_mcp_stdio(allow_control);
    }

    if args
        .iter()
        .any(|a| a == "status" || a == "list" || a == "--cli")
    {
        return run_cli_status();
    }

    let tray_only = args.iter().any(|a| a == "--tray-only");

    let storage = Arc::new(Storage::open()?);
    let discovery = Arc::new(DiscoveryEngine::new(Arc::clone(&storage)));
    let health = Arc::new(HealthEngine::new(Arc::clone(&storage))?);

    // First paint must not wait for lsof, Homebrew, or Docker.
    let initial_snapshot = Arc::new(DashboardSnapshot::default());
    let ctx = Arc::new(AppContext {
        updates: updates::Updater::new(tray_only),
        storage,
        discovery,
        health,
        snapshot: RwLock::new(Arc::clone(&initial_snapshot)),
        refresh_lock: tokio::sync::Mutex::new(()),
        visible: AtomicBool::new(!tray_only),
        pending_controls: Default::default(),
        wake_discovery: Default::default(),
        wake_probes: Default::default(),
    });

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?,
    );

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        if tray_only {
            event_loop.set_activation_policy(ActivationPolicy::Accessory);
        } else {
            event_loop.set_activation_policy(ActivationPolicy::Regular);
        }
    }

    let proxy = event_loop.create_proxy();

    // Forward muda menu bar clicks into the tao event loop
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let _ = menu_proxy.send_event(UserEvent::MenuActivated(event.id.0));
    }));

    let mut tray_ctrl = TrayController::new(&initial_snapshot)?;
    drop(initial_snapshot);

    // A login item needs only the status menu. Defer both AppKit's window
    // and WebKit until the first request to open the dashboard.
    let mut dashboard = if tray_only {
        None
    } else {
        Some(build_dashboard(&event_loop, proxy.clone(), None, None)?)
    };
    // A slow health endpoint must never block discovery. Notify coalesces ticks
    // while checks are running, so at most one automatic batch is in flight.
    let poll_ctx = Arc::clone(&ctx);
    let poll_proxy = proxy.clone();
    rt.spawn(async move {
        loop {
            let started = tokio::time::Instant::now();
            if let Err(error) = refresh(&poll_ctx, &poll_proxy, Refresh::Poll).await {
                eprintln!("Discovery failed: {error}");
            }
            // Reopening wakes discovery immediately. Skip missed ticks after a
            // slow external tool instead of running back-to-back scans.
            let period = if poll_ctx.visible.load(Ordering::Relaxed) {
                Duration::from_millis(3500)
            } else {
                Duration::from_secs(15)
            };
            let remaining = period.checked_sub(started.elapsed()).unwrap_or(period);
            let _ = tokio::time::timeout(remaining, poll_ctx.wake_discovery.notified()).await;
        }
    });
    let bg_ctx = Arc::clone(&ctx);
    let bg_proxy = proxy.clone();
    rt.spawn(async move {
        loop {
            // A five-second health check must stay on schedule even when
            // menu-bar discovery is sleeping for fifteen seconds.
            let delay = bg_ctx
                .health
                .next_check_delay(&bg_ctx.snapshot().deployments);
            let scanned = match delay {
                Some(wait) => tokio::time::timeout(wait, bg_ctx.wake_probes.notified())
                    .await
                    .is_ok(),
                None => {
                    bg_ctx.wake_probes.notified().await;
                    true
                }
            };
            let snap = bg_ctx.snapshot();
            let (titles, checked) = tokio::join!(
                async {
                    if scanned {
                        bg_ctx
                            .health
                            .probe_http_titles(&snap.deployments, &bg_ctx.discovery)
                            .await
                    } else {
                        0
                    }
                },
                bg_ctx.health.run_due_checks(&snap.deployments, false)
            );
            drop(snap);
            if titles + checked > 0 {
                let _ = refresh(&bg_ctx, &bg_proxy, Refresh::Metadata).await;
            }
        }
    });

    // Only desktop sessions contact GitHub. A slow check cannot hold up scans,
    // health checks, the first paint or a manual refresh.
    let update_ctx = Arc::clone(&ctx);
    let update_proxy = proxy.clone();
    rt.spawn(async move {
        loop {
            check_updates(&update_ctx, &update_proxy).await;
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        }
    });

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(StartCause::Init) => {
                if !tray_only {
                    activate_macos_app();
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                let Some(ui) = dashboard.as_mut() else { return };
                let is_fs = sync_macos_window_layout(&ui.window);
                if is_fs != ui.fullscreen {
                    ui.fullscreen = is_fs;
                    let _ = ui.view.evaluate_script(&format!(
                        "window.__deploydeckFullscreen && window.__deploydeckFullscreen({});",
                        if is_fs { "true" } else { "false" }
                    ));
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                ctx.visible.store(false, Ordering::Relaxed);
                if let Some(ui) = &dashboard {
                    let _ = ui.view.evaluate_script("window.__deploydeckSuspend?.()");
                    ui.window.set_visible(false);
                }
                if tray_only {
                    set_dock_visible(false);
                }
            }
            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => {
                let _ = proxy.send_event(UserEvent::ShowWindow {
                    key: None,
                    menu: None,
                });
            }
            Event::UserEvent(UserEvent::ShowWindow { key: opt_key, menu }) => {
                let reopening = !ctx.visible.load(Ordering::Relaxed);
                if let Some(ui) = &dashboard {
                    if let Ok(key) = serde_json::to_string(&opt_key) {
                        let _ = ui
                            .view
                            .evaluate_script(&format!("window.__deploydeckResume?.({key})"));
                    }
                    if let Some(command) = menu.as_ref() {
                        let _ = ui.view.evaluate_script(&format!(
                            "window.__deploydeckMenu?.({})",
                            json!(command)
                        ));
                    }
                } else {
                    match build_dashboard(
                        target,
                        proxy.clone(),
                        opt_key.as_deref(),
                        menu.as_deref(),
                    ) {
                        Ok(ui) => dashboard = Some(ui),
                        Err(err) => {
                            eprintln!("Could not open DeployDeck: {err}");
                            return;
                        }
                    }
                }
                ctx.visible.store(true, Ordering::Relaxed);
                if reopening {
                    if tray_only {
                        set_dock_visible(true);
                    }
                    ctx.wake_discovery.notify_one();
                }
                if let Some(ui) = &dashboard {
                    ui.window.set_visible(true);
                    ui.window.set_minimized(false);
                    ui.window.set_focus();
                }
                activate_macos_app();
            }
            Event::UserEvent(UserEvent::Relaunched) => *control_flow = ControlFlow::Exit,
            Event::UserEvent(UserEvent::UpdateChanged) => {
                let status = ctx.updates.status();
                tray_ctrl.set_update(&ctx.snapshot(), &status);
                if let Some(ui) = &dashboard {
                    let _ = ui.view.evaluate_script(&format!(
                        "window.__deploydeckUpdate?.({})",
                        json!(status)
                    ));
                }
            }
            Event::UserEvent(UserEvent::SnapshotUpdated(snap, script)) => {
                tray_ctrl.update(&snap);
                if ctx.visible.load(Ordering::Relaxed) {
                    if let (Some(ui), Some(js)) = (&dashboard, script) {
                        let _ = ui.view.evaluate_script(&js);
                    }
                }
            }
            Event::UserEvent(UserEvent::EvalJs(script)) => {
                if let Some(ui) = &dashboard {
                    let _ = ui.view.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::DragWindow) => {
                if let Some(ui) = &dashboard {
                    let _ = ui.window.drag_window();
                }
            }
            Event::UserEvent(UserEvent::ToggleMaximize) => {
                if let Some(ui) = &dashboard {
                    ui.window.set_maximized(!ui.window.is_maximized());
                }
            }
            Event::UserEvent(UserEvent::SetAppearance(mode)) => {
                if let Some(ui) = &dashboard {
                    apply_macos_appearance(&ui.window, &mode);
                }
            }
            Event::UserEvent(UserEvent::IpcMessage(raw)) => {
                let ctx_clone = Arc::clone(&ctx);
                let proxy_clone = proxy.clone();
                rt.spawn(async move {
                    handle_ipc_message(raw, ctx_clone, proxy_clone).await;
                });
            }
            Event::UserEvent(UserEvent::MenuActivated(menu_id)) => {
                if let Some(command) = menu_id.strip_prefix("ui:") {
                    if command == "check-updates" {
                        let c = Arc::clone(&ctx);
                        let p = proxy.clone();
                        rt.spawn(async move {
                            check_updates(&c, &p).await;
                        });
                    }
                    let menu = if command == "check-updates" {
                        "updates"
                    } else {
                        command
                    };
                    let _ = proxy.send_event(UserEvent::ShowWindow {
                        key: None,
                        menu: Some(menu.to_owned()),
                    });
                } else if let Some(action) = tray_ctrl.resolve_action(&menu_id) {
                    match action {
                        TrayAction::OpenWindow => {
                            let _ = proxy.send_event(UserEvent::ShowWindow {
                                key: None,
                                menu: None,
                            });
                        }
                        TrayAction::Inspect(key) => {
                            let _ = proxy.send_event(UserEvent::ShowWindow {
                                key: Some(key),
                                menu: None,
                            });
                        }
                        TrayAction::Quit => *control_flow = ControlFlow::Exit,
                        _ => {
                            let c = Arc::clone(&ctx);
                            let p = proxy.clone();
                            rt.spawn(async move {
                                let (cmd, payload) = match action {
                                    TrayAction::Start(key, pid, started_at) => (
                                        "start",
                                        json!({ "key": key, "pid": pid, "started_at": started_at }),
                                    ),
                                    TrayAction::Stop(key, pid, started_at) => (
                                        "stop",
                                        json!({ "key": key, "pid": pid, "started_at": started_at }),
                                    ),
                                    TrayAction::Restart(key, pid, started_at) => (
                                        "restart",
                                        json!({ "key": key, "pid": pid, "started_at": started_at }),
                                    ),
                                    TrayAction::OpenUrl(url) => ("open_url", json!({ "url": url })),
                                    TrayAction::RunHealthChecks => ("run_health_all", Value::Null),
                                    TrayAction::RefreshNow => ("refresh", Value::Null),
                                    TrayAction::ToggleLogin => (
                                        "set_launch_at_login",
                                        json!({ "enabled": !c.snapshot().summary.launch_at_login }),
                                    ),
                                    _ => return,
                                };
                                let req = IpcRequest {
                                    id: 0,
                                    cmd: cmd.into(),
                                    payload,
                                };
                                if let Err(err) =
                                    dispatch_ipc_request(req, Arc::clone(&c), &p).await
                                {
                                    eprintln!("Could not {cmd}: {err}");
                                    if c.visible.load(Ordering::Relaxed) {
                                        let msg = json!(err.to_string());
                                        let _ = p.send_event(UserEvent::EvalJs(format!(
                                            "window.__deploydeckError?.({msg})"
                                        )));
                                    } else if notify::notifications_enabled(&c.storage) {
                                        notify::send_macos_notification(
                                            "DeployDeck",
                                            "Command Failed",
                                            "Open DeployDeck and try the action again for details.",
                                        );
                                    }
                                }
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    });
}

const APP_URL: &str = "deploydeck://localhost/";

struct DashboardWindow {
    // Drop WebKit before its host window.
    view: wry::WebView,
    window: tao::window::Window,
    _menu: muda::Menu,
    fullscreen: bool,
}

fn build_dashboard(
    target: &EventLoopWindowTarget<UserEvent>,
    proxy: EventLoopProxy<UserEvent>,
    selected_key: Option<&str>,
    menu: Option<&str>,
) -> anyhow::Result<DashboardWindow> {
    let window = WindowBuilder::new()
        .with_title("DeployDeck")
        .with_inner_size(LogicalSize::new(1240.0, 820.0))
        .with_min_inner_size(LogicalSize::new(920.0, 600.0))
        .with_titlebar_transparent(true)
        .with_fullsize_content_view(true)
        .with_title_hidden(true)
        .build(target)?;

    // Only the embedded document may navigate here or call the native IPC bridge.
    let executable = std::env::current_exe().ok();
    let webview = WebViewBuilder::new()
        .with_transparent(true)
        .with_custom_protocol("deploydeck".into(), move |_, request| {
            use wry::http::{header, HeaderValue, Response, StatusCode};
            let mut response = Response::new(INDEX_HTML.as_bytes().into());
            if request.uri() != APP_URL {
                *response.status_mut() = StatusCode::NOT_FOUND;
                *response.body_mut() = [].as_slice().into();
                return response;
            }
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(concat!(
                    "default-src 'none'; script-src 'unsafe-inline'; ",
                    "style-src 'unsafe-inline'; img-src data:; base-uri 'none'; ",
                    "form-action 'none'; frame-ancestors 'none'"
                )),
            );
            response
        })
        .with_navigation_handler(|url| url == APP_URL)
        .with_new_window_req_handler(|_| false)
        .with_initialization_script(format!(
            "window.__initialKey = {}; window.__executablePath = {}; window.__initialMenu = {};",
            serde_json::to_string(&selected_key)?,
            serde_json::to_string(&executable.as_ref().and_then(|p| p.to_str()))?,
            serde_json::to_string(&menu)?
        ))
        .with_url(APP_URL)
        .with_ipc_handler(move |msg| {
            if msg.uri() == APP_URL {
                let _ = proxy.send_event(UserEvent::IpcMessage(msg.into_body()));
            }
        })
        .with_devtools(cfg!(debug_assertions))
        .build(&window)?;

    apply_macos_vibrancy(&window);
    let fullscreen = sync_macos_window_layout(&window);
    Ok(DashboardWindow {
        view: webview,
        window,
        _menu: init_macos_app_menu(),
        fullscreen,
    })
}

fn find_dep(ctx: &AppContext, key: &str) -> Option<crate::models::Deployment> {
    ctx.snapshot()
        .deployments
        .iter()
        .find(|d| d.key == key)
        .cloned()
}

fn selected_deployment(ctx: &AppContext, payload: &Value) -> anyhow::Result<models::Deployment> {
    let key = payload["key"].as_str().unwrap_or_default();
    let dep =
        find_dep(ctx, key).ok_or_else(|| anyhow::anyhow!("Deployment no longer available"))?;
    // A registry key or port can survive a process replacement while a menu is open.
    if payload.get("pid") != Some(&json!(dep.pid))
        || payload.get("started_at") != Some(&json!(dep.started_at))
    {
        anyhow::bail!("The process changed. Select it again to continue.");
    }
    Ok(dep)
}

async fn run_control(
    req: IpcRequest,
    ctx: Arc<AppContext>,
    proxy: &EventLoopProxy<UserEvent>,
) -> anyhow::Result<Value> {
    let dep = selected_deployment(&ctx, &req.payload)?;
    let key = dep.key.clone();
    if !ctx
        .pending_controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.clone())
    {
        anyhow::bail!("A command is already in progress for this deployment.");
    }
    let st = Arc::clone(&ctx.storage);
    let di = Arc::clone(&ctx.discovery);
    let result = tokio::task::spawn_blocking(move || match req.cmd.as_str() {
        "start" => control::start_deployment(&dep, &st, &di),
        "stop" => control::stop_deployment(
            &dep,
            req.payload["force"].as_bool().unwrap_or(false),
            &st,
            &di,
        ),
        "restart" => control::restart_deployment(&dep, &st, &di),
        _ => anyhow::bail!("Unknown deployment action"),
    })
    .await;
    // Respond as soon as the command returns. Refresh after the service settles,
    // including partial failures such as a failed start after a successful stop.
    let proxy = proxy.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        let _ = refresh(&ctx, &proxy, Refresh::Poll).await;
        ctx.pending_controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    });
    let message = result??;
    Ok(json!({ "message": message }))
}

#[derive(Clone, Copy)]
enum Refresh {
    Poll,
    Force,
    Metadata,
}

async fn refresh(
    ctx: &Arc<AppContext>,
    proxy: &EventLoopProxy<UserEvent>,
    mode: Refresh,
) -> anyhow::Result<()> {
    // Serialize discovery and publication so an older poll cannot overwrite a user action.
    let _guard = ctx.refresh_lock.lock().await;
    let c = Arc::clone(ctx);
    let mut snap = tokio::task::spawn_blocking(move || {
        let discovery = &c.discovery;
        match mode {
            Refresh::Force => {
                discovery.invalidate_slow_caches();
                discovery.scan()
            }
            Refresh::Poll => discovery.scan(),
            Refresh::Metadata => {
                let mut current = (*c.snapshot()).clone();
                discovery.refresh_metadata(&mut current);
                current
            }
        }
    })
    .await?;
    let previous = ctx.snapshot();
    snap.summary.revision = previous.summary.revision + 1;
    snap.summary.limit_managed_logs = ctx
        .storage
        .get_bool_setting(control::managed::LIMIT_SETTING, false);
    let script = if ctx.visible.load(Ordering::Relaxed) {
        Some(dashboard::update(&previous, &mut snap)?)
    } else {
        None
    };
    let snap = Arc::new(snap);
    *ctx.snapshot.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(&snap);
    let _ = proxy.send_event(UserEvent::SnapshotUpdated(snap, script));
    if !matches!(mode, Refresh::Metadata) {
        ctx.wake_probes.notify_one();
    }
    Ok(())
}

async fn handle_ipc_message(raw: String, ctx: Arc<AppContext>, proxy: EventLoopProxy<UserEvent>) {
    let Ok(req) = serde_json::from_str::<IpcRequest>(&raw) else {
        return;
    };
    let req_id = req.id;
    let result = dispatch_ipc_request(req, ctx, &proxy).await;

    let resp = match result {
        Ok(data) => IpcResponse {
            id: req_id,
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(e) => IpcResponse {
            id: req_id,
            ok: false,
            data: None,
            error: Some(e.to_string()),
        },
    };

    if let Ok(resp_json) = serde_json::to_string(&resp) {
        let js = format!(
            "window.__deploydeckResolve && window.__deploydeckResolve({});",
            resp_json
        );
        let _ = proxy.send_event(UserEvent::EvalJs(js));
    }
}

fn validate_registry(req: &UpsertRegistryRequest) -> anyhow::Result<()> {
    if req.name.trim().is_empty() || req.match_port == Some(0) {
        anyhow::bail!("Enter a valid name and port.");
    }
    if req.source == models::DeploymentSource::Process
        && req.match_port.is_none()
        && req.match_cmd.as_deref().is_none_or(|s| s.trim().is_empty())
    {
        anyhow::bail!("Enter a port or a command substring so DeployDeck can find this process.");
    }
    for url in [&req.url, &req.health_url].into_iter().flatten() {
        control::browser_url(url)?;
    }
    Ok(())
}

async fn check_updates(ctx: &AppContext, proxy: &EventLoopProxy<UserEvent>) -> updates::Status {
    ctx.updates
        .check(|| {
            let _ = proxy.send_event(UserEvent::UpdateChanged);
        })
        .await
}

async fn dispatch_ipc_request(
    req: IpcRequest,
    ctx: Arc<AppContext>,
    proxy: &EventLoopProxy<UserEvent>,
) -> anyhow::Result<Value> {
    match req.cmd.as_str() {
        "get_update_status" => Ok(serde_json::to_value(ctx.updates.status())?),
        "check_for_updates" => Ok(serde_json::to_value(check_updates(&ctx, proxy).await)?),
        "install_update" => {
            let version = req.payload["version"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Select an update first."))?;
            ctx.updates
                .install(version, || {
                    let _ = proxy.send_event(UserEvent::UpdateChanged);
                })
                .await?;
            let _ = proxy.send_event(UserEvent::Relaunched);
            Ok(serde_json::to_value(ctx.updates.status())?)
        }
        "get_snapshot" => {
            let snap = ctx.snapshot();
            // A direct push avoids materializing a second dashboard as a
            // serde_json::Value tree and encoding it again in the RPC envelope.
            if snap.summary.revision != 0 {
                let _ = proxy.send_event(UserEvent::EvalJs(dashboard::snapshot(&snap)?));
            }
            Ok(Value::Null)
        }
        "refresh" => {
            refresh(&ctx, proxy, Refresh::Force).await?;
            Ok(Value::Null)
        }
        "run_health_all" => {
            let count = ctx
                .health
                .run_due_checks(&ctx.snapshot().deployments, true)
                .await;
            refresh(&ctx, proxy, Refresh::Metadata).await?;
            Ok(json!({ "checked": count }))
        }
        "check_health_one" => {
            let key = req.payload["key"].as_str().unwrap_or_default().to_string();
            let url = req.payload["url"].as_str().map(|s| s.to_string());
            let dep = find_dep(&ctx, &key)
                .ok_or_else(|| anyhow::anyhow!("Deployment not found: {}", key))?;
            let target_url = url
                .filter(|u| !u.trim().is_empty())
                .or(dep.health_url.clone())
                .or(dep.url.clone())
                .ok_or_else(|| anyhow::anyhow!("No HTTP URL available for {}", dep.name))?;
            control::browser_url(&target_url)?;
            let rec = ctx
                .health
                .check_one(&dep.key, &dep.name, &target_url)
                .await?;
            refresh(&ctx, proxy, Refresh::Metadata).await?;
            Ok(serde_json::to_value(rec)?)
        }
        "start" => run_control(req, ctx, proxy).await,
        "stop" => run_control(req, ctx, proxy).await,
        "restart" => run_control(req, ctx, proxy).await,
        "open_url" => {
            let url = req.payload["url"].as_str().unwrap_or_default().to_owned();
            tokio::task::spawn_blocking(move || control::open_url(&url)).await??;
            Ok(json!({ "opened": true }))
        }
        "reveal_path" => {
            let path = req.payload["path"].as_str().unwrap_or_default().to_owned();
            tokio::task::spawn_blocking(move || control::reveal_path(&path)).await??;
            Ok(json!({ "revealed": true }))
        }
        "inspect" => {
            let dep = selected_deployment(&ctx, &req.payload)?;
            let st = Arc::clone(&ctx.storage);
            let reveal = req.payload["reveal_secrets"].as_bool().unwrap_or(false);
            let logs_only = req.payload["logs_only"].as_bool().unwrap_or(false);
            let details = tokio::task::spawn_blocking(move || {
                if logs_only {
                    control::inspect_logs(&dep, &st)
                } else {
                    control::inspect_deployment(&dep, &st, reveal)
                }
            })
            .await?;
            Ok(serde_json::to_value(details)?)
        }
        "read_logs" => {
            let dep = selected_deployment(&ctx, &req.payload)?;
            let st = Arc::clone(&ctx.storage);
            let source_id = req.payload["source_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let max_lines = req.payload["max_lines"].as_u64().unwrap_or(250) as usize;
            let logs = tokio::task::spawn_blocking(move || {
                control::read_deployment_logs(&dep, &st, Some(&source_id), max_lines)
            })
            .await??;
            Ok(serde_json::to_value(logs)?)
        }
        "get_registry" => {
            let id = req.payload["id"].as_str().unwrap_or_default();
            let entry = ctx
                .storage
                .get_registry(id)?
                .ok_or_else(|| anyhow::anyhow!("Deployment is no longer registered"))?;
            Ok(serde_json::to_value(entry)?)
        }
        "upsert_registry" => {
            let entry_req: UpsertRegistryRequest = serde_json::from_value(req.payload)?;
            validate_registry(&entry_req)?;
            let saved = ctx.storage.upsert_registry(entry_req)?;
            refresh(&ctx, proxy, Refresh::Poll).await?;
            Ok(serde_json::to_value(saved)?)
        }
        "delete_registry" => {
            let id = req.payload["id"].as_str().unwrap_or_default().to_string();
            ctx.storage.delete_registry(&id)?;
            refresh(&ctx, proxy, Refresh::Poll).await?;
            Ok(json!({ "deleted": true }))
        }
        "clear_events" => {
            ctx.storage.clear_events()?;
            refresh(&ctx, proxy, Refresh::Metadata).await?;
            Ok(json!({ "cleared": true }))
        }
        "set_launch_at_login" => {
            let enabled = req.payload["enabled"]
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("Missing login item setting"))?;
            let actual = tokio::task::spawn_blocking(move || control::set_launch_at_login(enabled))
                .await??;
            refresh(&ctx, proxy, Refresh::Metadata).await?;
            Ok(json!({ "launch_at_login": actual }))
        }
        "drag_window" => {
            let _ = proxy.send_event(UserEvent::DragWindow);
            Ok(json!({ "ok": true }))
        }
        "toggle_maximize" => {
            let _ = proxy.send_event(UserEvent::ToggleMaximize);
            Ok(json!({ "ok": true }))
        }
        "set_appearance" => {
            let mode = req.payload["mode"].as_str().unwrap_or("system").to_string();
            let _ = proxy.send_event(UserEvent::SetAppearance(mode.clone()));
            Ok(json!({ "mode": mode }))
        }
        "set_settings" => {
            if let Some(enabled) = req.payload["limit_managed_logs"].as_bool() {
                if enabled && !std::path::Path::new(control::managed::ROTATOR).is_file() {
                    anyhow::bail!("The macOS log rotation utility is unavailable on this Mac.");
                }
                ctx.storage
                    .set_bool_setting(control::managed::LIMIT_SETTING, enabled)?;
            }
            if let Some(enabled) = req.payload["notifications_enabled"].as_bool() {
                ctx.storage
                    .set_bool_setting(notify::SETTING_NOTIFICATIONS_ENABLED, enabled)?;
            }
            if let Some(enabled) = req.payload["http_title_probe_enabled"].as_bool() {
                ctx.storage
                    .set_bool_setting(notify::SETTING_HTTP_TITLE_PROBE_ENABLED, enabled)?;
            }
            refresh(&ctx, proxy, Refresh::Metadata).await?;
            Ok(json!({
                "limit_managed_logs": ctx.storage.get_bool_setting(control::managed::LIMIT_SETTING, false),
                "notifications_enabled": notify::notifications_enabled(&ctx.storage),
                "http_title_probe_enabled": notify::http_title_probe_enabled(&ctx.storage),
            }))
        }
        other => Err(anyhow::anyhow!("Unknown command: {}", other)),
    }
}

#[cfg(target_os = "macos")]
fn init_macos_app_menu() -> muda::Menu {
    use muda::accelerator::{Accelerator, Code, CMD_OR_CTRL};
    use muda::{Menu, MenuItem, PredefinedMenuItem, Submenu};
    let command = |id: &str, label: &str, key| {
        MenuItem::with_id(
            id,
            label,
            true,
            Some(Accelerator::new(Some(CMD_OR_CTRL), key)),
        )
    };
    let app_menu = Menu::new();
    let app_sub = Submenu::new("DeployDeck", true);
    let _ = app_sub.append(&PredefinedMenuItem::about(None, None));
    let _ = app_sub.append(&MenuItem::with_id(
        tray::MENU_CHECK_UPDATES,
        "Check for Updates…",
        true,
        None,
    ));
    let _ = app_sub.append(&PredefinedMenuItem::separator());
    let _ = app_sub.append(&command("ui:settings", "Settings…", Code::Comma));
    let _ = app_sub.append(&PredefinedMenuItem::separator());
    let _ = app_sub.append(&PredefinedMenuItem::services(None));
    let _ = app_sub.append(&PredefinedMenuItem::separator());
    let _ = app_sub.append(&PredefinedMenuItem::hide(None));
    let _ = app_sub.append(&PredefinedMenuItem::hide_others(None));
    let _ = app_sub.append(&PredefinedMenuItem::show_all(None));
    let _ = app_sub.append(&PredefinedMenuItem::separator());
    let _ = app_sub.append(&PredefinedMenuItem::quit(None));
    let _ = app_menu.append(&app_sub);

    let file_sub = Submenu::new("File", true);
    let _ = file_sub.append(&command("ui:register", "Register Deployment…", Code::KeyN));
    let _ = file_sub.append(&PredefinedMenuItem::separator());
    let _ = file_sub.append(&PredefinedMenuItem::close_window(None));
    let _ = app_menu.append(&file_sub);

    let edit_sub = Submenu::new("Edit", true);
    let _ = edit_sub.append(&PredefinedMenuItem::undo(None));
    let _ = edit_sub.append(&PredefinedMenuItem::redo(None));
    let _ = edit_sub.append(&PredefinedMenuItem::separator());
    let _ = edit_sub.append(&PredefinedMenuItem::cut(None));
    let _ = edit_sub.append(&PredefinedMenuItem::copy(None));
    let _ = edit_sub.append(&PredefinedMenuItem::paste(None));
    let _ = edit_sub.append(&PredefinedMenuItem::select_all(None));
    let _ = edit_sub.append(&PredefinedMenuItem::separator());
    let _ = edit_sub.append(&command("ui:find", "Find…", Code::KeyF));
    let _ = app_menu.append(&edit_sub);

    let view_sub = Submenu::new("View", true);
    let _ = view_sub.append(&command("ui:inspector", "Toggle Inspector", Code::KeyI));
    let _ = view_sub.append(&command("ui:refresh", "Refresh", Code::KeyR));
    let _ = view_sub.append(&PredefinedMenuItem::separator());
    let _ = view_sub.append(&PredefinedMenuItem::fullscreen(None));
    let _ = app_menu.append(&view_sub);

    let win_sub = Submenu::new("Window", true);
    let _ = win_sub.append(&PredefinedMenuItem::minimize(None));
    let _ = win_sub.append(&PredefinedMenuItem::maximize(None));
    let _ = win_sub.append(&PredefinedMenuItem::separator());
    let _ = win_sub.append(&MenuItem::with_id(
        tray::MENU_OPEN_WINDOW,
        "DeployDeck",
        true,
        None,
    ));
    let _ = app_menu.append(&win_sub);

    app_menu.init_for_nsapp();
    app_menu
}

#[cfg(not(target_os = "macos"))]
fn init_macos_app_menu() {}

#[cfg(target_os = "macos")]
fn apply_macos_vibrancy(window: &tao::window::Window) {
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSAutoresizingMaskOptions, NSColor, NSToolbar, NSVisualEffectBlendingMode,
        NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindow,
        NSWindowOrderingMode, NSWindowToolbarStyle,
    };
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let ns_win_ptr = window.ns_window() as *const NSWindow;
    if ns_win_ptr.is_null() {
        return;
    }
    unsafe {
        let ns_win = &*ns_win_ptr;
        ns_win.setOpaque(false);
        let clear = NSColor::clearColor();
        ns_win.setBackgroundColor(Some(&clear));

        // Attach a hidden unified toolbar so macOS positions traffic lights inside the floating glass sidebar
        let toolbar_id = NSString::from_str("DeployDeckToolbar");
        let toolbar = NSToolbar::initWithIdentifier(NSToolbar::alloc(mtm), &toolbar_id);
        #[allow(deprecated)]
        toolbar.setShowsBaselineSeparator(false);
        ns_win.setToolbar(Some(&toolbar));
        ns_win.setToolbarStyle(NSWindowToolbarStyle::Unified);

        if let Some(content_view) = ns_win.contentView() {
            let bounds = content_view.bounds();
            let vfx = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), bounds);
            vfx.setMaterial(NSVisualEffectMaterial::Sidebar);
            vfx.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            vfx.setState(NSVisualEffectState::FollowsWindowActiveState);
            vfx.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            content_view.addSubview_positioned_relativeTo(&vfx, NSWindowOrderingMode::Below, None);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn apply_macos_vibrancy(_window: &tao::window::Window) {}

#[cfg(target_os = "macos")]
fn sync_macos_window_layout(window: &tao::window::Window) -> bool {
    use objc2_app_kit::{NSWindow, NSWindowStyleMask};

    let ns_win_ptr = window.ns_window() as *const NSWindow;
    if ns_win_ptr.is_null() {
        return false;
    }
    unsafe {
        let ns_win = &*ns_win_ptr;
        let is_fs = ns_win.styleMask().contains(NSWindowStyleMask::FullScreen);

        // Hide the empty unified NSToolbar in Full Screen so macOS never clips or offsets the top 52pt,
        // and restore it in windowed mode to keep native traffic lights inset inside the floating sidebar.
        if let Some(toolbar) = ns_win.toolbar() {
            if toolbar.isVisible() == is_fs {
                toolbar.setVisible(!is_fs);
            }
        }

        // Keep NSVisualEffectView and WKWebView pinned strictly to contentView.bounds() across full-screen transitions
        if let Some(content_view) = ns_win.contentView() {
            let bounds = content_view.bounds();
            let subviews = content_view.subviews();
            for subview in subviews.iter() {
                subview.setFrame(bounds);
            }
        }

        is_fs
    }
}

#[cfg(not(target_os = "macos"))]
fn sync_macos_window_layout(_window: &tao::window::Window) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn apply_macos_appearance(window: &tao::window::Window, mode: &str) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
        NSWindow,
    };

    let ns_win_ptr = window.ns_window() as *const NSWindow;
    if ns_win_ptr.is_null() {
        return;
    }
    unsafe {
        let ns_win = &*ns_win_ptr;
        match mode {
            "light" => {
                let app = NSAppearance::appearanceNamed(NSAppearanceNameAqua);
                ns_win.setAppearance(app.as_deref());
            }
            "dark" => {
                let app = NSAppearance::appearanceNamed(NSAppearanceNameDarkAqua);
                ns_win.setAppearance(app.as_deref());
            }
            _ => {
                ns_win.setAppearance(None);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn apply_macos_appearance(_window: &tao::window::Window, _mode: &str) {}

fn set_dock_visible(visible: bool) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    if let Some(mtm) = MainThreadMarker::new() {
        let policy = if visible {
            NSApplicationActivationPolicy::Regular
        } else {
            NSApplicationActivationPolicy::Accessory
        };
        NSApplication::sharedApplication(mtm).setActivationPolicy(policy);
    }
}

#[cfg(target_os = "macos")]
fn activate_macos_app() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    if let Some(mtm) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }
}

#[cfg(not(target_os = "macos"))]
fn activate_macos_app() {}

fn run_cli_status() -> anyhow::Result<()> {
    let storage = Arc::new(Storage::open()?);
    let discovery = DiscoveryEngine::new(storage);
    let snap = discovery.scan();

    println!(
        "DeployDeck — {} active | {}/{} pinned up | {} need attention | {:.1} MB RAM | {:.1}% CPU",
        snap.summary.active_deployments,
        snap.summary.pinned_running,
        snap.summary.total_pinned,
        snap.summary.attention_count,
        snap.summary.total_memory_mb,
        snap.summary.total_cpu_percent
    );
    println!(
        "{:<24} {:<8} {:<10} {:<8} {:<8} {:<10} GIT / URL",
        "NAME", "SOURCE", "STATUS", "PORT", "PID", "MEM"
    );
    println!("{}", "-".repeat(96));

    for d in snap.deployments.iter().filter(|d| !d.is_system_noise) {
        let status = match d.status {
            DeploymentStatus::Running => "running",
            DeploymentStatus::Stopped => "stopped",
            DeploymentStatus::Crashed => "CRASHED",
            DeploymentStatus::Degraded => "DEGRADED",
            DeploymentStatus::Error => "ERROR",
        };
        let src = format!("{:?}", d.source).to_lowercase();
        let port = d
            .primary_port
            .map(|p| format!(":{}", p))
            .unwrap_or_else(|| "-".to_string());
        let pid = d
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        let mem = if d.memory_mb > 0.0 {
            format!("{:.1}MB", d.memory_mb)
        } else {
            "-".to_string()
        };
        let mut meta_parts = Vec::new();
        if let Some(fw) = &d.framework {
            meta_parts.push(fw.clone());
        }
        if let Some(l) = &d.launcher {
            meta_parts.push(format!("via {}", l));
        }
        if let Some(g) = &d.git {
            meta_parts.push(format!("{}@{}", g.branch, g.commit));
        }
        if let Some(u) = d.url.as_deref().and_then(control::public_url) {
            meta_parts.push(u);
        }
        let extra = meta_parts.join(" · ");
        let pin = if d.pinned { "*" } else { " " };
        println!(
            "{}{:<23} {:<8} {:<10} {:<8} {:<8} {:<10} {}",
            pin,
            truncate(&d.name, 22),
            src,
            status,
            port,
            pid,
            mem,
            extra
        );
    }

    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_registration_requires_a_match_and_web_urls() {
        let mut request: UpsertRegistryRequest = serde_json::from_value(json!({
            "name": "API", "source": "process", "notes": "", "tags": []
        }))
        .unwrap();
        assert!(validate_registry(&request).is_err());
        request.match_port = Some(8080);
        assert!(validate_registry(&request).is_ok());
        request.match_port = None;
        request.match_cmd = Some("server".into());
        assert!(validate_registry(&request).is_ok());
        request.health_url = Some("file:///example".into());
        assert!(validate_registry(&request).is_err());
    }

    #[test]
    fn stale_or_missing_pid_cannot_select_a_replacement_process() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let mut snap = DashboardSnapshot::default();
        snap.deployments.push(
            serde_json::from_value(json!({
                "key":"reg:api", "pid":222, "started_at":"new", "name":"API", "source":"process", "status":"running",
                "pinned":true, "group_name":"API", "notes":"", "tags":[], "is_system_noise":false,
                "ports":[], "log_paths":[], "process_chain":[], "memory_mb":0, "cpu_percent":0,
                "health_interval_secs":30, "auto_check":false
            }))
            .unwrap(),
        );
        let ctx = AppContext {
            updates: Default::default(),
            discovery: Arc::new(DiscoveryEngine::new(Arc::clone(&storage))),
            health: Arc::new(HealthEngine::new(Arc::clone(&storage)).unwrap()),
            storage,
            snapshot: RwLock::new(Arc::new(snap)),
            refresh_lock: Default::default(),
            visible: AtomicBool::new(false),
            pending_controls: Default::default(),
            wake_discovery: Default::default(),
            wake_probes: Default::default(),
        };
        assert!(selected_deployment(&ctx, &json!({"key":"reg:api"})).is_err());
        assert!(selected_deployment(&ctx, &json!({"key":"reg:api","pid":111})).is_err());
        assert!(
            selected_deployment(&ctx, &json!({"key":"reg:api","pid":222,"started_at":"old"}))
                .is_err()
        );
        assert!(
            selected_deployment(&ctx, &json!({"key":"reg:api","pid":222,"started_at":"new"}))
                .is_ok()
        );
    }
}
