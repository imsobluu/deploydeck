use crate::models::{Deployment, DeploymentStatus, HealthCheckRecord};
use crate::storage::Storage;
use reqwest::Client;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct HealthEngine {
    client: Client,
    storage: Arc<Storage>,
    last_checked: Mutex<HashMap<String, Instant>>,
    last_state: Mutex<HashMap<String, bool>>,
}

impl HealthEngine {
    pub fn new(storage: Arc<Storage>) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(4))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .expect("failed to build reqwest client");
        Self {
            client,
            storage,
            last_checked: Mutex::new(HashMap::new()),
            last_state: Mutex::new(HashMap::new()),
        }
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
                if dep.status == DeploymentStatus::Stopped || dep.status == DeploymentStatus::Crashed {
                    continue;
                }
                let url = if let Some(hu) = dep.health_url.as_ref().filter(|u| !u.trim().is_empty()) {
                    if !force && !dep.auto_check {
                        continue;
                    }
                    hu.clone()
                } else if force {
                    match &dep.url {
                        Some(u) if !dep.is_system_noise => u.clone(),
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
                    targets.push((dep.key.clone(), dep.name.clone(), url));
                }
            }
        }

        let mut checked = 0;
        for (key, name, url) in targets {
            let _ = self.check_one(&key, &name, &url).await;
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
                let is_ok = (200..400).contains(&code);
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

        // Record health transition events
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
            }
            (Some(false), true) => {
                let _ = self.storage.record_event(
                    deployment_key,
                    deployment_name,
                    "health_recovered",
                    &format!("Health check recovered ({}ms)", latency_ms),
                );
            }
            _ => {}
        }

        Ok(record)
    }
}
