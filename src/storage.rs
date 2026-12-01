use crate::models::{
    DeploymentEvent, DeploymentSource, HealthCheckRecord, RegistryEntry, UpsertRegistryRequest,
};
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use uuid::Uuid;

pub struct Storage {
    conn: Mutex<Connection>,
    pub logs_dir: PathBuf,
}

impl Storage {
    pub fn open() -> Result<Self> {
        let base = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("DeployDeck");
        let logs_dir = base.join("logs");
        std::fs::create_dir_all(&logs_dir)
            .with_context(|| format!("failed to create data directory {:?}", logs_dir))?;

        let db_path = base.join("deploydeck.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open sqlite db {:?}", db_path))?;

        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;

            CREATE TABLE IF NOT EXISTS registry (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                notes TEXT NOT NULL DEFAULT '',
                tags_json TEXT NOT NULL DEFAULT '[]',
                source TEXT NOT NULL,
                match_port INTEGER,
                match_cmd TEXT,
                match_cwd TEXT,
                service_ref TEXT,
                start_cmd TEXT,
                cwd TEXT,
                url TEXT,
                health_url TEXT,
                health_interval_secs INTEGER NOT NULL DEFAULT 30,
                auto_check INTEGER NOT NULL DEFAULT 1,
                pinned INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS health_checks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                deployment_key TEXT NOT NULL,
                checked_at TEXT NOT NULL,
                status_code INTEGER,
                latency_ms INTEGER NOT NULL,
                ok INTEGER NOT NULL,
                error TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_health_key_id ON health_checks(deployment_key, id DESC);

            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                deployment_key TEXT NOT NULL,
                deployment_name TEXT NOT NULL,
                event_type TEXT NOT NULL,
                message TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_events_id ON events(id DESC);

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            ",
        )?;

        Ok(Self {
            conn: Mutex::new(conn),
            logs_dir,
        })
    }

    pub fn managed_log_path(&self, key_or_id: &str) -> PathBuf {
        let sanitized: String = key_or_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.logs_dir.join(format!("{}.log", sanitized))
    }

    pub fn list_registry(&self) -> Result<Vec<RegistryEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, notes, tags_json, source, match_port, match_cmd, match_cwd,
                    service_ref, start_cmd, cwd, url, health_url, health_interval_secs,
                    auto_check, pinned, created_at, updated_at
             FROM registry
             ORDER BY pinned DESC, name COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            let tags_json: String = row.get(3)?;
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            let source_str: String = row.get(4)?;
            let source = match source_str.as_str() {
                "docker" => DeploymentSource::Docker,
                "brew" => DeploymentSource::Brew,
                "launchd" => DeploymentSource::Launchd,
                _ => DeploymentSource::Process,
            };
            Ok(RegistryEntry {
                id: row.get(0)?,
                name: row.get(1)?,
                notes: row.get(2)?,
                tags,
                source,
                match_port: row.get::<_, Option<i64>>(5)?.map(|p| p as u16),
                match_cmd: row.get(6)?,
                match_cwd: row.get(7)?,
                service_ref: row.get(8)?,
                start_cmd: row.get(9)?,
                cwd: row.get(10)?,
                url: row.get(11)?,
                health_url: row.get(12)?,
                health_interval_secs: row.get::<_, i64>(13)?.max(5) as u64,
                auto_check: row.get::<_, i64>(14)? != 0,
                pinned: row.get::<_, i64>(15)? != 0,
                created_at: row.get(16)?,
                updated_at: row.get(17)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_registry(&self, id: &str) -> Result<Option<RegistryEntry>> {
        let entries = self.list_registry()?;
        Ok(entries.into_iter().find(|e| e.id == id))
    }

    pub fn upsert_registry(&self, req: UpsertRegistryRequest) -> Result<RegistryEntry> {
        let now = Utc::now().to_rfc3339();
        let id = req
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let source_str = match req.source {
            DeploymentSource::Process => "process",
            DeploymentSource::Docker => "docker",
            DeploymentSource::Brew => "brew",
            DeploymentSource::Launchd => "launchd",
        };
        let tags_json = serde_json::to_string(&req.tags)?;
        let interval = req.health_interval_secs.unwrap_or(30).max(5) as i64;
        let auto_check = if req.auto_check.unwrap_or(true) { 1 } else { 0 };
        let pinned = if req.pinned.unwrap_or(true) { 1 } else { 0 };

        let conn = self.conn.lock().unwrap();
        let existing_created: Option<String> = conn
            .query_row(
                "SELECT created_at FROM registry WHERE id = ?1",
                params![&id],
                |r| r.get(0),
            )
            .ok();
        let created_at = existing_created.unwrap_or_else(|| now.clone());

        conn.execute(
            "INSERT INTO registry (
                id, name, notes, tags_json, source, match_port, match_cmd, match_cwd,
                service_ref, start_cmd, cwd, url, health_url, health_interval_secs,
                auto_check, pinned, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18
             )
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                notes = excluded.notes,
                tags_json = excluded.tags_json,
                source = excluded.source,
                match_port = excluded.match_port,
                match_cmd = excluded.match_cmd,
                match_cwd = excluded.match_cwd,
                service_ref = excluded.service_ref,
                start_cmd = excluded.start_cmd,
                cwd = excluded.cwd,
                url = excluded.url,
                health_url = excluded.health_url,
                health_interval_secs = excluded.health_interval_secs,
                auto_check = excluded.auto_check,
                pinned = excluded.pinned,
                updated_at = excluded.updated_at",
            params![
                &id,
                &req.name,
                &req.notes,
                &tags_json,
                source_str,
                req.match_port.map(|p| p as i64),
                &req.match_cmd,
                &req.match_cwd,
                &req.service_ref,
                &req.start_cmd,
                &req.cwd,
                &req.url,
                &req.health_url,
                interval,
                auto_check,
                pinned,
                &created_at,
                &now,
            ],
        )?;
        drop(conn);

        self.get_registry(&id)?
            .context("failed to read back upserted registry entry")
    }

    pub fn delete_registry(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM registry WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn record_health_check(
        &self,
        deployment_key: &str,
        status_code: Option<u16>,
        latency_ms: u64,
        ok: bool,
        error: Option<&str>,
    ) -> Result<HealthCheckRecord> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO health_checks (deployment_key, checked_at, status_code, latency_ms, ok, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                deployment_key,
                &now,
                status_code.map(|c| c as i64),
                latency_ms as i64,
                if ok { 1 } else { 0 },
                error,
            ],
        )?;
        let id = conn.last_insert_rowid();

        // Keep at most 120 recent records per deployment_key
        conn.execute(
            "DELETE FROM health_checks
             WHERE deployment_key = ?1
               AND id NOT IN (
                 SELECT id FROM health_checks
                 WHERE deployment_key = ?1
                 ORDER BY id DESC
                 LIMIT 120
               )",
            params![deployment_key],
        )?;

        Ok(HealthCheckRecord {
            id,
            deployment_key: deployment_key.to_string(),
            checked_at: now,
            status_code,
            latency_ms,
            ok,
            error: error.map(|s| s.to_string()),
        })
    }

    pub fn recent_health_by_key(
        &self,
        per_key_limit: usize,
    ) -> Result<HashMap<String, Vec<HealthCheckRecord>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, deployment_key, checked_at, status_code, latency_ms, ok, error
             FROM health_checks
             ORDER BY id DESC
             LIMIT 2000",
        )?;

        let mut map: HashMap<String, Vec<HealthCheckRecord>> = HashMap::new();
        let rows = stmt.query_map([], |row| {
            Ok(HealthCheckRecord {
                id: row.get(0)?,
                deployment_key: row.get(1)?,
                checked_at: row.get(2)?,
                status_code: row.get::<_, Option<i64>>(3)?.map(|c| c as u16),
                latency_ms: row.get::<_, i64>(4)?.max(0) as u64,
                ok: row.get::<_, i64>(5)? != 0,
                error: row.get(6)?,
            })
        })?;

        for r in rows {
            let rec = r?;
            let entry = map.entry(rec.deployment_key.clone()).or_default();
            if entry.len() < per_key_limit {
                entry.push(rec);
            }
        }
        // Reverse each vec to chronological order (oldest -> newest) for sparklines
        for list in map.values_mut() {
            list.reverse();
        }
        Ok(map)
    }

    pub fn record_event(
        &self,
        deployment_key: &str,
        deployment_name: &str,
        event_type: &str,
        message: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO events (deployment_key, deployment_name, event_type, message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![deployment_key, deployment_name, event_type, message, &now],
        )?;
        // Prune old events beyond 400
        conn.execute(
            "DELETE FROM events WHERE id NOT IN (SELECT id FROM events ORDER BY id DESC LIMIT 400)",
            [],
        )?;
        Ok(())
    }

    pub fn list_events(&self, limit: usize) -> Result<Vec<DeploymentEvent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, deployment_key, deployment_name, event_type, message, created_at
             FROM events
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(DeploymentEvent {
                id: row.get(0)?,
                deployment_key: row.get(1)?,
                deployment_name: row.get(2)?,
                event_type: row.get(3)?,
                message: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn clear_events(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM events", [])?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .ok()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_bool_setting(&self, key: &str, default: bool) -> bool {
        match self.get_setting(key).as_deref() {
            Some("1") | Some("true") => true,
            Some("0") | Some("false") => false,
            _ => default,
        }
    }

    pub fn set_bool_setting(&self, key: &str, value: bool) -> Result<()> {
        self.set_setting(key, if value { "1" } else { "0" })
    }
}
