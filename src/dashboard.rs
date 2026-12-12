//! Compact updates for a webview already displaying a dashboard.
use crate::models::{DashboardSnapshot, Deployment, DeploymentEvent, SystemSummary};
use serde::Serialize;

#[derive(Serialize)]
struct Patch<'a> {
    base: u64,
    summary: &'a SystemSummary,
    metrics: Vec<(usize, f32, f64, Option<u64>)>,
    rows: Vec<(usize, &'a Deployment)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    events: Option<&'a [DeploymentEvent]>,
}

fn script(name: &str, data: &impl Serialize) -> anyhow::Result<String> {
    let mut js = format!("window.__deploydeck{name}?.(").into_bytes();
    serde_json::to_writer(&mut js, data)?;
    js.push(b')');
    Ok(String::from_utf8(js)?)
}

pub fn snapshot(data: &DashboardSnapshot) -> anyhow::Result<String> {
    script("Snapshot", data)
}

pub fn update(
    previous: &DashboardSnapshot,
    next: &mut DashboardSnapshot,
) -> anyhow::Result<String> {
    let old = &previous.deployments;
    let new = &mut next.deployments;
    // Index-based patches are valid only across the same ordered list. A full
    // snapshot also recovers an empty webview during the first discovery.
    if previous.summary.revision == 0
        || old.len() != new.len()
        || old.iter().zip(&*new).any(|(a, b)| a.key != b.key)
    {
        return snapshot(next);
    }
    let mut patch = Patch {
        base: previous.summary.revision,
        summary: &next.summary,
        rows: Vec::new(),
        metrics: Vec::new(),
        events: (previous.events != next.events).then_some(&next.events),
    };
    for (index, (before, after)) in old.iter().zip(new).enumerate() {
        // Compare all other fields, including future model additions, without
        // allocating copies of command lines, Git state or health history.
        let current = (after.cpu_percent, after.memory_mb, after.uptime_secs);
        let prior = (before.cpu_percent, before.memory_mb, before.uptime_secs);
        (after.cpu_percent, after.memory_mb, after.uptime_secs) = prior;
        let details_changed = before != after;
        (after.cpu_percent, after.memory_mb, after.uptime_secs) = current;
        if details_changed {
            patch.rows.push((index, after));
        } else if current != prior {
            patch.metrics.push((index, current.0, current.1, current.2));
        }
    }
    script("Patch", &patch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn fixture(n: usize) -> DashboardSnapshot {
        let mut snapshot = DashboardSnapshot::default();
        snapshot.summary.revision = 1;
        for i in 0..n {
            let key = format!("reg:{i}");
            let checks = (0..30)
                .map(|id| {
                    json!({
                        "id":id,"deployment_key":key,"checked_at":"2026-01-01T12:00:00Z",
                        "status_code":200,"latency_ms":9,"ok":true
                    })
                })
                .collect::<Vec<_>>();
            snapshot.deployments.push(serde_json::from_value(json!({
                "key":key, "pid":i+100, "name":"API", "source":"process","status":"running",
                "pinned":true, "group_name":"API", "notes":"", "tags":[], "is_system_noise":false,
                "ports":[], "log_paths":[], "process_chain":[], "memory_mb":12, "cpu_percent":0,
                "health_interval_secs":30, "auto_check":true, "health":{"url":"http://localhost/","recent":checks}
            })).unwrap());
        }
        snapshot
    }

    #[test]
    fn metrics_patches_preserve_state_and_replace_changed_details() {
        let before = fixture(3);
        let mut next = before.clone();
        next.summary.revision += 1;
        next.deployments[0].cpu_percent = 3.5;
        next.deployments[1].pid = Some(42);
        next.deployments[1].uptime_secs = Some(4);
        let original = serde_json::to_vec(&next).unwrap();
        let js = update(&before, &mut next).unwrap();
        assert_eq!(serde_json::to_vec(&next).unwrap(), original);
        let patch: Value = serde_json::from_str(
            js.strip_prefix("window.__deploydeckPatch?.(")
                .unwrap()
                .strip_suffix(')')
                .unwrap(),
        )
        .unwrap();
        assert_eq!(patch["base"], 1);
        assert_eq!(patch["summary"]["revision"], 2);
        assert_eq!(patch["metrics"], json!([[0, 3.5, 12.0, null]]));
        assert_eq!(patch["rows"], json!([[1, next.deployments[1]]]));
        assert!(patch.get("events").is_none());
        next.deployments.reverse();
        assert_eq!(
            update(&before, &mut next).unwrap(),
            script("Snapshot", &next).unwrap()
        );
        assert!(update(&DashboardSnapshot::default(), &mut next)
            .unwrap()
            .contains("deploydeckSnapshot"));
    }

    #[test]
    fn repeated_metrics_omit_unchanged_health_histories() {
        let before = fixture(200);
        let mut next = before.clone();
        next.summary.revision += 1;
        for (i, dep) in next.deployments.iter_mut().enumerate() {
            dep.cpu_percent = (i % 20) as f32 / 10.;
            dep.uptime_secs = Some(3600);
        }
        let full = script("Snapshot", &next).unwrap().len();
        let delta = update(&before, &mut next).unwrap().len();
        println!(
            "Dashboard bytes for 200 services with 30 checks each: full {full}, patch {delta}"
        );
        assert!(delta * 100 < full);
    }
}
