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

fn should_notify(
    enabled: bool,
    pinned_only: bool,
    is_pinned: bool,
    last_sent: Option<Instant>,
    now: Instant,
) -> bool {
    enabled
        && (!pinned_only || is_pinned)
        && last_sent.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(60))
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
    let enabled = notifications_enabled(storage);
    let pinned_only = enabled && notifications_pinned_only(storage);
    if !enabled || (pinned_only && !is_pinned) {
        return;
    }
    let dedup_key = format!("{}:{}", deployment_key, event_kind);
    {
        let mut map = cooldowns().lock().unwrap();
        let now = Instant::now();
        if !should_notify(
            enabled,
            pinned_only,
            is_pinned,
            map.get(&dedup_key).copied(),
            now,
        ) {
            return;
        }
        if map.len() >= 128 {
            map.retain(|_, sent| now.duration_since(*sent) < Duration::from_secs(60));
        }
        map.insert(dedup_key, now);
    }

    send_macos_notification(&format!("DeployDeck — {}", deployment_name), subtitle, body);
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
        .replace(|c: char| c.is_ascii_control(), " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_applescript_quotes_and_backslashes() {
        assert_eq!(
            escape_applescript(r#"path\with \"quotes"\"#),
            r#"path\\with \\\"quotes\"\\"#,
        );
    }

    #[test]
    fn replaces_every_ascii_control_character_with_a_space() {
        let controls: String = (0..=31).chain([127]).map(char::from).collect();
        assert_eq!(escape_applescript(&controls), " ".repeat(33));
    }

    #[test]
    fn preserves_unicode_and_printable_text_around_controls() {
        assert_eq!(escape_applescript("café\0\tready\r\n✓"), "café  ready  ✓");
        assert_eq!(escape_applescript(""), "");
    }

    #[test]
    fn checks_enabled_and_pinned_preferences() {
        let now = Instant::now();
        for (enabled, pinned_only, is_pinned, expected) in [
            (false, false, false, false),
            (false, false, true, false),
            (false, true, false, false),
            (false, true, true, false),
            (true, false, false, true),
            (true, false, true, true),
            (true, true, false, false),
            (true, true, true, true),
        ] {
            assert_eq!(
                should_notify(enabled, pinned_only, is_pinned, None, now),
                expected,
                "enabled={enabled}, pinned_only={pinned_only}, is_pinned={is_pinned}",
            );
        }
    }

    #[test]
    fn allows_repeat_notifications_at_the_cooldown_boundary() {
        let last = Instant::now();
        for (elapsed_ms, expected) in [(0, false), (59_999, false), (60_000, true), (60_001, true)]
        {
            assert_eq!(
                should_notify(
                    true,
                    true,
                    true,
                    Some(last),
                    last + Duration::from_millis(elapsed_ms)
                ),
                expected,
                "elapsed_ms={elapsed_ms}",
            );
        }
    }
}
