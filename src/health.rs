use crate::discovery::DiscoveryEngine;
use crate::models::{Deployment, DeploymentStatus, HealthCheckRecord};
use crate::notify;
use crate::storage::Storage;
use reqwest::Client;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NON_HTTP_PORTS: &[u16] = &[22, 25, 53, 3306, 4222, 5432, 5672, 6379, 9092, 11211, 27017];

pub struct HealthEngine {
    client: Client,
    title_client: Client,
    storage: Arc<Storage>,
    last_checked: Mutex<HashMap<String, Instant>>,
    last_state: Mutex<HashMap<String, bool>>,
    consecutive_failures: Mutex<HashMap<String, u32>>,
}

impl HealthEngine {
    pub fn new(storage: Arc<Storage>) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(4))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .expect("failed to build reqwest client");
        let title_client = Client::builder()
            .timeout(Duration::from_millis(800))
            .redirect(reqwest::redirect::Policy::limited(2))
            .build()
            .expect("failed to build title reqwest client");
        Self {
            client,
            title_client,
            storage,
            last_checked: Mutex::new(HashMap::new()),
            last_state: Mutex::new(HashMap::new()),
            consecutive_failures: Mutex::new(HashMap::new()),
        }
    }

    /// Probes lightweight `GET /` HTML `<title>` tags for uncached local HTTP listeners.
    /// Returns the number of newly probed services.
    pub async fn probe_http_titles(
        &self,
        deployments: &[Deployment],
        discovery: &DiscoveryEngine,
    ) -> usize {
        if !notify::http_title_probe_enabled(&self.storage) {
            return 0;
        }

        let mut candidates: Vec<(u32, u16)> = Vec::new();
        for dep in deployments {
            if dep.is_system_noise || dep.status != DeploymentStatus::Running {
                continue;
            }
            let (Some(pid), Some(port)) = (dep.pid, dep.primary_port) else {
                continue;
            };
            if NON_HTTP_PORTS.contains(&port) {
                continue;
            }
            if discovery.needs_http_title_probe(pid, port) {
                candidates.push((pid, port));
                if candidates.len() >= 6 {
                    // Cap per-tick probes so background polling stays light
                    break;
                }
            }
        }

        let mut probed = 0;
        for (pid, port) in candidates {
            let title = self.fetch_html_title(port).await;
            discovery.set_http_title(pid, port, title);
            probed += 1;
        }
        probed
    }

    async fn fetch_html_title(&self, port: u16) -> Option<String> {
        let url = format!("http://127.0.0.1:{}/", port);
        let resp = self.title_client.get(&url).send().await.ok()?;
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !ct.contains("text/html") && !ct.contains("application/xhtml") {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        let slice = if bytes.len() > 16_384 {
            &bytes[..16_384]
        } else {
            &bytes[..]
        };
        let html = String::from_utf8_lossy(slice);
        extract_html_title(&html)
    }

    pub async fn run_due_checks(&self, deployments: &[Deployment], force: bool) -> usize {
        let mut targets = Vec::new();
        let registry = self.storage.list_registry().unwrap_or_default();
        let intervals: HashMap<String, u64> = registry
            .into_iter()
            .map(|r| (format!("reg:{}", r.id), r.health_interval_secs))
            .collect();

        {
            let map = self.last_checked.lock().unwrap();
            for dep in deployments {
                if dep.status == DeploymentStatus::Stopped
                    || dep.status == DeploymentStatus::Crashed
                {
                    continue;
                }
                let (url, strict) =
                    if let Some(hu) = dep.health_url.as_ref().filter(|u| !u.trim().is_empty()) {
                        if !force && !dep.auto_check {
                            continue;
                        }
                        (hu.clone(), true)
                    } else if force {
                        match &dep.url {
                            Some(u) if !dep.is_system_noise => (u.clone(), false),
                            _ => continue,
                        }
                    } else {
                        continue;
                    };

                let interval = intervals.get(&dep.key).copied().unwrap_or(30);
                let due = force
                    || map
                        .get(&dep.key)
                        .map(|t| t.elapsed() >= Duration::from_secs(interval))
                        .unwrap_or(true);

                if due {
                    targets.push((dep.key.clone(), dep.name.clone(), dep.pinned, url, strict));
                }
            }
        }

        let mut checked = 0;
        for (key, name, pinned, url, strict) in targets {
            let _ = self
                .check_one_with_opts(&key, &name, &url, pinned, strict)
                .await;
            checked += 1;
        }
        checked
    }

    pub async fn check_one(
        &self,
        deployment_key: &str,
        deployment_name: &str,
        url: &str,
    ) -> anyhow::Result<HealthCheckRecord> {
        let is_pinned = deployment_key.starts_with("reg:");
        self.check_one_with_opts(deployment_key, deployment_name, url, is_pinned, true)
            .await
    }

    async fn check_one_with_opts(
        &self,
        deployment_key: &str,
        deployment_name: &str,
        url: &str,
        is_pinned: bool,
        strict_status: bool,
    ) -> anyhow::Result<HealthCheckRecord> {
        {
            let mut map = self.last_checked.lock().unwrap();
            map.insert(deployment_key.to_string(), Instant::now());
        }

        let start = Instant::now();
        let resp = self.client.get(url).send().await;
        let latency_ms = start.elapsed().as_millis() as u64;

        let (status_code, ok, error) = match resp {
            Ok(r) => {
                let code = r.status().as_u16();
                // For explicitly configured health URLs, require 2xx/3xx.
                // For ad-hoc root probes on unpinned API servers, any non-5xx HTTP response proves the server is alive.
                let is_ok = if strict_status {
                    (200..400).contains(&code)
                } else {
                    (100..500).contains(&code)
                };
                let err = if is_ok {
                    None
                } else {
                    Some(format!("HTTP {}", code))
                };
                (Some(code), is_ok, err)
            }
            Err(e) => {
                let msg = if e.is_timeout() {
                    "Request timed out".to_string()
                } else if e.is_connect() {
                    "Connection refused".to_string()
                } else {
                    e.to_string()
                };
                (None, false, Some(msg))
            }
        };

        let record = self.storage.record_health_check(
            deployment_key,
            status_code,
            latency_ms,
            ok,
            error.as_deref(),
        )?;

        let fail_streak = {
            let mut streaks = self.consecutive_failures.lock().unwrap();
            if ok {
                streaks.insert(deployment_key.to_string(), 0);
                0
            } else {
                let entry = streaks.entry(deployment_key.to_string()).or_insert(0);
                *entry += 1;
                *entry
            }
        };

        // Record health transition events & send native macOS notifications
        let prev = {
            let mut st = self.last_state.lock().unwrap();
            st.insert(deployment_key.to_string(), ok)
        };
        match (prev, ok) {
            (Some(true), false) => {
                let msg = error
                    .clone()
                    .unwrap_or_else(|| format!("Health check failed on {}", url));
                let _ = self.storage.record_event(
                    deployment_key,
                    deployment_name,
                    "health_degraded",
                    &msg,
                );
                if fail_streak >= 1 {
                    notify::notify_transition(
                        &self.storage,
                        deployment_key,
                        deployment_name,
                        is_pinned,
                        "health_degraded",
                        "Health Check Failed",
                        &msg,
                    );
                }
            }
            (Some(false), true) => {
                let msg = format!("Health check recovered ({}ms)", latency_ms);
                let _ = self.storage.record_event(
                    deployment_key,
                    deployment_name,
                    "health_recovered",
                    &msg,
                );
                notify::notify_transition(
                    &self.storage,
                    deployment_key,
                    deployment_name,
                    is_pinned,
                    "health_recovered",
                    "Health Recovered",
                    &msg,
                );
            }
            _ => {
                if !ok && fail_streak == 2 {
                    let msg = error
                        .clone()
                        .unwrap_or_else(|| format!("Health check failing on {}", url));
                    notify::notify_transition(
                        &self.storage,
                        deployment_key,
                        deployment_name,
                        is_pinned,
                        "health_degraded",
                        "Health Check Failing",
                        &msg,
                    );
                }
            }
        }

        Ok(record)
    }
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start_tag = lower.find("<title")?;
    let after_open = lower[start_tag..].find('>')? + start_tag + 1;
    let end_tag = lower[after_open..].find("</title>")? + after_open;
    let raw = &html[after_open..end_tag];

    let decoded = raw
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ");

    let cleaned: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped: String = if trimmed.chars().count() > 80 {
        let mut s: String = trimmed.chars().take(79).collect();
        s.push('…');
        s
    } else {
        trimmed.to_string()
    };
    Some(capped)
}
