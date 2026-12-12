use crate::models::DashboardSnapshot;
use serde::Serialize;

fn script(name: &str, data: &impl Serialize) -> anyhow::Result<String> {
    let mut js = format!("window.__deploydeck{name}?.(").into_bytes();
    serde_json::to_writer(&mut js, data)?;
    js.push(b')');
    Ok(String::from_utf8(js)?)
}

pub fn snapshot(data: &DashboardSnapshot) -> anyhow::Result<String> {
    script("Snapshot", data)
}
