use crate::models::{
    DeploymentEvent, DeploymentSource, HealthCheckRecord, RegistryEntry, UpsertRegistryRequest,
};
use anyhow::{Context, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use uuid::Uuid;

const REGISTRY_COLUMNS: &str =
    "id, name, notes, tags_json, source, match_port, match_cmd, match_cwd,
     service_ref, start_cmd, cwd, url, health_url, health_interval_secs,
     auto_check, pinned, created_at, updated_at";

type Histories = HashMap<String, Arc<[HealthCheckRecord]>>;

#[derive(Default)]
struct HistoryCache {
    version: i64,
    limit: usize,
    checks: Histories,
    events: Option<(usize, Arc<[DeploymentEvent]>)>,
}

pub struct Storage {
    history: Mutex<HistoryCache>,
    conn: Mutex<Connection>,
    pub logs_dir: PathBuf,
}

impl Storage {
    pub fn open() -> Result<Self> {
        let base = dirs::data_dir()
            .context("Could not locate Application Support")?
            .join("DeployDeck");
        let logs_dir = base.join("logs");
        // Commands and service logs may contain credentials. Keep newly
        // created app state private even if the system umask is permissive.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&logs_dir)
            .with_context(|| format!("failed to create data directory {:?}", logs_dir))?;

        let db_path = base.join("deploydeck.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open sqlite db {:?}", db_path))?;

        Self::init_schema(&conn)?;

        Ok(Self {
            conn: Mutex::new(conn),
            history: Default::default(),
            logs_dir,
        })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_schema(&conn)?;
        let logs_dir = std::env::temp_dir().join(format!("deploydeck-test-{}", Uuid::new_v4()));
        Ok(Self {
            conn: Mutex::new(conn),
            history: Default::default(),
            logs_dir,
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow::anyhow!("Database lock poisoned"))
    }

    // Always lock the database first. Local commits invalidate only the
    // affected entries. data_version also catches changes from the CLI or MCP.
    fn history(&self, conn: &Connection) -> Result<MutexGuard<'_, HistoryCache>> {
        let version = conn
            .prepare_cached("PRAGMA data_version")?
            .query_row([], |row| row.get::<_, i64>(0))?;
        let mut cache = self.history.lock().unwrap_or_else(|e| e.into_inner());
        if cache.version != version {
            cache.checks.clear();
            cache.events = None;
            cache.version = version;
        }
        Ok(cache)
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;

            -- Checkpoint the small, regularly updated dashboard database at
            -- 64 pages (256 KiB for a 4 KiB page) instead of 1,000 pages.
            PRAGMA wal_autocheckpoint = 64;
            PRAGMA journal_size_limit = 262144;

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
            -- The INTEGER PRIMARY KEY already supports reverse traversal.
            DROP INDEX IF EXISTS idx_events_id;

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            ",
        )?;
        Ok(())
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

    fn registry_entry(row: &Row<'_>) -> rusqlite::Result<RegistryEntry> {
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
            match_port: row.get(5)?,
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
    }

    pub fn list_registry(&self) -> Result<Vec<RegistryEntry>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {REGISTRY_COLUMNS} FROM registry
             ORDER BY pinned DESC, name COLLATE NOCASE ASC"
        ))?;
        let rows = stmt.query_map([], Self::registry_entry)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_registry(&self, id: &str) -> Result<Option<RegistryEntry>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {REGISTRY_COLUMNS} FROM registry WHERE id = ?1"
        ))?;
        Ok(stmt.query_row([id], Self::registry_entry).optional()?)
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

        let conn = self.connection()?;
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
        let conn = self.connection()?;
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
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.prepare_cached(
            "INSERT INTO health_checks (deployment_key, checked_at, status_code, latency_ms, ok, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![deployment_key, &now, status_code, latency_ms, ok, error])?;
        let id = tx.last_insert_rowid();

        // Seek the first excluded row in the (deployment_key, id) index.
        // A NULL cutoff leaves short histories unchanged.
        tx.prepare_cached(
            "DELETE FROM health_checks
             WHERE deployment_key = ?1 AND id <= (
                 SELECT id FROM health_checks WHERE deployment_key = ?1
                 ORDER BY id DESC LIMIT 1 OFFSET 120
             )",
        )?
        .execute([deployment_key])?;
        tx.commit()?;
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .checks
            .remove(deployment_key);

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

    pub fn recent_health_by_key<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a str>,
        per_key_limit: usize,
    ) -> Result<Histories> {
        let conn = self.connection()?;
        let mut cache = self.history(&conn)?;
        let limit = per_key_limit.min(120);
        let mut old = std::mem::take(&mut cache.checks);
        if cache.limit != limit {
            old.clear();
            cache.limit = limit;
        }
        let mut stmt = conn.prepare_cached(
            "SELECT id, checked_at, status_code, latency_ms, ok, error
             FROM health_checks WHERE deployment_key = ?1
             ORDER BY id DESC LIMIT ?2",
        )?;
        let mut map = HashMap::new();
        // Retain only requested keys, including negative lookups. Each
        // snapshot shares these immutable samples with its predecessor.
        for key in keys {
            if let Some((id, records)) = old.remove_entry(key) {
                if !records.is_empty() {
                    map.insert(key.to_string(), Arc::clone(&records));
                }
                cache.checks.insert(id, records);
                continue;
            }
            let rows = stmt.query_map(params![key, limit], |row| {
                Ok(HealthCheckRecord {
                    id: row.get(0)?,
                    deployment_key: key.to_owned(),
                    checked_at: row.get(1)?,
                    status_code: row.get(2)?,
                    latency_ms: row.get(3)?,
                    ok: row.get(4)?,
                    error: row.get(5)?,
                })
            })?;
            let mut records = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            records.reverse(); // Sparklines show oldest to newest.
            let records: Arc<[_]> = records.into();
            if !records.is_empty() {
                map.insert(key.to_owned(), Arc::clone(&records));
            }
            cache.checks.insert(key.to_owned(), records);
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
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.prepare_cached(
            "INSERT INTO events (deployment_key, deployment_name, event_type, message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            deployment_key,
            deployment_name,
            event_type,
            message,
            &now
        ])?;
        tx.prepare_cached(
            "DELETE FROM events WHERE id <= (SELECT id FROM events ORDER BY id DESC LIMIT 1 OFFSET 400)",
        )?
        .execute([])?;
        tx.commit()?;
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .events = None;
        Ok(())
    }

    pub fn list_events(&self, limit: usize) -> Result<Arc<[DeploymentEvent]>> {
        let conn = self.connection()?;
        let mut cache = self.history(&conn)?;
        if let Some((count, events)) = &cache.events {
            if *count == limit {
                return Ok(Arc::clone(events));
            }
        }
        let events = Self::query_events(&conn, None, limit)?;
        cache.events = Some((limit, Arc::clone(&events)));
        Ok(events)
    }

    pub fn list_events_for_key(&self, key: &str, limit: usize) -> Result<Arc<[DeploymentEvent]>> {
        let conn = self.connection()?;
        Self::query_events(&conn, Some(key), limit)
    }

    fn query_events(
        conn: &Connection,
        key: Option<&str>,
        limit: usize,
    ) -> Result<Arc<[DeploymentEvent]>> {
        let mut stmt = conn.prepare_cached(
            "SELECT id, deployment_key, deployment_name, event_type, message, created_at
             FROM events WHERE ?1 IS NULL OR deployment_key = ?1
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![key, limit.min(400)], |row| {
            Ok(DeploymentEvent {
                id: row.get(0)?,
                deployment_key: row.get(1)?,
                deployment_name: row.get(2)?,
                event_type: row.get(3)?,
                message: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn clear_events(&self) -> Result<()> {
        let conn = self.connection()?;
        conn.execute("DELETE FROM events", [])?;
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .events = None;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Option<String> {
        let conn = self.connection().ok()?;
        let mut stmt = conn
            .prepare_cached("SELECT value FROM settings WHERE key = ?1")
            .ok()?;
        stmt.query_row([key], |r| r.get(0)).ok()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE settings.value <> excluded.value",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req(id: Option<&str>, name: &str, pinned: bool) -> UpsertRegistryRequest {
        UpsertRegistryRequest {
            id: id.map(str::to_string),
            name: name.to_string(),
            notes: "local service".to_string(),
            tags: vec!["api".to_string()],
            source: DeploymentSource::Process,
            match_port: Some(8080),
            match_cmd: Some("cargo run".to_string()),
            match_cwd: Some("/Users/dev/app".to_string()),
            service_ref: None,
            start_cmd: Some("cargo run".to_string()),
            cwd: Some("/Users/dev/app".to_string()),
            url: Some("http://127.0.0.1:8080".to_string()),
            health_url: Some("http://127.0.0.1:8080/health".to_string()),
            health_interval_secs: Some(2), // should clamp to >= 5
            auto_check: Some(true),
            pinned: Some(pinned),
        }
    }

    #[test]
    fn registry_crud_preserves_created_at_and_clamps_interval() {
        let storage = Storage::open_in_memory().unwrap();
        let inserted = storage
            .upsert_registry(sample_req(Some("svc-1"), "Beta API", true))
            .unwrap();
        assert_eq!(inserted.id, "svc-1");
        assert_eq!(inserted.health_interval_secs, 5);
        assert_eq!(inserted.tags, vec!["api"]);

        let updated = storage
            .upsert_registry(sample_req(Some("svc-1"), "Alpha API", true))
            .unwrap();
        assert_eq!(updated.created_at, inserted.created_at);
        assert_eq!(updated.name, "Alpha API");

        storage
            .upsert_registry(sample_req(Some("svc-2"), "aardvark", false))
            .unwrap();
        let list = storage.list_registry().unwrap();
        assert_eq!(list.len(), 2);
        // Pinned items sort before unpinned items
        assert_eq!(list[0].id, "svc-1");
        assert_eq!(list[1].id, "svc-2");

        storage.delete_registry("svc-1").unwrap();
        assert!(storage.get_registry("svc-1").unwrap().is_none());
        assert_eq!(storage.list_registry().unwrap().len(), 1);
    }

    #[test]
    fn health_checks_prune_to_120_and_return_chronological_order() {
        let storage = Storage::open_in_memory().unwrap();
        for i in 0..130u64 {
            storage
                .record_health_check("proc:8080", Some(200), i, true, None)
                .unwrap();
        }
        let by_key = storage.recent_health_by_key(["proc:8080"], 200).unwrap();
        let records = by_key.get("proc:8080").unwrap();
        assert_eq!(records.len(), 120);
        // Chronological order: oldest retained (10) -> newest (129)
        assert_eq!(records.first().unwrap().latency_ms, 10);
        assert_eq!(records.last().unwrap().latency_ms, 129);
    }

    #[test]
    fn history_limit_applies_to_each_requested_key_even_when_other_services_are_busy() {
        let storage = Storage::open_in_memory().unwrap();
        for i in 0..3 {
            storage
                .record_health_check("quiet", Some(200), i, true, None)
                .unwrap();
        }
        for i in 0..2_040 {
            storage
                .record_health_check(&format!("busy-{}", i % 17), Some(200), i, true, None)
                .unwrap();
        }
        let recent = storage
            .recent_health_by_key(["quiet", "busy-0", "missing"], 2)
            .unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent["quiet"].len(), 2);
        assert_eq!(recent["quiet"][0].latency_ms, 1);
        assert_eq!(recent["quiet"][1].latency_ms, 2);
        assert_eq!(recent["busy-0"].len(), 2);
        assert!(storage
            .recent_health_by_key(["quiet"], 0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn history_is_shared_until_a_local_or_external_commit() {
        let storage = Storage::open_in_memory().unwrap();
        let dir = storage.logs_dir.clone();
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("test.db");
        let conn = Connection::open(&db).unwrap();
        Storage::init_schema(&conn).unwrap();
        *storage.connection().unwrap() = conn;

        let read = || {
            storage
                .recent_health_by_key(["a", "b", "missing"], 30)
                .unwrap()
        };
        for key in ["a", "b"] {
            storage
                .record_health_check(key, None, 4, true, None)
                .unwrap();
        }
        let initial = read();
        let again = read();
        assert!(Arc::ptr_eq(&initial["a"], &again["a"]));
        storage
            .record_health_check("a", None, 5, true, None)
            .unwrap();
        let updated = read();
        assert_eq!(updated["a"].len(), 2);
        assert_eq!(initial["a"].len(), 1);
        assert!(Arc::ptr_eq(&initial["b"], &updated["b"]));

        storage.record_event("a", "A", "started", "OK").unwrap();
        let events = storage.list_events(120).unwrap();
        assert!(Arc::ptr_eq(&events, &storage.list_events(120).unwrap()));
        let other = Connection::open(&db).unwrap();
        other
            .execute_batch("DELETE FROM events; DELETE FROM health_checks;")
            .unwrap();
        assert!(storage.list_events(120).unwrap().is_empty());
        assert!(read().is_empty());
        drop(other);
        drop(storage);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn health_insert_rolls_back_if_retention_fails() {
        let storage = Storage::open_in_memory().unwrap();
        for i in 0..120 {
            storage
                .record_health_check("a", None, i, true, None)
                .unwrap();
        }
        storage
            .connection()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_prune BEFORE DELETE ON health_checks
             BEGIN SELECT RAISE(ABORT, 'test retention failure'); END;",
            )
            .unwrap();
        assert!(storage
            .record_health_check("a", None, 120, true, None)
            .is_err());
        let history = storage.recent_health_by_key(["a"], 120).unwrap();
        assert_eq!(history["a"][0].latency_ms, 0);
        assert_eq!(history["a"][119].latency_ms, 119);
    }

    #[test]
    fn events_are_pruned_globally_and_filtered_before_limiting() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .record_event("old", "old", "started", "first")
            .unwrap();
        storage
            .record_event("quiet", "quiet", "stopped", "second")
            .unwrap();
        for _ in 0..399 {
            storage
                .record_event("busy", "busy", "started", "recent")
                .unwrap();
        }
        assert_eq!(storage.list_events(1_000).unwrap().len(), 400);
        assert!(storage.list_events_for_key("old", 1).unwrap().is_empty());
        let quiet = storage.list_events_for_key("quiet", 1).unwrap();
        assert_eq!(quiet[0].message, "second");
    }

    #[test]
    fn events_and_settings_roundtrip() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .record_event("proc:3000", "web", "started", "PID 42")
            .unwrap();
        storage
            .record_event("proc:3000", "web", "stopped", "SIGTERM")
            .unwrap();
        let events = storage.list_events(10).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, "stopped");
        assert_eq!(events[1].event_type, "started");

        storage.clear_events().unwrap();
        assert!(storage.list_events(10).unwrap().is_empty());

        assert!(storage.get_bool_setting("missing", true));
        assert!(!storage.get_bool_setting("missing", false));
        storage.set_bool_setting("notify", false).unwrap();
        assert!(!storage.get_bool_setting("notify", true));
        storage.set_bool_setting("notify", true).unwrap();
        assert!(storage.get_bool_setting("notify", false));
    }

    #[test]
    fn managed_log_path_sanitizes_traversal_characters() {
        let storage = Storage::open_in_memory().unwrap();
        let path = storage.managed_log_path("../../etc/passwd:8080");
        assert_eq!(path.parent(), Some(storage.logs_dir.as_path()));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));
        assert!(name.ends_with(".log"));
    }
}
