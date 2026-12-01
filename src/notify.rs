use crate::storage::Storage;
use std::collections::HashMap;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const SETTING_NOTIFICATIONS_ENABLED: &str = "notifications_enabled";
pub const SETTING_NOTIFICATIONS_PINNED_ONLY: &str = "notifications_pinned_only";
pub const SETTING_HTTP_TITLE_PROBE_ENABLED: &str = "http_title_probe_enabled";

static COOLDOWN_MAP: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn cooldowns() -> &'static Mutex<HashMap<String, Instant>> {
    COOLDOWN_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn notifications_enabled(storage: &Storage) -> bool {
    storage.get_bool_setting(SETTING_NOTIFICATIONS_ENABLED, true)
}

pub fn notifications_pinned_only(storage: &Storage) -> bool {
    storage.get_bool_setting(SETTING_NOTIFICATIONS_PINNED_ONLY, true)
}

pub fn http_title_probe_enabled(storage: &Storage) -> bool {
    storage.get_bool_setting(SETTING_HTTP_TITLE_PROBE_ENABLED, true)
}

/// Sends a native macOS Notification Center banner if notifications are enabled
/// and the `(deployment_key, event_kind)` pair is not within its debounce cooldown.
pub fn notify_transition(
    storage: &Storage,
    deployment_key: &str,
    deployment_name: &str,
    is_pinned: bool,
    event_kind: &str,
    subtitle: &str,
    body: &str,
) {
    if !notifications_enabled(storage) {
        return;
    }
    if notifications_pinned_only(storage) && !is_pinned {
        return;
    }

    let dedup_key = format!("{}:{}", deployment_key, event_kind);
    {
        let mut map = cooldowns().lock().unwrap();
        if let Some(last) = map.get(&dedup_key) {
            if last.elapsed() < Duration::from_secs(60) {
                return;
            }
        }
        map.insert(dedup_key, Instant::now());
    }

    send_macos_notification(
        &format!("DeployDeck — {}", deployment_name),
        subtitle,
        body,
    );
}

#[cfg(target_os = "macos")]
pub fn send_macos_notification(title: &str, subtitle: &str, body: &str) {
    let script = format!(
        "display notification \"{}\" with title \"{}\" subtitle \"{}\"",
        escape_applescript(body),
        escape_applescript(title),
        escape_applescript(subtitle),
    );
    // Fire-and-forget on a detached OS thread so callers never block
    std::thread::spawn(move || {
        let _ = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output();
    });
}

#[cfg(not(target_os = "macos"))]
pub fn send_macos_notification(_title: &str, _subtitle: &str, _body: &str) {}

fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
}
