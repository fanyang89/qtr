//! Durable run intents. File pins keep inode identities alive across crashes.
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use uuid::Uuid;

struct StateLock(File);

impl Drop for StateLock {
    fn drop(&mut self) {
        // Explicit unlock also releases locks briefly inherited by forked children.
        let _ = self.0.unlock();
    }
}

#[derive(Clone)]
pub struct RunStore {
    _lock: Arc<StateLock>,
    path: Arc<PathBuf>,
    pub gate: Arc<Semaphore>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: String,
    pub state: String,
    pub resources: Vec<RunResource>,
    #[serde(default)]
    #[schema(required = true)]
    pub faults: Vec<RunFault>,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunResource {
    pub kind: String,
    pub id: String,
    pub state: String,
    #[serde(skip)]
    pub token: String,
    #[serde(skip)]
    pub request: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunFault {
    pub id: String,
    pub kind: String,
    pub target: String,
    pub state: String,
    pub spec: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healed_at_ms: Option<i64>,
    #[serde(skip)]
    pub handle: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunEvent {
    pub seq: i64,
    pub timestamp_ms: i64,
    pub kind: String,
    pub subject: String,
    pub detail: Value,
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn parse_json_column(raw: String, column: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid JSON in {column}: {error}"),
            )),
        )
    })
}

fn row_to_fault(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunFault> {
    let spec_raw: String = row.get(4)?;
    Ok(RunFault {
        id: row.get(0)?,
        kind: row.get(1)?,
        target: row.get(2)?,
        state: row.get(3)?,
        spec: parse_json_column(spec_raw, "run_faults.spec_json")?,
        handle: row.get(5)?,
        error: row.get(6)?,
        created_at_ms: row.get(7)?,
        healed_at_ms: row.get(8)?,
    })
}

impl RunStore {
    pub fn open(state: &Path) -> Result<Self> {
        let directory = state.join("runs");
        private_directory(&directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join("server.lock"))?;
        lock.try_lock()
            .context("run state is already open by another qtr server")?;
        let store = Self {
            _lock: Arc::new(StateLock(lock)),
            path: Arc::new(directory.join("runs.sqlite3")),
            gate: Arc::new(Semaphore::new(1)),
        };
        let connection = store.connect()?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS runs (
                 id TEXT PRIMARY KEY, state TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS run_resources (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 run_id TEXT NOT NULL REFERENCES runs(id),
                 kind TEXT NOT NULL, id TEXT NOT NULL,
                 state TEXT NOT NULL, token TEXT NOT NULL,
                 request TEXT NOT NULL, UNIQUE(kind, id)
             );
             CREATE TABLE IF NOT EXISTS run_faults (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 id TEXT NOT NULL UNIQUE,
                 run_id TEXT NOT NULL REFERENCES runs(id),
                 kind TEXT NOT NULL,
                 target TEXT NOT NULL,
                 state TEXT NOT NULL,
                 spec_json TEXT NOT NULL,
                 handle_json TEXT NOT NULL,
                 error TEXT,
                 created_at_ms INTEGER NOT NULL,
                 healed_at_ms INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_run_faults_run_id ON run_faults(run_id, seq);
             CREATE TABLE IF NOT EXISTS run_serial (
                run_id TEXT NOT NULL, vm TEXT NOT NULL, snapshot TEXT NOT NULL,
                PRIMARY KEY(run_id, vm));
             CREATE TABLE IF NOT EXISTS run_events (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 run_id TEXT NOT NULL REFERENCES runs(id),
                 timestamp_ms INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 subject TEXT NOT NULL,
                 detail_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_run_events_run_id ON run_events(run_id, seq);",
        )?;
        fs::set_permissions(store.path.as_ref(), fs::Permissions::from_mode(0o600))?;
        Ok(store)
    }

    fn connect(&self) -> Result<Connection> {
        let connection = Connection::open(self.path.as_ref())?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        Ok(connection)
    }

    pub fn create(&self, id: &str) -> Result<Run> {
        validate_run_id(id)?;
        let mut connection = self.connect()?;
        let tx = connection.transaction()?;
        let inserted = tx.execute(
            "INSERT INTO runs(id, state) VALUES (?1, 'active') ON CONFLICT(id) DO NOTHING",
            [id],
        )? > 0;
        if inserted {
            Self::record_event(&tx, id, "run_created", id, &json!({}))?;
        }
        tx.commit()?;
        self.get(id)?.context("run disappeared")
    }

    pub fn list(&self) -> Result<Vec<Run>> {
        let connection = self.connect()?;
        let mut query = connection.prepare("SELECT id FROM runs ORDER BY id")?;
        let ids = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|id| self.get(id)?.context("run disappeared"))
            .collect()
    }

    pub fn get(&self, id: &str) -> Result<Option<Run>> {
        let connection = self.connect()?;
        let state = connection
            .query_row("SELECT state FROM runs WHERE id=?1", [id], |row| row.get(0))
            .optional()?;
        let Some(state) = state else { return Ok(None) };
        let mut query = connection.prepare(
            "SELECT kind, id, state, token, request FROM run_resources WHERE run_id=?1 ORDER BY seq",
        )?;
        let resources = query
            .query_map([id], |row| {
                Ok(RunResource {
                    kind: row.get(0)?,
                    id: row.get(1)?,
                    state: row.get(2)?,
                    token: row.get(3)?,
                    request: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut fault_query = connection.prepare(
            "SELECT id, kind, target, state, spec_json, handle_json, error, created_at_ms, healed_at_ms
             FROM run_faults WHERE run_id=?1 ORDER BY seq",
        )?;
        let faults = fault_query
            .query_map([id], row_to_fault)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(Run {
            id: id.to_string(),
            state,
            resources,
            faults,
        }))
    }

    /// Callers serialize this with provisioning and cleanup using `gate`.
    pub fn reserve(
        &self,
        run_id: &str,
        kind: &str,
        id: &str,
        request: &str,
    ) -> Result<RunResource> {
        let run = self.get(run_id)?.context("run not found")?;
        if run.state != "active" {
            bail!("run is not active");
        }
        if let Some(existing) = run
            .resources
            .into_iter()
            .find(|r| r.kind == kind && r.id == id)
        {
            if existing.request != request {
                bail!("resource intent differs from the recorded request");
            }
            if existing.state == "deleted" {
                bail!("resource has already been deleted");
            }
            return Ok(existing);
        }
        let resource = RunResource {
            kind: kind.to_string(),
            id: id.to_string(),
            state: "creating".to_string(),
            token: Uuid::new_v4().to_string(),
            request: request.to_string(),
        };
        self.connect()?.execute(
            "INSERT INTO run_resources(run_id, kind, id, state, token, request) VALUES (?1, ?2, ?3, 'creating', ?4, ?5)",
            params![run_id, kind, id, resource.token, request],
        ).context("resource ID is already reserved by another run")?;
        Ok(resource)
    }

    pub fn resource_state(&self, resource: &RunResource, state: &str) -> Result<()> {
        let mut connection = self.connect()?;
        let tx = connection.transaction()?;
        let run_id: String = tx.query_row(
            "UPDATE run_resources SET state=?1 WHERE token=?2 RETURNING run_id",
            params![state, resource.token],
            |row| row.get(0),
        )?;
        if matches!(state, "ready" | "deleted") {
            Self::record_event(
                &tx,
                &run_id,
                &format!("resource_{state}"),
                &resource.id,
                &json!({"kind": resource.kind}),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn run_state(&self, id: &str, state: &str) -> Result<()> {
        let kind = match state {
            "cleaning" => "cleanup_started",
            "closed" => "run_closed",
            _ => bail!("invalid run transition: {state}"),
        };
        let mut connection = self.connect()?;
        let tx = connection.transaction()?;
        tx.execute("UPDATE runs SET state=?1 WHERE id=?2", params![state, id])?;
        Self::record_event(&tx, id, kind, id, &json!({}))?;
        tx.commit()?;
        Ok(())
    }

    fn record_event(
        tx: &rusqlite::Transaction<'_>,
        run_id: &str,
        kind: &str,
        subject: &str,
        detail: &Value,
    ) -> Result<()> {
        let timestamp_ms = now_ms();
        let detail_json = serde_json::to_string(detail)?;
        tx.execute(
            "INSERT INTO run_events(run_id, timestamp_ms, kind, subject, detail_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![run_id, timestamp_ms, kind, subject, detail_json],
        )?;
        Ok(())
    }

    pub(crate) fn save_serial(&self, run: &str, vm: &str, snapshot: &Value) -> Result<()> {
        self.connect()?.execute(
            "INSERT OR REPLACE INTO run_serial VALUES (?1, ?2, ?3)",
            params![run, vm, snapshot.to_string()],
        )?;
        Ok(())
    }

    pub(crate) fn serial(&self, run: &str, vm: &str) -> Result<Option<Value>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT snapshot FROM run_serial WHERE run_id=?1 AND vm=?2",
                params![run, vm],
                |row| parse_json_column(row.get(0)?, "run_serial.snapshot"),
            )
            .optional()?)
    }

    pub(crate) fn observe(
        &self,
        run: &str,
        observation: &crate::fault::FaultObservation,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        Self::record_event(
            &tx,
            run,
            "fault_observed",
            &observation.fault_id,
            &json!(observation),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn record_power_loss(
        &self,
        run: &str,
        id: &str,
        event: &str,
        detail: &Value,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        // A cache can be cut only once. A retry after the worker has
        // acknowledged the cut may still need to publish the outcome.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let recorded: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM run_events WHERE run_id=?1 AND subject=?2 AND kind=?3)",
            params![run, id, event],
            |row| row.get(0),
        )?;
        if !recorded {
            Self::record_event(&tx, run, event, id, detail)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_events(&self, run_id: &str) -> Result<Option<Vec<RunEvent>>> {
        let connection = self.connect()?;
        let exists = connection
            .query_row("SELECT 1 FROM runs WHERE id=?1", [run_id], |_| Ok(()))
            .optional()?;
        if exists.is_none() {
            return Ok(None);
        }
        let mut query = connection.prepare(
            "SELECT seq, timestamp_ms, kind, subject, detail_json
             FROM run_events WHERE run_id=?1 ORDER BY seq ASC",
        )?;
        let events = query
            .query_map([run_id], |row| {
                let detail_raw: String = row.get(4)?;
                Ok(RunEvent {
                    seq: row.get(0)?,
                    timestamp_ms: row.get(1)?,
                    kind: row.get(2)?,
                    subject: row.get(3)?,
                    detail: parse_json_column(detail_raw, "run_events.detail_json")?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(events))
    }

    pub fn reserve_fault(
        &self,
        run_id: &str,
        fault_id: Option<&str>,
        kind: &str,
        target: &str,
        spec: &Value,
        handle: &str,
    ) -> Result<RunFault> {
        let id = match fault_id {
            Some(fid) => {
                validate_run_id(fid)?;
                fid.to_string()
            }
            None => format!("flt-{}", Uuid::new_v4().simple()),
        };
        let created_at_ms = now_ms();
        let spec_json = serde_json::to_string(spec)?;
        let mut connection = self.connect()?;
        let tx = connection.transaction()?;
        let inserted = tx.execute(
                "INSERT INTO run_faults(id, run_id, kind, target, state, spec_json, handle_json, error, created_at_ms, healed_at_ms)
                 SELECT ?1, ?2, ?3, ?4, 'applying', ?5, ?6, NULL, ?7, NULL FROM runs WHERE id=?2 AND state='active'",
                params![id, run_id, kind, target, spec_json, handle, created_at_ms],
            )
            .with_context(|| format!("fault ID {id} is already reserved"))?;
        if inserted == 0 {
            bail!("run not found or not active");
        }
        Self::record_event(
            &tx,
            run_id,
            "fault_applying",
            &id,
            &serde_json::json!({ "kind": kind, "target": target }),
        )?;
        tx.commit()?;
        Ok(RunFault {
            id,
            kind: kind.to_string(),
            target: target.to_string(),
            state: "applying".to_string(),
            spec: spec.clone(),
            error: None,
            created_at_ms,
            healed_at_ms: None,
            handle: handle.to_string(),
        })
    }

    pub fn update_fault_handle(&self, fault_id: &str, handle: &str) -> Result<()> {
        let updated = self.connect()?.execute(
            "UPDATE run_faults SET handle_json=?1 WHERE id=?2",
            params![handle, fault_id],
        )?;
        if updated == 0 {
            bail!("fault not found: {fault_id}");
        }
        Ok(())
    }

    pub fn set_fault_state(
        &self,
        fault_id: &str,
        state: &str,
        error: Option<&str>,
    ) -> Result<RunFault> {
        let mut connection = self.connect()?;
        let tx = connection.transaction()?;
        let healed_at_ms = (state == "healed").then(now_ms);
        let (run_id, previous): (String, String) = tx
            .query_row(
                "SELECT run_id, state FROM run_faults WHERE id=?1",
                [fault_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .with_context(|| format!("fault not found: {fault_id}"))?;
        let fault = tx.query_row(
            "UPDATE run_faults
             SET state=?1, error=?2, healed_at_ms=COALESCE(?3, healed_at_ms)
             WHERE id=?4 RETURNING id, kind, target, state, spec_json, handle_json, error, created_at_ms, healed_at_ms",
            params![state, error, healed_at_ms, fault_id],
            row_to_fault,
        )?;
        if previous == "healing" && matches!(state, "healed" | "failed") {
            let mut detail = json!({"kind": fault.kind, "target": fault.target});
            let event = if state == "failed" {
                detail["error"] = json!(error);
                "fault_heal_failed"
            } else {
                "fault_healed"
            };
            Self::record_event(&tx, &run_id, event, fault_id, &detail)?;
        } else if previous == "applying" && matches!(state, "active" | "failed") {
            let mut detail = json!({"kind": fault.kind, "target": fault.target});
            let event = if state == "failed" {
                detail["error"] = json!(error);
                "fault_apply_failed"
            } else {
                "fault_active"
            };
            Self::record_event(&tx, &run_id, event, fault_id, &detail)?;
        }
        tx.commit()?;
        Ok(fault)
    }

    pub fn get_fault(&self, run_id: &str, fault_id: &str) -> Result<Option<RunFault>> {
        self.connect()?
            .query_row(
                "SELECT id, kind, target, state, spec_json, handle_json, error, created_at_ms, healed_at_ms
                 FROM run_faults WHERE run_id=?1 AND id=?2",
                params![run_id, fault_id],
                row_to_fault,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_unhealed_faults(&self, run_id: &str) -> Result<Vec<RunFault>> {
        let connection = self.connect()?;
        let mut query = connection.prepare(
            "SELECT id, kind, target, state, spec_json, handle_json, error, created_at_ms, healed_at_ms
             FROM run_faults WHERE run_id=?1 AND state != 'healed' ORDER BY seq DESC",
        )?;
        let faults = query
            .query_map([run_id], row_to_fault)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(faults)
    }
}

pub fn validate_run_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 63
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        bail!(
            "run ID must be 1-63 ASCII letters, numbers, dots, underscores or hyphens, starting with a letter or number"
        );
    }
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        bail!(
            "{} must be a private, non-symlink directory",
            path.display()
        );
    }
    Ok(())
}

pub fn pin_path(root: &Path, resource: &RunResource) -> PathBuf {
    root.join(".run-pins").join(&resource.token)
}

/// Called while the resource mutation lock is held, before publication.
pub fn pin_file(root: &Path, resource: &RunResource, staging: &Path) -> Result<()> {
    let directory = root.join(".run-pins");
    private_directory(&directory)?;
    let pin = pin_path(root, resource);
    File::open(staging)?.sync_all()?;
    fs::hard_link(staging, &pin)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

/// Missing is safe to clean; an existing file without a matching pin is not.
pub fn check_file(root: &Path, resource: &RunResource) -> Result<bool> {
    let path = root.join(&resource.id);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let pin =
        fs::symlink_metadata(pin_path(root, resource)).context("resource has no ownership pin")?;
    if !metadata.is_file()
        || !pin.is_file()
        || metadata.dev() != pin.dev()
        || metadata.ino() != pin.ino()
    {
        bail!("resource identity mismatch: {}", resource.id);
    }
    Ok(true)
}

pub fn unpin_file(root: &Path, resource: &RunResource) -> Result<()> {
    match fs::remove_file(pin_path(root, resource)) {
        Ok(()) => File::open(root.join(".run-pins"))?.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
