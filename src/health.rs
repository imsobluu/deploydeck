use crate::discovery::DiscoveryEngine;
use crate::models::{Deployment, DeploymentStatus, HealthCheckRecord};
use crate::notify;
use crate::storage::Storage;
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

const NON_HTTP_PORTS: &[u16] = &[22, 25, 53, 3306, 4222, 5432, 5672, 6379, 9092, 11211, 27017];

const TITLE_BYTE_LIMIT: usize = 16 * 1024;
const MAX_TITLE_PROBES: usize = 6;
const MAX_HEALTH_CHECKS: usize = 8;

#[derive(Default)]
struct CheckState {
    last_checked: Option<Instant>,
    last_ok: Option<bool>,
    consecutive_failures: u8,
}

#[derive(Clone)]
pub struct HealthEngine {
    client: Client,
    title_client: Client,
    storage: Arc<Storage>,
    states: Arc<Mutex<HashMap<String, CheckState>>>,
}

impl HealthEngine {
    pub fn new(storage: Arc<Storage>) -> anyhow::Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(4))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()?;
        let title_client = Client::builder()
            .timeout(Duration::from_millis(800))
            // Automatic probes must remain on the original local listener.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() <= 2
                    && attempt
                        .previous()
                        .first()
                        .is_some_and(|first| first.origin() == attempt.url().origin())
                {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()?;
        Ok(Self {
            client,
            title_client,
            storage,
            states: Arc::default(),
        })
    }

    /// Probes lightweight `GET /` HTML `<title>` tags for uncached local HTTP listeners.
    /// Returns the number of local listeners queried.
    pub async fn probe_http_titles(
        &self,
        deployments: &[Deployment],
        discovery: &DiscoveryEngine,
    ) -> usize {
        if !notify::http_title_probe_enabled(&self.storage) {
            return 0;
        }

        // Workers sharing a listener have separate process cache keys but
        // serve the same loopback URL. Fetch it once for the whole group.
        let mut candidates: HashMap<u16, Vec<u32>> = HashMap::new();
        for dep in deployments {
            if dep.is_system_noise || dep.status != DeploymentStatus::Running {
                continue;
            }
            let (Some(pid), Some(port)) = (dep.pid, dep.primary_port) else {
                continue;
            };
            if NON_HTTP_PORTS.contains(&port)
                || (candidates.len() >= MAX_TITLE_PROBES && !candidates.contains_key(&port))
            {
                continue;
            }
            if discovery.needs_http_title_probe(pid, port) {
                candidates.entry(port).or_default().push(pid);
            }
        }

        let mut tasks = JoinSet::new();
        for (port, pids) in candidates {
            let engine = self.clone();
            tasks.spawn(async move { (pids, port, engine.fetch_html_title(port).await) });
        }
        let mut probed = 0;
        while let Some(result) = tasks.join_next().await {
            if let Ok((pids, port, title)) = result {
                for pid in pids {
                    discovery.set_http_title(pid, port, title.clone());
                }
                probed += 1;
            }
        }
        probed
    }

    async fn fetch_html_title(&self, port: u16) -> Option<String> {
        let url = format!("http://127.0.0.1:{}/", port);
        let mut resp = self.title_client.get(&url).send().await.ok()?;
        if resp.status().is_redirection() {
            return None;
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !ct.contains("text/html") && !ct.contains("application/xhtml") {
            return None;
        }
        // Stop reading early even for large, chunked or endless responses.
        let mut prefix = Vec::new();
        const END: &[u8] = b"</title>";
        while let Some(chunk) = resp.chunk().await.ok()? {
            let search_start = prefix.len().saturating_sub(END.len() - 1);
            let take = chunk.len().min(TITLE_BYTE_LIMIT - prefix.len());
            prefix.extend_from_slice(&chunk[..take]);
            if prefix.len() == TITLE_BYTE_LIMIT
                || prefix[search_start..]
                    .windows(END.len())
                    .any(|w| w.eq_ignore_ascii_case(END))
            {
                break;
            }
        }
        extract_html_title(&String::from_utf8_lossy(&prefix))
    }

    /// Next automatic check, independent of the window's discovery cadence.
    pub fn next_check_delay(&self, deployments: &[Deployment]) -> Option<Duration> {
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        deployments
            .iter()
            .filter(|d| {
                matches!(
                    d.status,
                    DeploymentStatus::Running | DeploymentStatus::Degraded
                ) && d.auto_check
                    && d.health_url
                        .as_deref()
                        .is_some_and(|url| !url.trim().is_empty())
            })
            .map(|d| {
                let interval = Duration::from_secs(d.health_interval_secs.max(5));
                states
                    .get(&d.key)
                    .and_then(|s| s.last_checked)
                    .map(|last| interval.saturating_sub(last.elapsed()))
                    .unwrap_or_default()
            })
            .min()
    }

    pub async fn run_due_checks(&self, deployments: &[Deployment], force: bool) -> usize {
        let targets = {
            let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            if states.len() > 128 {
                let live: HashSet<_> = deployments.iter().map(|d| d.key.as_str()).collect();
                states.retain(|key, _| live.contains(key.as_str()));
            }
            deployments
                .iter()
                .filter_map(|dep| {
                    if !matches!(
                        dep.status,
                        DeploymentStatus::Running | DeploymentStatus::Degraded
                    ) {
                        return None;
                    }
                    let (url, strict) =
                        match dep.health_url.as_deref().filter(|u| !u.trim().is_empty()) {
                            Some(url) if force || dep.auto_check => (url, true),
                            None if force
                                && !dep.is_system_noise
                                && !dep
                                    .primary_port
                                    .is_some_and(|p| NON_HTTP_PORTS.contains(&p)) =>
                            {
                                (dep.url.as_deref()?, false)
                            }
                            _ => return None,
                        };
                    let due = force
                        || states
                            .get(&dep.key)
                            .and_then(|s| s.last_checked)
                            .is_none_or(|last| {
                                last.elapsed()
                                    >= Duration::from_secs(dep.health_interval_secs.max(5))
                            });
                    due.then_some((dep, url, strict))
                })
                .collect::<Vec<_>>()
        };

        // Keep a bounded number of requests in flight and refill as soon as
        // each one completes, even if another service is slow or offline.
        let mut checked = 0;
        let mut tasks = JoinSet::new();
        let mut targets = targets.into_iter();
        loop {
            while tasks.len() < MAX_HEALTH_CHECKS {
                let Some((dep, url, strict)) = targets.next() else {
                    break;
                };
                let engine = self.clone();
                let (key, name, pinned, url) = (
                    dep.key.clone(),
                    dep.name.clone(),
                    dep.pinned,
                    url.to_owned(),
                );
                tasks.spawn(async move {
                    engine
                        .check_one_with_opts(&key, &name, &url, Some(pinned), strict)
                        .await
                });
            }
            match tasks.join_next().await {
                Some(Ok(Ok(_))) => checked += 1,
                Some(Ok(Err(error))) => eprintln!("Failed to save health check: {error}"),
                Some(Err(error)) => eprintln!("Health check task failed: {error}"),
                None => break,
            }
        }
        checked
    }

    pub async fn check_one(
        &self,
        deployment_key: &str,
        deployment_name: &str,
        url: &str,
    ) -> anyhow::Result<HealthCheckRecord> {
        self.check_one_with_opts(deployment_key, deployment_name, url, None, true)
            .await
    }

    async fn check_one_with_opts(
        &self,
        deployment_key: &str,
        deployment_name: &str,
        url: &str,
        is_pinned: Option<bool>,
        strict_status: bool,
    ) -> anyhow::Result<HealthCheckRecord> {
        let start = Instant::now();
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(deployment_key.to_owned())
            .or_default()
            .last_checked = Some(start);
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
                    e.without_url().to_string()
                };
                (None, false, Some(msg))
            }
        };

        let engine = self.clone();
        let key = deployment_key.to_owned();
        let name = deployment_name.to_owned();
        tokio::task::spawn_blocking(move || {
            let record = engine.storage.record_health_check(
                &key,
                status_code,
                latency_ms,
                ok,
                error.as_deref(),
            )?;
            engine.handle_transition(&name, is_pinned, &record)?;
            Ok(record)
        })
        .await?
    }

    fn handle_transition(
        &self,
        name: &str,
        pinned: Option<bool>,
        record: &HealthCheckRecord,
    ) -> anyhow::Result<()> {
        let key = &record.deployment_key;
        let (previous, fail_streak) = {
            let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            let state = states.entry(key.clone()).or_default();
            state.consecutive_failures = if record.ok {
                0
            } else {
                state.consecutive_failures.saturating_add(1)
            };
            (state.last_ok.replace(record.ok), state.consecutive_failures)
        };

        let (event, subtitle, message) = match (previous, record.ok) {
            (Some(true), false) => (
                "health_degraded",
                "Health Check Failed",
                record.error.clone().unwrap_or_default(),
            ),
            (Some(false), true) => (
                "health_recovered",
                "Health Recovered",
                format!("Health check recovered ({}ms)", record.latency_ms),
            ),
            (_, false) if fail_streak == 2 => (
                "health_degraded",
                "Health Check Failing",
                record.error.clone().unwrap_or_default(),
            ),
            _ => return Ok(()),
        };
        if previous != Some(record.ok) {
            self.storage.record_event(key, name, event, &message)?;
        }
        let is_pinned = match (pinned, key.strip_prefix("reg:")) {
            (Some(value), _) => value,
            (None, Some(id)) => self
                .storage
                .get_registry(id)?
                .is_some_and(|entry| entry.pinned),
            _ => false,
        };
        notify::notify_transition(
            &self.storage,
            key,
            name,
            is_pinned,
            event,
            subtitle,
            &message,
        );
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Spawns a tiny hermetic HTTP/1.1 twin on 127.0.0.1:0 that replies with each
    /// `(status_line, content_type, body)` tuple in order.
    fn spawn_http_twin(responses: Vec<(&'static str, &'static str, &'static str)>) -> u16 {
        let messages = responses.into_iter().map(|(status, ct, body)| {
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }).collect();
        serve_raw_responses(messages)
    }

    fn serve_raw_responses(messages: Vec<String>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for message in messages {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(message.as_bytes());
            }
        });
        port
    }

    #[tokio::test]
    async fn title_probe_stops_at_the_end_tag_or_the_byte_limit() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let engine = HealthEngine::new(storage).unwrap();
        // Incomplete, chunked response with the end tag split across chunks.
        // Reading through EOF would fail, even though the title is complete.
        let mut split = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        for chunk in ["<title>Stream</Ti", "TLE>"] {
            split.push_str(&format!("{:x}\r\n{chunk}\r\n", chunk.len()));
        }
        let body = format!("{}<title>Too late</title>", " ".repeat(TITLE_BYTE_LIMIT));
        let too_late = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let port = serve_raw_responses(vec![split, too_late]);
        assert_eq!(
            engine.fetch_html_title(port).await.as_deref(),
            Some("Stream")
        );
        assert_eq!(engine.fetch_html_title(port).await, None);
    }

    #[tokio::test]
    async fn title_probe_never_follows_redirects_to_other_listeners() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let engine = HealthEngine::new(storage).unwrap();
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let location = format!("http://{}/", other.local_addr().unwrap());
        let port = serve_raw_responses(vec![format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
        )]);
        assert_eq!(engine.fetch_html_title(port).await, None);
        assert_eq!(
            other.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    fn deployment(url: &str, key: &str, auto: bool, status: &str) -> Deployment {
        serde_json::from_value(serde_json::json!({
            "key": key, "pinned": false, "name": "API", "group_name": "API",
            "notes": "", "tags": [], "source": "process", "status": status,
            "is_system_noise": false, "ports": [], "cpu_percent": 0, "memory_mb": 0,
            "process_chain": [], "health_url": url, "health_interval_secs": 60,
            "auto_check": auto, "log_paths": []
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn title_probe_is_shared_by_all_workers_on_a_port() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let engine = HealthEngine::new(Arc::clone(&storage)).unwrap();
        let discovery = DiscoveryEngine::new(storage);
        let port = spawn_http_twin(vec![("200 OK", "text/html", "<title>API</title>")]);
        let url = format!("http://127.0.0.1:{port}/");
        let workers: Vec<_> = (1..=100)
            .map(|pid| {
                let mut dep = deployment(&url, &format!("worker-{pid}"), false, "running");
                dep.pid = Some(pid);
                dep.primary_port = Some(port);
                dep
            })
            .collect();
        assert_eq!(engine.probe_http_titles(&workers, &discovery).await, 1);
        assert!((1..=100).all(|pid| !discovery.needs_http_title_probe(pid, port)));
        assert_eq!(engine.probe_http_titles(&workers, &discovery).await, 0);
    }

    #[tokio::test]
    async fn concurrent_checks_respect_intervals_and_selection() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let engine = HealthEngine::new(Arc::clone(&storage)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/health", listener.local_addr().unwrap());
        // Neither service replies until both requests have arrived.
        let server = std::thread::spawn(move || {
            let mut clients = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0; 1024];
                assert!(stream.read(&mut buf).unwrap() > 0);
                clients.push(stream);
            }
            for mut stream in clients {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
        });
        let deployments = [
            deployment(&url, "one", true, "running"),
            deployment(&url, "two", true, "degraded"),
            deployment(&url, "three", false, "running"),
            deployment(&url, "four", true, "stopped"),
            deployment(&url, "five", true, "error"),
        ];
        assert_eq!(engine.next_check_delay(&deployments[2..]), None);
        assert_eq!(engine.next_check_delay(&deployments), Some(Duration::ZERO));
        let count = tokio::time::timeout(
            Duration::from_secs(3),
            engine.run_due_checks(&deployments, false),
        )
        .await
        .unwrap();
        server.join().unwrap();
        assert_eq!(count, 2);
        let wait = engine.next_check_delay(&deployments).unwrap();
        assert!(
            wait > Duration::ZERO
                && wait <= Duration::from_secs(deployments[0].health_interval_secs.max(5))
        );
        assert_eq!(engine.run_due_checks(&deployments, false).await, 0);
        let recent = storage
            .recent_health_by_key(["one", "two", "three", "four"], 1)
            .unwrap();
        assert_eq!(recent.len(), 2);
        assert!(recent["one"][0].ok && recent["two"][0].ok);
    }

    #[test]
    fn extract_html_title_decodes_entities_collapses_space_and_caps_length() {
        let html = "<html><head><TITLE lang=\"en\">  Hello &amp; Welcome &#39;Dev&#39;\n</title></head></html>";
        assert_eq!(
            extract_html_title(html).as_deref(),
            Some("Hello & Welcome 'Dev'")
        );
        assert_eq!(extract_html_title("<title>   </title>"), None);

        let long = format!("<title>{}</title>", "a".repeat(100));
        let capped = extract_html_title(&long).unwrap();
        assert_eq!(capped.chars().count(), 80);
        assert!(capped.ends_with('…'));
    }

    #[tokio::test]
    async fn health_check_tracks_degradation_recovery_and_adhoc_404() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        // Disable desktop notifications during unit tests
        storage
            .set_bool_setting(notify::SETTING_NOTIFICATIONS_ENABLED, false)
            .unwrap();
        let engine = HealthEngine::new(Arc::clone(&storage)).unwrap();

        let port = spawn_http_twin(vec![
            ("200 OK", "text/plain", "ok"),
            ("503 Service Unavailable", "text/plain", "down"),
            ("200 OK", "text/plain", "ok"),
            ("404 Not Found", "application/json", "{}"),
            ("500 Internal Server Error", "application/json", "{}"),
        ]);
        let url = format!("http://127.0.0.1:{}/health", port);

        // 1. Strict health URL: 200 -> 503 -> 200 records degraded + recovered transitions
        let r1 = engine.check_one("reg:api", "API", &url).await.unwrap();
        assert!(r1.ok);
        assert_eq!(r1.status_code, Some(200));

        let r2 = engine.check_one("reg:api", "API", &url).await.unwrap();
        assert!(!r2.ok);
        assert_eq!(r2.status_code, Some(503));

        let r3 = engine.check_one("reg:api", "API", &url).await.unwrap();
        assert!(r3.ok);
        assert_eq!(r3.status_code, Some(200));

        let events = storage.list_events(10).unwrap();
        let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(types, vec!["health_recovered", "health_degraded"]);

        // 2. Non-strict ad-hoc root probe: 404 is treated as alive, 500 is degraded
        let adhoc_404 = engine
            .check_one_with_opts("proc:adhoc", "API", &url, Some(false), false)
            .await
            .unwrap();
        assert!(adhoc_404.ok);
        assert_eq!(adhoc_404.status_code, Some(404));

        let adhoc_500 = engine
            .check_one_with_opts("proc:adhoc", "API", &url, Some(false), false)
            .await
            .unwrap();
        assert!(!adhoc_500.ok);
        assert_eq!(adhoc_500.status_code, Some(500));
    }

    #[tokio::test]
    async fn fetch_html_title_reads_html_and_skips_json() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let engine = HealthEngine::new(storage).unwrap();

        let port = spawn_http_twin(vec![
            (
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><title>DeployDeck &amp; Friends</title>",
            ),
            ("200 OK", "application/json", r#"{"ok":true}"#),
        ]);

        assert_eq!(
            engine.fetch_html_title(port).await.as_deref(),
            Some("DeployDeck & Friends")
        );
        assert_eq!(engine.fetch_html_title(port).await, None);
    }
}
