use crate::models::{DashboardSnapshot, Deployment, DeploymentStatus};
use muda::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use std::collections::HashMap;
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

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
    Start(String),
    Stop(String),
    Restart(String),
}

pub struct TrayController {
    tray: TrayIcon,
    last_signature: String,
    action_map: HashMap<String, TrayAction>,
}

impl TrayController {
    pub fn new(initial: &DashboardSnapshot) -> anyhow::Result<Self> {
        let icon = build_template_icon()?;
        let (menu, action_map, sig) = build_menu(initial);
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
            last_signature: sig,
            action_map,
        })
    }

    pub fn update(&mut self, snapshot: &DashboardSnapshot) {
        let title = format_tray_title(snapshot);
        self.tray.set_title(Some(&title));

        let sig = compute_menu_signature(snapshot);
        if sig != self.last_signature {
            let (menu, action_map, new_sig) = build_menu(snapshot);
            self.tray.set_menu(Some(Box::new(menu)));
            self.action_map = action_map;
            self.last_signature = new_sig;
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

fn compute_menu_signature(snapshot: &DashboardSnapshot) -> String {
    let mut s = format!(
        "{}|{}|{}|{}|",
        snapshot.summary.active_deployments,
        snapshot.summary.total_pinned,
        snapshot.summary.attention_count,
        snapshot.summary.launch_at_login
    );
    for d in select_tray_deployments(snapshot) {
        s.push_str(&format!(
            "{}:{}:{:?}:{:?};",
            d.key, d.name, d.status, d.primary_port
        ));
    }
    s
}

fn select_tray_deployments(snapshot: &DashboardSnapshot) -> Vec<&Deployment> {
    let mut list: Vec<&Deployment> = snapshot
        .deployments
        .iter()
        .filter(|d| {
            !d.is_system_noise
                && (d.pinned
                    || d.status == DeploymentStatus::Running
                    || d.status == DeploymentStatus::Crashed
                    || d.status == DeploymentStatus::Degraded)
        })
        .collect();
    // Deduplicate excessive worker replicas of the same group in the compact menu (keep up to 2 per group unless pinned)
    let mut group_counts: HashMap<&str, usize> = HashMap::new();
    list.retain(|d| {
        if d.pinned
            || d.status == DeploymentStatus::Crashed
            || d.status == DeploymentStatus::Degraded
        {
            return true;
        }
        let c = group_counts.entry(d.group_name.as_str()).or_insert(0);
        *c += 1;
        *c <= 2
    });
    list.truncate(14);
    list
}

fn build_menu(snapshot: &DashboardSnapshot) -> (Menu, HashMap<String, TrayAction>, String) {
    let menu = Menu::new();
    let mut actions = HashMap::new();
    let sig = compute_menu_signature(snapshot);

    let header_text = if snapshot.summary.attention_count > 0 {
        format!(
            "DeployDeck — {} active · {} need attention",
            snapshot.summary.active_deployments, snapshot.summary.attention_count
        )
    } else if snapshot.summary.total_pinned > 0 {
        format!(
            "DeployDeck — {} active · {}/{} pinned up",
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
    let _ = menu.append(&PredefinedMenuItem::separator());

    let items = select_tray_deployments(snapshot);
    if items.is_empty() {
        let _ = menu.append(&MenuItem::new(
            "No active deployments detected",
            false,
            None,
        ));
    } else {
        for (idx, dep) in items.iter().enumerate() {
            let dot = match dep.status {
                DeploymentStatus::Running => "●",
                DeploymentStatus::Degraded => "▲",
                DeploymentStatus::Crashed | DeploymentStatus::Error => "✕",
                DeploymentStatus::Stopped => "○",
            };
            let port_suffix = dep
                .primary_port
                .map(|p| format!("  :{}", p))
                .unwrap_or_default();
            let pin_prefix = if dep.pinned { "★ " } else { "" };
            let label = format!("{} {}{}{}", dot, pin_prefix, dep.name, port_suffix);

            let sub = Submenu::new(label, true);

            if let Some(url) = &dep.url {
                let id = format!("dep:{}:open", idx);
                let item = MenuItem::with_id(&id, format!("Open {}", url), true, None);
                let _ = sub.append(&item);
                actions.insert(id, TrayAction::OpenUrl(url.clone()));
            }

            let inspect_id = format!("dep:{}:inspect", idx);
            let _ = sub.append(&MenuItem::with_id(
                &inspect_id,
                "Inspect in DeployDeck",
                true,
                None,
            ));
            actions.insert(inspect_id, TrayAction::Inspect(dep.key.clone()));

            let _ = sub.append(&PredefinedMenuItem::separator());

            if dep.status == DeploymentStatus::Running || dep.status == DeploymentStatus::Degraded {
                let restart_id = format!("dep:{}:restart", idx);
                let _ = sub.append(&MenuItem::with_id(&restart_id, "Restart", true, None));
                actions.insert(restart_id, TrayAction::Restart(dep.key.clone()));

                let stop_id = format!("dep:{}:stop", idx);
                let _ = sub.append(&MenuItem::with_id(&stop_id, "Stop", true, None));
                actions.insert(stop_id, TrayAction::Stop(dep.key.clone()));
            } else {
                let start_id = format!("dep:{}:start", idx);
                let can_start = dep.start_cmd.is_some() || dep.service_ref.is_some();
                let _ = sub.append(&MenuItem::with_id(&start_id, "Start", can_start, None));
                actions.insert(start_id, TrayAction::Start(dep.key.clone()));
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
    let _ = menu.append(&CheckMenuItem::with_id(
        MENU_TOGGLE_LOGIN,
        "Launch at Login",
        true,
        snapshot.summary.launch_at_login,
        None,
    ));
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id(MENU_QUIT, "Quit DeployDeck", true, None));

    (menu, actions, sig)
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
