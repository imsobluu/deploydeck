mod control;
mod discovery;
mod health;
mod mcp;
mod models;
mod notify;
mod storage;
mod tray;

use crate::discovery::DiscoveryEngine;
use crate::health::HealthEngine;
use crate::models::{DashboardSnapshot, DeploymentStatus, UpsertRegistryRequest};
use crate::storage::Storage;
use crate::tray::{TrayAction, TrayController};
use muda::MenuEvent;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
#[cfg(target_os = "macos")]
use tao::platform::macos::{
    ActivationPolicy, EventLoopExtMacOS, WindowBuilderExtMacOS, WindowExtMacOS,
};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

const INDEX_HTML: &str = include_str!("../assets/index.html");

#[derive(Debug)]
enum UserEvent {
    SnapshotUpdated(DashboardSnapshot),
    EvalJs(String),
    IpcMessage(String),
    MenuActivated(String),
    ShowAndInspect(Option<String>),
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
    storage: Arc<Storage>,
    discovery: Arc<DiscoveryEngine>,
    health: Arc<HealthEngine>,
    snapshot: Arc<RwLock<DashboardSnapshot>>,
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

    let initial_snapshot = discovery.scan();
    let snapshot = Arc::new(RwLock::new(initial_snapshot.clone()));

    let ctx = Arc::new(AppContext {
        storage: Arc::clone(&storage),
        discovery: Arc::clone(&discovery),
        health: Arc::clone(&health),
        snapshot: Arc::clone(&snapshot),
    });

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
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
    init_macos_app_menu();

    let mut win_builder = WindowBuilder::new()
        .with_title("DeployDeck")
        .with_inner_size(LogicalSize::new(1240.0, 820.0))
        .with_min_inner_size(LogicalSize::new(920.0, 600.0))
        .with_visible(!tray_only);

    #[cfg(target_os = "macos")]
    {
        win_builder = win_builder
            .with_titlebar_transparent(true)
            .with_fullsize_content_view(true)
            .with_title_hidden(true);
    }

    let window = win_builder.build(&event_loop)?;

    let ipc_proxy = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_transparent(true)
        .with_custom_protocol("deploydeck".into(), move |_webview_id, request| {
            let path = request.uri().path();
            if path == "/" || path.is_empty() || path == "/index.html" {
                wry::http::Response::builder()
                    .header("Content-Type", "text/html; charset=utf-8")
                    .body(INDEX_HTML.as_bytes().to_vec().into())
                    .unwrap()
            } else {
                wry::http::Response::builder()
                    .status(404)
                    .body(b"Not Found".to_vec().into())
                    .unwrap()
            }
        })
        .with_url("deploydeck://localhost/")
        .with_ipc_handler(move |msg| {
            let _ = ipc_proxy.send_event(UserEvent::IpcMessage(msg.into_body()));
        })
        .with_devtools(cfg!(debug_assertions))
        .build(&window)?;

    // Apply vibrancy + unified toolbar AFTER wry sets its WryWebViewParent contentView
    apply_macos_vibrancy(&window);
    sync_macos_window_layout(&window);

    // Spawn background polling & health check loop
    {
        let bg_ctx = Arc::clone(&ctx);
        let bg_proxy = proxy.clone();
        rt.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(3500));
            loop {
                ticker.tick().await;

                let d = Arc::clone(&bg_ctx.discovery);
                let snap = tokio::task::spawn_blocking(move || d.scan())
                    .await
                    .unwrap_or_else(|_| bg_ctx.snapshot.read().unwrap().clone());

                // Run due automatic health checks & lightweight HTTP <title> probes
                let probed_titles = bg_ctx
                    .health
                    .probe_http_titles(&snap.deployments, &bg_ctx.discovery)
                    .await;
                let ran_health =
                    if bg_ctx.health.next_check_delay(&snap.deployments) == Some(Duration::ZERO) {
                        bg_ctx.health.run_due_checks(&snap.deployments, false).await
                    } else {
                        0
                    };

                if ran_health > 0 || probed_titles > 0 {
                    let d2 = Arc::clone(&bg_ctx.discovery);
                    let mut updated = snap.clone();
                    if let Ok(updated) = tokio::task::spawn_blocking(move || {
                        d2.refresh_metadata(&mut updated);
                        updated
                    })
                    .await
                    {
                        *bg_ctx.snapshot.write().unwrap() = updated.clone();
                        let _ = bg_proxy.send_event(UserEvent::SnapshotUpdated(updated));
                        continue;
                    }
                }

                *bg_ctx.snapshot.write().unwrap() = snap.clone();
                let _ = bg_proxy.send_event(UserEvent::SnapshotUpdated(snap));
            }
        });
    }

    let mut is_window_visible = !tray_only;
    let mut last_fullscreen = false;

    event_loop.run(move |event, _, control_flow| {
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
                let is_fs = sync_macos_window_layout(&window);
                if is_fs != last_fullscreen {
                    last_fullscreen = is_fs;
                    let _ = webview.evaluate_script(&format!(
                        "window.__deploydeckFullscreen && window.__deploydeckFullscreen({});",
                        if is_fs { "true" } else { "false" }
                    ));
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Keep running in the menu bar when closed!
                window.set_visible(false);
                is_window_visible = false;
            }
            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => {
                window.set_visible(true);
                window.set_focus();
                activate_macos_app();
                is_window_visible = true;
                let snap = ctx.snapshot.read().unwrap().clone();
                push_snapshot_to_webview(&webview, &snap);
            }
            Event::UserEvent(UserEvent::ShowAndInspect(opt_key)) => {
                window.set_visible(true);
                window.set_focus();
                activate_macos_app();
                is_window_visible = true;
                let snap = ctx.snapshot.read().unwrap().clone();
                push_snapshot_to_webview(&webview, &snap);
                if let Some(key) = opt_key {
                    if let Ok(key_json) = serde_json::to_string(&key) {
                        let _ = webview.evaluate_script(&format!(
                            "window.__deploydeckSelect && window.__deploydeckSelect({});",
                            key_json
                        ));
                    }
                }
            }
            Event::UserEvent(UserEvent::SnapshotUpdated(snap)) => {
                tray_ctrl.update(&snap);
                if is_window_visible {
                    push_snapshot_to_webview(&webview, &snap);
                }
            }
            Event::UserEvent(UserEvent::EvalJs(script)) => {
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(UserEvent::DragWindow) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(UserEvent::ToggleMaximize) => {
                window.set_maximized(!window.is_maximized());
            }
            Event::UserEvent(UserEvent::SetAppearance(mode)) => {
                apply_macos_appearance(&window, &mode);
            }
            Event::UserEvent(UserEvent::IpcMessage(raw)) => {
                let ctx_clone = Arc::clone(&ctx);
                let proxy_clone = proxy.clone();
                rt.spawn(async move {
                    handle_ipc_message(raw, ctx_clone, proxy_clone).await;
                });
            }
            Event::UserEvent(UserEvent::MenuActivated(menu_id)) => {
                if let Some(action) = tray_ctrl.resolve_action(&menu_id) {
                    match action {
                        TrayAction::OpenWindow => {
                            let _ = proxy.send_event(UserEvent::ShowAndInspect(None));
                        }
                        TrayAction::Inspect(key) => {
                            let _ = proxy.send_event(UserEvent::ShowAndInspect(Some(key)));
                        }
                        TrayAction::OpenUrl(url) => {
                            let _ = control::open_url(&url);
                        }
                        TrayAction::Quit => {
                            *control_flow = ControlFlow::Exit;
                        }
                        TrayAction::RefreshNow => {
                            let c = Arc::clone(&ctx);
                            let p = proxy.clone();
                            rt.spawn(async move {
                                refresh_now(&c, &p).await;
                            });
                        }
                        TrayAction::RunHealthChecks => {
                            let c = Arc::clone(&ctx);
                            let p = proxy.clone();
                            rt.spawn(async move {
                                let snap = c.snapshot.read().unwrap().clone();
                                let _ = c.health.run_due_checks(&snap.deployments, true).await;
                                refresh_now(&c, &p).await;
                            });
                        }
                        TrayAction::ToggleLogin => {
                            let enabled = !discovery::is_launch_at_login_enabled();
                            let _ = control::set_launch_at_login(enabled);
                            let c = Arc::clone(&ctx);
                            let p = proxy.clone();
                            rt.spawn(async move {
                                refresh_now(&c, &p).await;
                            });
                        }
                        TrayAction::Start(key) => {
                            let c = Arc::clone(&ctx);
                            let p = proxy.clone();
                            rt.spawn(async move {
                                if let Some(dep) = find_dep(&c, &key) {
                                    let _ = tokio::task::spawn_blocking({
                                        let st = Arc::clone(&c.storage);
                                        let di = Arc::clone(&c.discovery);
                                        move || control::start_deployment(&dep, &st, &di)
                                    })
                                    .await;
                                    tokio::time::sleep(Duration::from_millis(600)).await;
                                    refresh_now(&c, &p).await;
                                }
                            });
                        }
                        TrayAction::Stop(key) => {
                            let c = Arc::clone(&ctx);
                            let p = proxy.clone();
                            rt.spawn(async move {
                                if let Some(dep) = find_dep(&c, &key) {
                                    let _ = tokio::task::spawn_blocking({
                                        let st = Arc::clone(&c.storage);
                                        let di = Arc::clone(&c.discovery);
                                        move || control::stop_deployment(&dep, false, &st, &di)
                                    })
                                    .await;
                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                    refresh_now(&c, &p).await;
                                }
                            });
                        }
                        TrayAction::Restart(key) => {
                            let c = Arc::clone(&ctx);
                            let p = proxy.clone();
                            rt.spawn(async move {
                                if let Some(dep) = find_dep(&c, &key) {
                                    let _ = tokio::task::spawn_blocking({
                                        let st = Arc::clone(&c.storage);
                                        let di = Arc::clone(&c.discovery);
                                        move || control::restart_deployment(&dep, &st, &di)
                                    })
                                    .await;
                                    tokio::time::sleep(Duration::from_millis(700)).await;
                                    refresh_now(&c, &p).await;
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

fn push_snapshot_to_webview(webview: &wry::WebView, snap: &DashboardSnapshot) {
    if let Ok(json_str) = serde_json::to_string(snap) {
        let js = format!(
            "window.__deploydeckSnapshot && window.__deploydeckSnapshot({});",
            json_str
        );
        let _ = webview.evaluate_script(&js);
    }
}

fn find_dep(ctx: &Arc<AppContext>, key: &str) -> Option<crate::models::Deployment> {
    ctx.snapshot
        .read()
        .unwrap()
        .deployments
        .iter()
        .find(|d| d.key == key)
        .cloned()
}

async fn refresh_now(
    ctx: &Arc<AppContext>,
    proxy: &EventLoopProxy<UserEvent>,
) -> DashboardSnapshot {
    let d = Arc::clone(&ctx.discovery);
    d.invalidate_slow_caches();
    let snap = tokio::task::spawn_blocking(move || d.scan())
        .await
        .unwrap_or_else(|_| ctx.snapshot.read().unwrap().clone());
    *ctx.snapshot.write().unwrap() = snap.clone();
    let _ = proxy.send_event(UserEvent::SnapshotUpdated(snap.clone()));
    snap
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

async fn dispatch_ipc_request(
    req: IpcRequest,
    ctx: Arc<AppContext>,
    proxy: &EventLoopProxy<UserEvent>,
) -> anyhow::Result<Value> {
    match req.cmd.as_str() {
        "get_snapshot" => {
            let snap = ctx.snapshot.read().unwrap().clone();
            Ok(serde_json::to_value(snap)?)
        }
        "refresh" => {
            let snap = refresh_now(&ctx, proxy).await;
            Ok(serde_json::to_value(snap)?)
        }
        "run_health_all" => {
            let snap = ctx.snapshot.read().unwrap().clone();
            let count = ctx.health.run_due_checks(&snap.deployments, true).await;
            let updated = refresh_now(&ctx, proxy).await;
            Ok(json!({ "checked": count, "snapshot": updated }))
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
            let rec = ctx
                .health
                .check_one(&dep.key, &dep.name, &target_url)
                .await?;
            let _ = refresh_now(&ctx, proxy).await;
            Ok(serde_json::to_value(rec)?)
        }
        "start" => {
            let key = req.payload["key"].as_str().unwrap_or_default().to_string();
            let dep = find_dep(&ctx, &key)
                .ok_or_else(|| anyhow::anyhow!("Deployment not found: {}", key))?;
            let st = Arc::clone(&ctx.storage);
            let di = Arc::clone(&ctx.discovery);
            let msg =
                tokio::task::spawn_blocking(move || control::start_deployment(&dep, &st, &di))
                    .await??;
            tokio::time::sleep(Duration::from_millis(600)).await;
            let _ = refresh_now(&ctx, proxy).await;
            Ok(json!({ "message": msg }))
        }
        "stop" => {
            let key = req.payload["key"].as_str().unwrap_or_default().to_string();
            let force = req.payload["force"].as_bool().unwrap_or(false);
            let dep = find_dep(&ctx, &key)
                .ok_or_else(|| anyhow::anyhow!("Deployment not found: {}", key))?;
            let st = Arc::clone(&ctx.storage);
            let di = Arc::clone(&ctx.discovery);
            let msg = tokio::task::spawn_blocking(move || {
                control::stop_deployment(&dep, force, &st, &di)
            })
            .await??;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = refresh_now(&ctx, proxy).await;
            Ok(json!({ "message": msg }))
        }
        "restart" => {
            let key = req.payload["key"].as_str().unwrap_or_default().to_string();
            let dep = find_dep(&ctx, &key)
                .ok_or_else(|| anyhow::anyhow!("Deployment not found: {}", key))?;
            let st = Arc::clone(&ctx.storage);
            let di = Arc::clone(&ctx.discovery);
            let msg =
                tokio::task::spawn_blocking(move || control::restart_deployment(&dep, &st, &di))
                    .await??;
            tokio::time::sleep(Duration::from_millis(700)).await;
            let _ = refresh_now(&ctx, proxy).await;
            Ok(json!({ "message": msg }))
        }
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
            let key = req.payload["key"].as_str().unwrap_or_default().to_string();
            let dep = find_dep(&ctx, &key)
                .ok_or_else(|| anyhow::anyhow!("Deployment not found: {}", key))?;
            let st = Arc::clone(&ctx.storage);
            let details =
                tokio::task::spawn_blocking(move || control::inspect_deployment(&dep, &st, false))
                    .await?;
            Ok(serde_json::to_value(details)?)
        }
        "read_logs" => {
            let source_id = req.payload["source_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let max_lines = req.payload["max_lines"].as_u64().unwrap_or(250) as usize;
            let logs = tokio::task::spawn_blocking(move || {
                control::read_inspected_logs(&source_id, max_lines)
            })
            .await??;
            Ok(serde_json::to_value(logs)?)
        }
        "upsert_registry" => {
            let entry_req: UpsertRegistryRequest = serde_json::from_value(req.payload)?;
            let saved = ctx.storage.upsert_registry(entry_req)?;
            let _ = refresh_now(&ctx, proxy).await;
            Ok(serde_json::to_value(saved)?)
        }
        "delete_registry" => {
            let id = req.payload["id"].as_str().unwrap_or_default().to_string();
            ctx.storage.delete_registry(&id)?;
            let _ = refresh_now(&ctx, proxy).await;
            Ok(json!({ "deleted": true }))
        }
        "clear_events" => {
            ctx.storage.clear_events()?;
            let _ = refresh_now(&ctx, proxy).await;
            Ok(json!({ "cleared": true }))
        }
        "set_launch_at_login" => {
            let enabled = req.payload["enabled"].as_bool().unwrap_or(false);
            let actual = control::set_launch_at_login(enabled)?;
            let _ = refresh_now(&ctx, proxy).await;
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
            if let Some(enabled) = req.payload["notifications_enabled"].as_bool() {
                ctx.storage
                    .set_bool_setting(notify::SETTING_NOTIFICATIONS_ENABLED, enabled)?;
            }
            if let Some(enabled) = req.payload["http_title_probe_enabled"].as_bool() {
                ctx.storage
                    .set_bool_setting(notify::SETTING_HTTP_TITLE_PROBE_ENABLED, enabled)?;
            }
            let _ = refresh_now(&ctx, proxy).await;
            Ok(json!({
                "notifications_enabled": notify::notifications_enabled(&ctx.storage),
                "http_title_probe_enabled": notify::http_title_probe_enabled(&ctx.storage),
            }))
        }
        other => Err(anyhow::anyhow!("Unknown command: {}", other)),
    }
}

#[cfg(target_os = "macos")]
fn init_macos_app_menu() {
    use muda::{Menu, PredefinedMenuItem, Submenu};
    let app_menu = Menu::new();
    let app_sub = Submenu::new("DeployDeck", true);
    let _ = app_sub.append(&PredefinedMenuItem::about(None, None));
    let _ = app_sub.append(&PredefinedMenuItem::separator());
    let _ = app_sub.append(&PredefinedMenuItem::hide(None));
    let _ = app_sub.append(&PredefinedMenuItem::hide_others(None));
    let _ = app_sub.append(&PredefinedMenuItem::show_all(None));
    let _ = app_sub.append(&PredefinedMenuItem::separator());
    let _ = app_sub.append(&PredefinedMenuItem::quit(None));
    let _ = app_menu.append(&app_sub);

    let edit_sub = Submenu::new("Edit", true);
    let _ = edit_sub.append(&PredefinedMenuItem::undo(None));
    let _ = edit_sub.append(&PredefinedMenuItem::redo(None));
    let _ = edit_sub.append(&PredefinedMenuItem::separator());
    let _ = edit_sub.append(&PredefinedMenuItem::cut(None));
    let _ = edit_sub.append(&PredefinedMenuItem::copy(None));
    let _ = edit_sub.append(&PredefinedMenuItem::paste(None));
    let _ = edit_sub.append(&PredefinedMenuItem::select_all(None));
    let _ = app_menu.append(&edit_sub);

    let win_sub = Submenu::new("Window", true);
    let _ = win_sub.append(&PredefinedMenuItem::minimize(None));
    let _ = win_sub.append(&PredefinedMenuItem::close_window(None));
    let _ = app_menu.append(&win_sub);

    app_menu.init_for_nsapp();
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
