use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentSource {
    Process,
    Docker,
    Brew,
    Launchd,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentStatus {
    Running,
    Stopped,
    Crashed,
    Degraded,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PortBinding {
    pub port: u16,
    pub bind_addr: String,
    pub protocol: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GitInfo {
    pub repo_name: String,
    pub root_path: String,
    pub branch: String,
    pub commit: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AncestorProcess {
    pub pid: u32,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthCheckRecord {
    pub id: i64,
    pub deployment_key: String,
    pub checked_at: String,
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthSummary {
    pub url: String,
    pub last_ok: Option<bool>,
    pub last_status_code: Option<u16>,
    pub last_latency_ms: Option<u64>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub uptime_pct: Option<f64>,
    pub recent: Arc<[HealthCheckRecord]>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeploymentEvent {
    pub id: i64,
    pub deployment_key: String,
    pub deployment_name: String,
    pub event_type: String,
    pub message: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub id: String,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub source: DeploymentSource,
    pub match_port: Option<u16>,
    pub match_cmd: Option<String>,
    pub match_cwd: Option<String>,
    pub service_ref: Option<String>,
    pub start_cmd: Option<String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub health_url: Option<String>,
    pub health_interval_secs: u64,
    pub auto_check: bool,
    pub pinned: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertRegistryRequest {
    pub id: Option<String>,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub source: DeploymentSource,
    pub match_port: Option<u16>,
    pub match_cmd: Option<String>,
    pub match_cwd: Option<String>,
    pub service_ref: Option<String>,
    pub start_cmd: Option<String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub health_url: Option<String>,
    pub health_interval_secs: Option<u64>,
    pub auto_check: Option<bool>,
    pub pinned: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Deployment {
    /// Stable key used for selection, health history, and event tracking.
    pub key: String,
    /// Optional ID if linked to a saved registry entry.
    pub registry_id: Option<String>,
    pub pinned: bool,
    pub name: String,
    pub group_name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub source: DeploymentSource,
    pub status: DeploymentStatus,
    pub is_system_noise: bool,

    // Runtime process / container / service info
    pub pid: Option<u32>,
    pub ppid: Option<u32>,
    pub ports: Vec<PortBinding>,
    pub primary_port: Option<u16>,
    pub url: Option<String>,
    pub command: Option<String>,
    pub start_cmd: Option<String>,
    pub binary_name: Option<String>,
    pub cwd: Option<String>,
    pub service_ref: Option<String>,
    pub cpu_percent: f32,
    pub memory_mb: f64,
    pub started_at: Option<String>,
    pub uptime_secs: Option<u64>,

    // Enriched metadata
    pub framework: Option<String>,
    pub http_title: Option<String>,
    pub launcher: Option<String>,
    pub process_chain: Vec<AncestorProcess>,
    pub git: Option<GitInfo>,
    pub health: Option<HealthSummary>,
    pub health_url: Option<String>,
    pub health_interval_secs: u64,
    pub auto_check: bool,
    pub log_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SystemSummary {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub limit_managed_logs: bool,
    pub active_deployments: usize,
    pub total_pinned: usize,
    pub pinned_running: usize,
    pub attention_count: usize,
    pub total_memory_mb: f64,
    pub total_cpu_percent: f32,
    pub docker_available: bool,
    pub launch_at_login: bool,
    pub notifications_enabled: bool,
    pub http_title_probe_enabled: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DashboardSnapshot {
    pub summary: SystemSummary,
    pub deployments: Vec<Deployment>,
    pub events: Arc<[DeploymentEvent]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvVarItem {
    pub key: String,
    pub value: String,
    pub sensitive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectionDetails {
    pub key: String,
    pub env_vars: Vec<EnvVarItem>,
    pub log_sources: Vec<LogSource>,
    pub open_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSource {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsResponse {
    pub source_id: String,
    pub label: String,
    pub content: String,
    pub line_count: usize,
}
