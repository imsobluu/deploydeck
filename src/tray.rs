use crate::models::{DashboardSnapshot, Deployment, DeploymentSource, DeploymentStatus};
use crate::updates::{Phase, Status};
use muda::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub const MENU_CHECK_UPDATES: &str = "ui:check-updates";
pub const MENU_OPEN_WINDOW: &str = "app:open";
pub const MENU_REFRESH_NOW: &str = "app:refresh";
pub const MENU_RUN_HEALTH: &str = "app:health";
pub const MENU_TOGGLE_LOGIN: &str = "app:login";
pub const MENU_QUIT: &str = "app:quit";

#[derive(Debug, Clone)]
pub enum TrayAction {
    OpenWindow,
    RefreshNow,
    RunHealthChecks,
    ToggleLogin,
    Quit,
    Inspect(String),
    OpenUrl(String),
    Start(String, Option<u32>, Option<String>),
    Stop(String, Option<u32>, Option<String>),
    Restart(String, Option<u32>, Option<String>),
}

#[derive(Default, Hash)]
struct UpdateMenu {
    version: Option<String>,
    busy: bool,
}

pub struct TrayController {
    updates: UpdateMenu,
    tray: TrayIcon,
    last_signature: u64,
    action_map: HashMap<String, TrayAction>,
}

impl TrayController {
    pub fn new(initial: &DashboardSnapshot) -> anyhow::Result<Self> {
        let icon = build_template_icon()?;
        let items = select_tray_deployments(initial);
        let updates = UpdateMenu::default();
        let sig = compute_menu_signature(initial, &items, &updates);
        let (menu, action_map) = build_menu(initial, &items, &updates);
        let title = format_tray_title(initial);

        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_icon_as_template(true)
            .with_title(&title)
            .with_tooltip("DeployDeck — Local Mac Deployments")
            .with_menu(Box::new(menu))
            .build()?;

        Ok(Self {
            tray,
            updates,
            last_signature: sig,
            action_map,
        })
    }

    pub fn set_update(&mut self, snapshot: &DashboardSnapshot, status: &Status) {
        self.updates = UpdateMenu {
            version: status.available_version.clone(),
            busy: matches!(status.phase, Phase::Checking | Phase::Installing),
        };
        self.update(snapshot);
    }

    pub fn update(&mut self, snapshot: &DashboardSnapshot) {
        let items = select_tray_deployments(snapshot);
        let sig = compute_menu_signature(snapshot, &items, &self.updates);
        if sig != self.last_signature {
            self.tray.set_title(Some(&format_tray_title(snapshot)));
            let (menu, action_map) = build_menu(snapshot, &items, &self.updates);
            self.tray.set_menu(Some(Box::new(menu)));
            self.action_map = action_map;
            self.last_signature = sig;
        }
    }

    pub fn resolve_action(&self, menu_id: &str) -> Option<TrayAction> {
        match menu_id {
            MENU_OPEN_WINDOW => Some(TrayAction::OpenWindow),
            MENU_REFRESH_NOW => Some(TrayAction::RefreshNow),
            MENU_RUN_HEALTH => Some(TrayAction::RunHealthChecks),
            MENU_TOGGLE_LOGIN => Some(TrayAction::ToggleLogin),
            MENU_QUIT => Some(TrayAction::Quit),
            other => self.action_map.get(other).cloned(),
        }
    }
}

fn format_tray_title(snapshot: &DashboardSnapshot) -> String {
    if snapshot.summary.attention_count > 0 {
        format!(
            "{} · {}!",
            snapshot.summary.active_deployments, snapshot.summary.attention_count
        )
    } else {
        format!("{}", snapshot.summary.active_deployments)
    }
}

fn can_start(d: &Deployment) -> bool {
    match d.source {
        DeploymentSource::Process => d.start_cmd.as_ref().is_some_and(|s| !s.trim().is_empty()),
        DeploymentSource::Launchd => d.service_ref.is_some(),
        DeploymentSource::Docker | DeploymentSource::Brew => true,
    }
}

fn compute_menu_signature(
    snapshot: &DashboardSnapshot,
    items: &[&Deployment],
    updates: &UpdateMenu,
) -> u64 {
    let mut hash = DefaultHasher::new();
    updates.hash(&mut hash);
    let s = &snapshot.summary;
    (
        s.active_deployments,
        s.pinned_running,
        s.total_pinned,
        s.attention_count,
        s.launch_at_login,
    )
        .hash(&mut hash);
    for d in items {
        (
            &d.key,
            &d.name,
            &d.status,
            d.primary_port,
            d.pid,
            &d.started_at,
            &d.service_ref,
            &d.url,
            d.pinned,
            can_start(d),
        )
            .hash(&mut hash);
    }
    hash.finish()
}

fn select_tray_deployments(snapshot: &DashboardSnapshot) -> Vec<&Deployment> {
    let mut group_counts = HashMap::new();
    snapshot
        .deployments
        .iter()
        .filter(|d| {
            if d.is_system_noise {
                return false;
            }
            if d.pinned
                || matches!(
                    d.status,
                    DeploymentStatus::Crashed
                        | DeploymentStatus::Degraded
                        | DeploymentStatus::Error
                )
            {
                return true;
            }
            if d.status != DeploymentStatus::Running {
                return false;
            }
            let count = group_counts.entry(&d.group_name).or_insert(0);
            *count += 1;
            *count <= 2
        })
        .take(14)
        .collect()
}

fn build_menu(
    snapshot: &DashboardSnapshot,
    items: &[&Deployment],
    updates: &UpdateMenu,
) -> (Menu, HashMap<String, TrayAction>) {
    let menu = Menu::new();
    let mut actions = HashMap::new();

    let header_text = if snapshot.summary.attention_count > 0 {
        format!(
            "DeployDeck — {} active · {} need attention",
            snapshot.summary.active_deployments, snapshot.summary.attention_count
        )
    } else if snapshot.summary.total_pinned > 0 {
        format!(
            "DeployDeck — {} active · {}/{} pinned running",
            snapshot.summary.active_deployments,
            snapshot.summary.pinned_running,
            snapshot.summary.total_pinned
        )
    } else {
        format!(
            "DeployDeck — {} active deployments",
            snapshot.summary.active_deployments
        )
    };
    let _ = menu.append(&MenuItem::new(header_text, false, None));
    if let Some(version) = &updates.version {
        let _ = menu.append(&MenuItem::with_id(
            "ui:updates",
            format!("Update Available (v{version})…"),
            true,
            None,
        ));
    }
    let _ = menu.append(&PredefinedMenuItem::separator());

    if items.is_empty() {
        let _ = menu.append(&MenuItem::new(
            "No active deployments detected",
            false,
            None,
        ));
    } else {
        for dep in items {
            // Stable IDs ensure a delayed menu event never targets a different row.
            let key = format!("{}:{:?}:{:?}", dep.key, dep.pid, dep.started_at);
            let status = match dep.status {
                DeploymentStatus::Running => "",
                DeploymentStatus::Degraded => " · Degraded",
                DeploymentStatus::Crashed => " · Crashed",
                DeploymentStatus::Error => " · Error",
                DeploymentStatus::Stopped => " · Stopped",
            };
            let port = dep
                .primary_port
                .map(|p| format!("  :{p}"))
                .unwrap_or_default();
            let label = format!("{}{port}{status}", dep.name);

            let sub = Submenu::new(label, true);

            if let Some(url) = &dep.url {
                let id = format!("dep:{key}:open");
                let item = MenuItem::with_id(&id, "Open in Browser", true, None);
                let _ = sub.append(&item);
                actions.insert(id, TrayAction::OpenUrl(url.clone()));
            }

            let inspect_id = format!("dep:{key}:inspect");
            let _ = sub.append(&MenuItem::with_id(
                &inspect_id,
                "Inspect in DeployDeck",
                true,
                None,
            ));
            actions.insert(inspect_id, TrayAction::Inspect(dep.key.clone()));

            let _ = sub.append(&PredefinedMenuItem::separator());

            if dep.status == DeploymentStatus::Running || dep.status == DeploymentStatus::Degraded {
                let restart_id = format!("dep:{key}:restart");
                let _ = sub.append(&MenuItem::with_id(
                    &restart_id,
                    "Restart",
                    can_start(dep),
                    None,
                ));
                actions.insert(
                    restart_id,
                    TrayAction::Restart(dep.key.clone(), dep.pid, dep.started_at.clone()),
                );

                let stop_id = format!("dep:{key}:stop");
                let _ = sub.append(&MenuItem::with_id(&stop_id, "Stop", true, None));
                actions.insert(
                    stop_id,
                    TrayAction::Stop(dep.key.clone(), dep.pid, dep.started_at.clone()),
                );
            } else {
                let start_id = format!("dep:{key}:start");
                let can_start = can_start(dep);
                let _ = sub.append(&MenuItem::with_id(&start_id, "Start", can_start, None));
                actions.insert(
                    start_id,
                    TrayAction::Start(dep.key.clone(), dep.pid, dep.started_at.clone()),
                );
            }

            let _ = menu.append(&sub);
        }
    }

    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id(
        MENU_OPEN_WINDOW,
        "Open DeployDeck",
        true,
        None,
    ));
    let _ = menu.append(&MenuItem::with_id(
        MENU_REFRESH_NOW,
        "Refresh Now",
        true,
        None,
    ));
    let _ = menu.append(&MenuItem::with_id(
        MENU_RUN_HEALTH,
        "Run Health Checks",
        true,
        None,
    ));
    let _ = menu.append(&MenuItem::with_id(
        MENU_CHECK_UPDATES,
        "Check for Updates…",
        !updates.busy,
        None,
    ));
    let _ = menu.append(&CheckMenuItem::with_id(
        MENU_TOGGLE_LOGIN,
        "Launch at Login",
        true,
        snapshot.summary.launch_at_login,
        None,
    ));
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id(MENU_QUIT, "Quit DeployDeck", true, None));

    (menu, actions)
}

/// Generates a crisp 36x36 (@2x Retina 18pt) macOS menu bar template icon:
/// three clean stacked isometric/rounded deployment layers with a status dot.
fn build_template_icon() -> anyhow::Result<Icon> {
    let w: u32 = 36;
    let h: u32 = 36;
    let mut rgba = vec![0u8; (w * h * 4) as usize];

    let mut set_px = |x: i32, y: i32, alpha: u8| {
        if x >= 0 && x < w as i32 && y >= 0 && y < h as i32 {
            let idx = ((y as u32 * w + x as u32) * 4) as usize;
            let existing = rgba[idx + 3];
            let merged = existing.saturating_add(alpha);
            rgba[idx] = 0;
            rgba[idx + 1] = 0;
            rgba[idx + 2] = 0;
            rgba[idx + 3] = merged;
        }
    };

    // Draw 3 clean rounded horizontal bars (server deck / stack glyph)
    let bars = [(7, 12), (15, 20), (23, 28)];
    for (y0, y1) in bars {
        for y in y0..=y1 {
            for x in 5..=30 {
                // Round corners slightly
                let is_corner = (x == 5 || x == 30) && (y == y0 || y == y1);
                if is_corner {
                    continue;
                }
                // Punch out a tiny status indicator hole on the right side of each bar
                let is_hole = (y == y0 + 2 || y == y0 + 3) && (x == 25 || x == 26);
                if is_hole {
                    continue;
                }
                set_px(x, y, 255);
            }
        }
    }

    Ok(Icon::from_rgba(rgba, w, h)?)
}
