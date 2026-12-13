use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::{DiskFormat, FedoraMirror, VmInstallFedoraArgs},
    disk,
    installer::{self, InstallControl},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "interrupted" => Ok(Self::Interrupted),
            _ => bail!("unknown job status {value:?}"),
        }
    }

    fn reserves_resources(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Interrupted)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FedoraInstallRequest {
    pub name: String,
    pub media_id: String,
    pub image_id: String,
    pub ssh_authorized_key: String,
    #[serde(default = "default_disk_size")]
    pub disk_size: String,
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u64,
    #[serde(default = "default_vcpus")]
    pub vcpus: u32,
    #[serde(default = "default_network")]
    pub network: String,
    pub hostname: Option<String>,
    #[serde(default)]
    pub mirror: FedoraInstallMirror,
    #[serde(default = "default_install_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_verify_timeout")]
    pub verify_timeout_secs: u64,
    #[serde(default)]
    pub keep_failed: bool,
}

impl FedoraInstallRequest {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.name, "VM name")?;
        validate_id(&self.media_id, "media ID")?;
        validate_existing_image_id(&self.image_id)?;
        validate_image_size(crate::vm::parse_disk_size_bytes(&self.disk_size)?)?;
        if self.ssh_authorized_key.trim().is_empty() {
            bail!("SSH authorized key must not be empty");
        }
        Ok(())
    }
}

const MAX_CLOUD_INIT_ID_BYTES: usize = 255;
const MAX_CLOUD_INIT_FIELD_BYTES: usize = 1024 * 1024;
const MAX_CLOUD_INIT_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const CLOUD_INIT_BUILDER_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudInitSeedRequest {
    #[schema(
        min_length = 5,
        max_length = 255,
        pattern = r"^[A-Za-z0-9][A-Za-z0-9._-]*\.[iI][sS][oO]$"
    )]
    pub id: String,
    #[schema(min_length = 1, max_length = 255)]
    pub instance_id: String,
    #[schema(min_length = 1, max_length = 253)]
    pub local_hostname: String,
    #[schema(max_length = 1048576)]
    pub user_data: String,
    #[schema(max_length = 1048576)]
    pub network_config: Option<String>,
    #[schema(max_length = 1048576)]
    pub vendor_data: Option<String>,
}

impl CloudInitSeedRequest {
    pub fn validate(&self) -> Result<()> {
        validate_iso_id(&self.id)?;
        if self.instance_id.trim().is_empty() {
            bail!("instanceId must not be empty");
        }
        if self.instance_id.len() > MAX_CLOUD_INIT_ID_BYTES {
            bail!("instanceId must not exceed {MAX_CLOUD_INIT_ID_BYTES} bytes");
        }
        if self.instance_id.contains('\0') {
            bail!("instanceId must not contain NUL bytes");
        }
        installer::validate_hostname(&self.local_hostname)?;

        let fields = [
            ("userData", Some(self.user_data.as_str())),
            ("networkConfig", self.network_config.as_deref()),
            ("vendorData", self.vendor_data.as_deref()),
        ];
        let mut total = self
            .instance_id
            .len()
            .checked_add(self.local_hostname.len())
            .context("cloud-init seed content is too large")?;
        for (name, value) in fields {
            let Some(value) = value else {
                continue;
            };
            if value.len() > MAX_CLOUD_INIT_FIELD_BYTES {
                bail!("{name} must not exceed {MAX_CLOUD_INIT_FIELD_BYTES} bytes");
            }
            total = total
                .checked_add(value.len())
                .context("cloud-init seed content is too large")?;
        }
        if total > MAX_CLOUD_INIT_TOTAL_BYTES {
            bail!("cloud-init seed content must not exceed {MAX_CLOUD_INIT_TOTAL_BYTES} bytes");
        }
        Ok(())
    }

    fn metadata_yaml(&self) -> Result<String> {
        #[derive(Serialize)]
        #[serde(rename_all = "kebab-case")]
        struct Metadata<'a> {
            instance_id: &'a str,
            local_hostname: &'a str,
        }

        serde_yaml::to_string(&Metadata {
            instance_id: &self.instance_id,
            local_hostname: &self.local_hostname,
        })
        .context("failed to serialize cloud-init meta-data")
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum FedoraInstallMirror {
    #[default]
    Official,
    Tuna,
}

#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstallJob {
    pub id: String,
    pub status: JobStatus,
    pub phase: String,
    pub cancel_requested: bool,
    pub request: FedoraInstallRequest,
    pub error: Option<String>,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ManagedResource {
    pub id: String,
    pub size_bytes: u64,
    pub virtual_size_bytes: Option<u64>,
    pub modified_at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum ManagedImageStatus {
    Ready,
    Invalid,
}

#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ManagedImage {
    pub id: String,
    pub size_bytes: u64,
    pub virtual_size_bytes: Option<u64>,
    pub modified_at_ms: Option<i64>,
    pub format: Option<DiskFormat>,
    pub backing_image_id: Option<String>,
    pub status: ManagedImageStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum ManagedIsoStatus {
    Ready,
    Invalid,
}

#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ManagedIso {
    pub id: String,
    pub size_bytes: u64,
    pub modified_at_ms: Option<i64>,
    pub status: ManagedIsoStatus,
}

pub enum IsoDeleteOutcome {
    Deleted,
    NotFound,
    InUse(String),
}

pub enum IsoPublishOutcome {
    Created(ManagedIso),
    Exists,
}

pub enum ImagePublishOutcome {
    Created(ManagedImage),
    Invalid(String),
    Conflict(String),
}

pub enum ImageCreateOutcome {
    Created(ManagedImage),
    Conflict(String),
}

pub enum ImageCloneOutcome {
    Created(ManagedImage),
    NotFound,
    InUse(String),
    Conflict(String),
}

pub enum ImageDeleteOutcome {
    Deleted,
    NotFound,
    InUse(String),
}

pub enum ImageResizeOutcome {
    Resized(ManagedImage),
    NotFound,
    InUse(String),
    Conflict(String),
}

pub const MAX_IMAGE_SIZE_BYTES: u64 = 16 * 1024 * 1024 * 1024 * 1024;

pub enum InstallJobCreateOutcome {
    Created(Box<InstallJob>),
    Conflict(String),
}

#[derive(Clone)]
struct JobStore {
    path: Arc<PathBuf>,
}

impl JobStore {
    fn open(path: PathBuf) -> Result<Self> {
        let store = Self {
            path: Arc::new(path),
        };
        let connection = store.connect()?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS install_jobs (
                 id TEXT PRIMARY KEY,
                 request_json TEXT NOT NULL,
                 status TEXT NOT NULL,
                 phase TEXT NOT NULL,
                 cancel_requested INTEGER NOT NULL DEFAULT 0,
                 error TEXT,
                 created_at_ms INTEGER NOT NULL,
                 started_at_ms INTEGER,
                 finished_at_ms INTEGER
             );",
        )?;
        connection.execute(
            "UPDATE install_jobs
             SET status = 'interrupted', phase = 'interrupted', finished_at_ms = ?1,
                 error = 'server stopped while the job was running'
             WHERE status = 'running'",
            [now_ms()],
        )?;
        Ok(store)
    }

    fn connect(&self) -> Result<Connection> {
        let connection = Connection::open(self.path.as_ref())
            .with_context(|| format!("failed to open job database {}", self.path.display()))?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(connection)
    }

    fn create(&self, request: &FedoraInstallRequest) -> Result<InstallJob> {
        let id = Uuid::new_v4().to_string();
        let request_json = serde_json::to_string(request)?;
        self.connect()?.execute(
            "INSERT INTO install_jobs
             (id, request_json, status, phase, created_at_ms)
             VALUES (?1, ?2, 'queued', 'queued', ?3)",
            params![id, request_json, now_ms()],
        )?;
        self.get(&id)?.context("new job disappeared")
    }

    fn get(&self, id: &str) -> Result<Option<InstallJob>> {
        self.connect()?
            .query_row(
                "SELECT id, request_json, status, phase, cancel_requested, error,
                        created_at_ms, started_at_ms, finished_at_ms
                 FROM install_jobs WHERE id = ?1",
                [id],
                row_to_job,
            )
            .optional()
            .map_err(Into::into)
    }

    fn list(&self) -> Result<Vec<InstallJob>> {
        let connection = self.connect()?;
        let mut statement = connection.prepare(
            "SELECT id, request_json, status, phase, cancel_requested, error,
                    created_at_ms, started_at_ms, finished_at_ms
             FROM install_jobs ORDER BY created_at_ms DESC",
        )?;
        statement
            .query_map([], row_to_job)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn queued_ids(&self) -> Result<Vec<String>> {
        let connection = self.connect()?;
        let mut statement = connection.prepare(
            "SELECT id FROM install_jobs WHERE status = 'queued' ORDER BY created_at_ms",
        )?;
        statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn active_media_users(&self, media_id: &str) -> Result<Vec<String>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|job| job.request.media_id == media_id && job.status.reserves_resources())
            .map(|job| job.id)
            .collect())
    }

    fn active_resource_user(&self, vm_name: &str, image_ids: &[String]) -> Result<Option<String>> {
        Ok(self
            .list()?
            .into_iter()
            .find(|job| {
                job.status.reserves_resources()
                    && (job.request.name == vm_name || image_ids.contains(&job.request.image_id))
            })
            .map(|job| job.id))
    }

    fn claim(&self, id: &str) -> Result<Option<FedoraInstallRequest>> {
        let connection = self.connect()?;
        let changed = connection.execute(
            "UPDATE install_jobs SET status = 'running', phase = 'planning', started_at_ms = ?2
             WHERE id = ?1 AND status = 'queued' AND cancel_requested = 0",
            params![id, now_ms()],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let json: String = connection.query_row(
            "SELECT request_json FROM install_jobs WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?;
        Ok(Some(serde_json::from_str(&json)?))
    }

    fn set_phase(&self, id: &str, phase: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE install_jobs SET phase = ?2 WHERE id = ?1 AND status = 'running'",
            params![id, phase],
        )?;
        Ok(())
    }

    fn finish(&self, id: &str, status: JobStatus, error: Option<&str>) -> Result<()> {
        self.connect()?.execute(
            "UPDATE install_jobs SET status = ?2, phase = ?2, error = ?3, finished_at_ms = ?4
             WHERE id = ?1",
            params![id, status.as_str(), error, now_ms()],
        )?;
        Ok(())
    }

    fn request_cancel(&self, id: &str) -> Result<Option<InstallJob>> {
        let connection = self.connect()?;
        connection.execute(
            "UPDATE install_jobs
             SET cancel_requested = 1,
                  status = CASE WHEN status IN ('queued', 'interrupted') THEN 'cancelled' ELSE status END,
                  phase = CASE WHEN status IN ('queued', 'interrupted') THEN 'cancelled' ELSE phase END,
                  finished_at_ms = CASE WHEN status IN ('queued', 'interrupted') THEN ?2 ELSE finished_at_ms END
              WHERE id = ?1 AND status IN ('queued', 'running', 'interrupted')",
            params![id, now_ms()],
        )?;
        drop(connection);
        self.get(id)
    }
}

fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<InstallJob> {
    let request_json: String = row.get(1)?;
    let status: String = row.get(2)?;
    let request = serde_json::from_str(&request_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            request_json.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let status = JobStatus::parse(&status).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            status.len(),
            rusqlite::types::Type::Text,
            error.into(),
        )
    })?;
    Ok(InstallJob {
        id: row.get(0)?,
        request,
        status,
        phase: row.get(3)?,
        cancel_requested: row.get(4)?,
        error: row.get(5)?,
        created_at_ms: row.get(6)?,
        started_at_ms: row.get(7)?,
        finished_at_ms: row.get(8)?,
    })
}

#[derive(Clone)]
pub struct JobService {
    pub(crate) runs: crate::runs::RunStore,
    store: JobStore,
    sender: Sender<String>,
    controls: Arc<Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>>,
    roots: Arc<JobRoots>,
    resource_lock: Arc<Mutex<()>>,
}

#[derive(Clone)]
pub struct JobRoots {
    pub state: PathBuf,
    pub images: PathBuf,
    pub media: PathBuf,
    pub logs: PathBuf,
    pub connect_uri: String,
}

impl JobService {
    pub fn start(roots: JobRoots) -> Result<Self> {
        std::fs::create_dir_all(&roots.state)?;
        let runs = crate::runs::RunStore::open(&roots.state)?;
        prepare_roots(&roots)?;
        let roots = Arc::new(roots);
        let store = JobStore::open(roots.state.join("jobs.sqlite3"))?;
        let (sender, receiver) = mpsc::channel::<String>();
        let controls = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let worker_store = store.clone();
        let worker_controls = controls.clone();
        let worker_roots = roots.clone();
        std::thread::Builder::new()
            .name("qtr-install-worker".to_string())
            .spawn(move || {
                while let Ok(id) = receiver.recv() {
                    run_job(&worker_store, &worker_controls, &worker_roots, &id);
                }
            })
            .context("failed to start install worker")?;
        let service = Self {
            runs,
            store,
            sender,
            controls,
            roots,
            resource_lock: Arc::new(Mutex::new(())),
        };
        for id in service.store.queued_ids()? {
            service.sender.send(id)?;
        }
        Ok(service)
    }

    pub fn create<F>(
        &self,
        request: FedoraInstallRequest,
        vm_exists: F,
    ) -> Result<InstallJobCreateOutcome>
    where
        F: FnOnce(&str) -> Result<bool>,
    {
        let _guard = self.lock_resources()?;
        request.validate()?;
        self.resolve_media(&request.media_id)?;
        if let Some(job_id) = self
            .store
            .active_resource_user(&request.name, std::slice::from_ref(&request.image_id))?
        {
            return Ok(InstallJobCreateOutcome::Conflict(format!(
                "VM name or image is reserved by automated install job {job_id}"
            )));
        }
        if vm_exists(&request.name)? {
            return Ok(InstallJobCreateOutcome::Conflict(format!(
                "VM {:?} already exists",
                request.name
            )));
        }
        match std::fs::symlink_metadata(self.roots.images.join(&request.image_id)) {
            Ok(_) => {
                return Ok(InstallJobCreateOutcome::Conflict(format!(
                    "image {:?} already exists",
                    request.image_id
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let job = self.store.create(&request)?;
        self.sender.send(job.id.clone())?;
        Ok(InstallJobCreateOutcome::Created(Box::new(job)))
    }

    pub fn get(&self, id: &str) -> Result<Option<InstallJob>> {
        self.store.get(id)
    }

    pub fn list(&self) -> Result<Vec<InstallJob>> {
        self.store.list()
    }

    pub fn cancel(&self, id: &str) -> Result<Option<InstallJob>> {
        let job = self.store.request_cancel(id)?;
        if let Ok(controls) = self.controls.lock()
            && let Some(control) = controls.get(id)
        {
            control.store(true, Ordering::Relaxed);
        }
        Ok(job)
    }

    pub fn list_images(&self) -> Result<Vec<ManagedImage>> {
        list_images(&self.roots.images)
    }

    pub fn list_media(&self) -> Result<Vec<ManagedIso>> {
        list_isos(&self.roots.media)
    }

    pub fn resolve_image(&self, id: &str) -> Result<PathBuf> {
        resolve_resource(&self.roots.images, id, "image")
    }

    pub fn image_root(&self) -> &Path {
        &self.roots.images
    }

    pub fn inspect_image(&self, id: &str) -> Result<ManagedImage> {
        validate_existing_image_id(id)?;
        image_from_path(id, &self.resolve_image(id)?)
    }

    pub fn resolve_media(&self, id: &str) -> Result<PathBuf> {
        resolve_resource(&self.roots.media, id, "media")
    }

    pub fn inspect_iso(&self, id: &str) -> Result<ManagedIso> {
        validate_iso_id(id)?;
        iso_from_path(id, &self.resolve_media(id)?)
    }

    pub fn media_root(&self) -> &Path {
        &self.roots.media
    }

    pub fn active_media_users(&self, id: &str) -> Result<Vec<String>> {
        self.store.active_media_users(id)
    }

    pub fn managed_media_id(&self, path: &Path) -> Result<Option<String>> {
        let root = self.roots.media.canonicalize().with_context(|| {
            format!(
                "failed to resolve managed media root {}",
                self.roots.media.display()
            )
        })?;
        let Ok(path) = path.canonicalize() else {
            return Ok(None);
        };
        if path.parent() != Some(root.as_path()) {
            return Ok(None);
        }
        Ok(path
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::to_owned))
    }

    pub fn validate_image_id(&self, id: &str, format: DiskFormat) -> Result<()> {
        validate_image_id(id, format)
    }

    pub fn image_format_for_id(&self, id: &str) -> Result<DiskFormat> {
        image_format_for_id(id)
    }

    pub fn validate_existing_image_id(&self, id: &str) -> Result<()> {
        validate_existing_image_id(id)
    }

    pub fn validate_image_size(&self, size_bytes: u64) -> Result<()> {
        validate_image_size(size_bytes)
    }

    pub fn create_image(
        &self,
        id: &str,
        format: DiskFormat,
        size_bytes: u64,
    ) -> Result<ImageCreateOutcome> {
        let _guard = self.lock_resources()?;
        validate_image_id(id, format)?;
        validate_image_size(size_bytes)?;
        if let Some(job_id) = self.store.active_resource_user("", &[id.to_string()])? {
            return Ok(ImageCreateOutcome::Conflict(format!(
                "image is reserved by automated install job {job_id}"
            )));
        }
        let destination = self.roots.images.join(id);
        match std::fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Ok(ImageCreateOutcome::Conflict(format!(
                    "image {id:?} already exists"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let staging = self
            .roots
            .images
            .join(".uploads")
            .join(format!("{}.partial", Uuid::new_v4()));
        let result = (|| {
            disk::create_image(&staging, format, &size_bytes.to_string())?;
            match std::fs::hard_link(&staging, &destination) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Ok(ImageCreateOutcome::Conflict(format!(
                        "image {id:?} already exists"
                    )));
                }
                Err(error) => return Err(error.into()),
            }
            let image = image_from_path(id, &destination)?;
            Ok(ImageCreateOutcome::Created(image))
        })();
        remove_staging_file(&staging);
        result
    }

    pub fn clone_image<F>(
        &self,
        source_id: &str,
        destination_id: &str,
        source_vm_users: F,
    ) -> Result<ImageCloneOutcome>
    where
        F: FnOnce(&Path) -> Result<Vec<String>>,
    {
        self.clone_image_observed(source_id, destination_id, source_vm_users, |_| Ok(()))
    }

    pub(crate) fn clone_image_observed<F, O>(
        &self,
        source_id: &str,
        destination_id: &str,
        source_vm_users: F,
        observe: O,
    ) -> Result<ImageCloneOutcome>
    where
        F: FnOnce(&Path) -> Result<Vec<String>>,
        O: FnOnce(&Path) -> Result<()>,
    {
        let _guard = self.lock_resources()?;
        validate_existing_image_id(source_id)?;
        let destination_format = image_format_for_id(destination_id)?;

        let source = self.roots.images.join(source_id);
        match std::fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => bail!("image {source_id:?} is not a regular file"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ImageCloneOutcome::NotFound);
            }
            Err(error) => return Err(error.into()),
        }
        if let Some(job_id) = self.active_image_user(source_id)? {
            return Ok(ImageCloneOutcome::InUse(format!(
                "backing image is reserved by automated install job {job_id}"
            )));
        }
        if let Some(vm_name) = source_vm_users(&source)?.into_iter().next() {
            return Ok(ImageCloneOutcome::InUse(format!(
                "backing image is attached to VM {vm_name}"
            )));
        }
        let source_image = image_from_path(source_id, &source)?;
        let Some(source_format) = source_image.format else {
            return Ok(ImageCloneOutcome::Conflict(format!(
                "backing image {source_id:?} is not a valid disk"
            )));
        };

        if let Some(job_id) = self.active_image_user(destination_id)? {
            return Ok(ImageCloneOutcome::Conflict(format!(
                "destination image is reserved by automated install job {job_id}"
            )));
        }
        let destination = self.roots.images.join(destination_id);
        match std::fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Ok(ImageCloneOutcome::Conflict(format!(
                    "image {destination_id:?} already exists"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let backing_file = source
            .canonicalize()
            .with_context(|| format!("failed to resolve backing image {}", source.display()))?;
        let staging = self
            .roots
            .images
            .join(".uploads")
            .join(format!("{}.partial", Uuid::new_v4()));
        let result = (|| {
            match destination_format {
                DiskFormat::Qcow2 => disk::create_overlay(&staging, &backing_file, source_format)?,
                DiskFormat::Raw => {
                    if source_format != DiskFormat::Raw {
                        return Ok(ImageCloneOutcome::Conflict(
                            "raw reflink clones require a raw source image".to_string(),
                        ));
                    }
                    if let Err(error) = disk::reflink_raw(&backing_file, &staging) {
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::Unsupported | std::io::ErrorKind::CrossesDevices
                        ) {
                            return Ok(ImageCloneOutcome::Conflict(
                                "raw clones require reflink support on the same filesystem"
                                    .to_string(),
                            ));
                        }
                        return Err(error.into());
                    }
                }
            }
            observe(&staging)?;
            match std::fs::hard_link(&staging, &destination) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Ok(ImageCloneOutcome::Conflict(format!(
                        "image {destination_id:?} already exists"
                    )));
                }
                Err(error) => return Err(error.into()),
            }
            let image = image_from_path(destination_id, &destination)?;
            Ok(ImageCloneOutcome::Created(image))
        })();
        remove_staging_file(&staging);
        result
    }

    pub fn active_install_user(
        &self,
        vm_name: &str,
        image_ids: &[String],
    ) -> Result<Option<String>> {
        self.store.active_resource_user(vm_name, image_ids)
    }

    #[cfg(test)]
    pub(crate) fn create_install_reservation_for_test(
        &self,
        request: &FedoraInstallRequest,
    ) -> Result<InstallJob> {
        self.store.create(request)
    }

    pub fn active_image_user(&self, id: &str) -> Result<Option<String>> {
        self.store.active_resource_user("", &[id.to_string()])
    }

    pub fn managed_image_dependents(&self, id: &str) -> Result<Vec<String>> {
        validate_existing_image_id(id)?;
        let path = self.resolve_image(id)?;
        dependent_image_ids(&self.roots.images, &path)
    }

    pub fn delete_image<F>(&self, id: &str, vm_users: F) -> Result<ImageDeleteOutcome>
    where
        F: FnOnce(&Path) -> Result<Vec<String>>,
    {
        self.delete_image_checked(id, vm_users, || Ok(()))
    }

    pub(crate) fn delete_image_checked<F, C>(
        &self,
        id: &str,
        vm_users: F,
        check: C,
    ) -> Result<ImageDeleteOutcome>
    where
        F: FnOnce(&Path) -> Result<Vec<String>>,
        C: FnOnce() -> Result<()>,
    {
        let _guard = self.lock_resources()?;
        check()?;
        validate_existing_image_id(id)?;
        let path = self.roots.images.join(id);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ImageDeleteOutcome::NotFound);
            }
            Err(error) => return Err(error.into()),
        };
        if !metadata.file_type().is_file() {
            bail!("image {id:?} is not a regular file");
        }
        if let Some(job_id) = self.active_image_user(id)? {
            return Ok(ImageDeleteOutcome::InUse(format!(
                "image is reserved by automated install job {job_id}"
            )));
        }
        if let Some(dependent_id) = dependent_image_ids(&self.roots.images, &path)?
            .into_iter()
            .next()
        {
            return Ok(ImageDeleteOutcome::InUse(format!(
                "image is the backing image for managed overlay {dependent_id}"
            )));
        }
        if let Some(vm_name) = vm_users(&path)?.into_iter().next() {
            return Ok(ImageDeleteOutcome::InUse(format!(
                "image is attached to VM {vm_name}"
            )));
        }
        std::fs::remove_file(path)?;
        Ok(ImageDeleteOutcome::Deleted)
    }

    pub fn resize_image<F>(
        &self,
        id: &str,
        size_bytes: u64,
        active_vm_user: F,
    ) -> Result<ImageResizeOutcome>
    where
        F: FnOnce(&Path) -> Result<Option<String>>,
    {
        let _guard = self.lock_resources()?;
        validate_existing_image_id(id)?;
        validate_image_size(size_bytes)?;
        let path = self.roots.images.join(id);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => bail!("image {id:?} is not a regular file"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ImageResizeOutcome::NotFound);
            }
            Err(error) => return Err(error.into()),
        }
        if let Some(job_id) = self.active_image_user(id)? {
            return Ok(ImageResizeOutcome::InUse(format!(
                "image is reserved by automated install job {job_id}"
            )));
        }
        if let Some(dependent_id) = dependent_image_ids(&self.roots.images, &path)?
            .into_iter()
            .next()
        {
            return Ok(ImageResizeOutcome::InUse(format!(
                "image is the backing image for managed overlay {dependent_id}"
            )));
        }
        if let Some(vm_name) = active_vm_user(&path)? {
            return Ok(ImageResizeOutcome::InUse(format!(
                "image is attached to active VM {vm_name}"
            )));
        }
        let image = image_from_path(id, &path)?;
        let (Some(format), Some(current_size)) = (image.format, image.virtual_size_bytes) else {
            return Ok(ImageResizeOutcome::Conflict(
                "image format could not be verified".to_string(),
            ));
        };
        if size_bytes < current_size {
            return Ok(ImageResizeOutcome::Conflict(format!(
                "refusing to shrink image from {current_size} to {size_bytes} bytes"
            )));
        }
        if size_bytes > current_size {
            disk::resize_image(&path, format, size_bytes)?;
        }
        Ok(ImageResizeOutcome::Resized(image_from_path(id, &path)?))
    }

    pub fn managed_image_ids<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<Vec<String>> {
        let root = self.roots.images.canonicalize().with_context(|| {
            format!(
                "failed to resolve managed image root {}",
                self.roots.images.display()
            )
        })?;
        let mut ids = Vec::new();
        for path in paths {
            let Ok(path) = path.canonicalize() else {
                continue;
            };
            if path.parent() != Some(root.as_path()) {
                continue;
            }
            if let Some(id) = path.file_name().and_then(|value| value.to_str()) {
                ids.push(id.to_string());
            }
        }
        Ok(ids)
    }

    pub fn create_image_staging_path(&self) -> Result<PathBuf> {
        let directory = self.roots.images.join(".uploads");
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("failed to create {}", directory.display()))?;
        Ok(directory.join(format!("{}.partial", Uuid::new_v4())))
    }

    pub fn publish_image(
        &self,
        id: &str,
        expected_format: DiskFormat,
        staging: &Path,
    ) -> Result<ImagePublishOutcome> {
        let _guard = self.lock_resources()?;
        validate_image_id(id, expected_format)?;
        if let Some(job_id) = self.active_image_user(id)? {
            return Ok(ImagePublishOutcome::Conflict(format!(
                "image is reserved by automated install job {job_id}"
            )));
        }

        let info = match disk::image_info(staging) {
            Ok(info) => info,
            Err(_) => {
                return Ok(ImagePublishOutcome::Invalid(format!(
                    "uploaded image {id:?} is not a valid disk"
                )));
            }
        };
        if info.format != expected_format {
            return Ok(ImagePublishOutcome::Invalid(format!(
                "uploaded image format is {}, but image ID {id:?} requires {}",
                info.format.as_qemu_arg(),
                expected_format.as_qemu_arg()
            )));
        }
        if info.backing_file.is_some() {
            return Ok(ImagePublishOutcome::Invalid(
                "uploaded image must not reference an external backing file".to_string(),
            ));
        }
        if info.external_data_file.is_some() {
            return Ok(ImagePublishOutcome::Invalid(
                "uploaded image must not reference an external data file".to_string(),
            ));
        }
        if let Err(error) = validate_image_size(info.virtual_size_bytes) {
            return Ok(ImagePublishOutcome::Invalid(error.to_string()));
        }

        let destination = self.roots.images.join(id);
        match std::fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Ok(ImagePublishOutcome::Conflict(format!(
                    "image {id:?} already exists"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        std::fs::set_permissions(staging, std::fs::Permissions::from_mode(0o660))
            .with_context(|| format!("failed to set image permissions for {id:?}"))?;
        match std::fs::hard_link(staging, &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(ImagePublishOutcome::Conflict(format!(
                    "image {id:?} already exists"
                )));
            }
            Err(error) => return Err(error.into()),
        }
        let image = match image_from_path(id, &destination) {
            Ok(image) => image,
            Err(error) => {
                let _ = std::fs::remove_file(&destination);
                return Err(error);
            }
        };
        if let Err(error) = std::fs::remove_file(staging) {
            let _ = std::fs::remove_file(&destination);
            return Err(error.into());
        }
        Ok(ImagePublishOutcome::Created(image))
    }

    pub fn create_cloud_init_seed(
        &self,
        request: &CloudInitSeedRequest,
    ) -> Result<IsoPublishOutcome> {
        self.create_cloud_init_seed_observed(request, |_| Ok(()))
    }

    pub(crate) fn create_cloud_init_seed_observed(
        &self,
        request: &CloudInitSeedRequest,
        observe: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<IsoPublishOutcome> {
        request.validate()?;
        let builder = which::which("genisoimage").context(
            "genisoimage is required to create cloud-init seed ISOs; install the genisoimage package",
        )?;
        self.build_cloud_init_seed(request, &builder, CLOUD_INIT_BUILDER_TIMEOUT, observe)
    }

    #[cfg(test)]
    fn create_cloud_init_seed_with_builder(
        &self,
        request: &CloudInitSeedRequest,
        builder: &Path,
    ) -> Result<IsoPublishOutcome> {
        self.create_cloud_init_seed_with_builder_timeout(
            request,
            builder,
            CLOUD_INIT_BUILDER_TIMEOUT,
        )
    }

    #[cfg(test)]
    fn create_cloud_init_seed_with_builder_timeout(
        &self,
        request: &CloudInitSeedRequest,
        builder: &Path,
        timeout: Duration,
    ) -> Result<IsoPublishOutcome> {
        self.build_cloud_init_seed(request, builder, timeout, |_| Ok(()))
    }

    fn build_cloud_init_seed(
        &self,
        request: &CloudInitSeedRequest,
        builder: &Path,
        timeout: Duration,
        observe: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<IsoPublishOutcome> {
        request.validate()?;
        let uploads = self.roots.media.join(".uploads");
        std::fs::create_dir_all(&uploads)
            .with_context(|| format!("failed to create {}", uploads.display()))?;
        let source_directory = uploads.join(format!("cloud-init-{}", Uuid::new_v4()));
        DirBuilder::new()
            .mode(0o700)
            .create(&source_directory)
            .with_context(|| {
                format!(
                    "failed to create cloud-init staging directory {}",
                    source_directory.display()
                )
            })?;
        let _source_guard = TemporaryDirectory(source_directory.clone());

        write_private_file(&source_directory.join("user-data"), &request.user_data)?;
        write_private_file(
            &source_directory.join("meta-data"),
            &request.metadata_yaml()?,
        )?;
        let mut source_names = vec!["user-data", "meta-data"];
        if let Some(network_config) = &request.network_config {
            write_private_file(&source_directory.join("network-config"), network_config)?;
            source_names.push("network-config");
        }
        if let Some(vendor_data) = &request.vendor_data {
            write_private_file(&source_directory.join("vendor-data"), vendor_data)?;
            source_names.push("vendor-data");
        }

        let staging = source_directory.join("seed.iso");
        let mut command = Command::new(builder);
        command
            .current_dir(&source_directory)
            .args([
                "-quiet",
                "-output",
                "seed.iso",
                "-volid",
                "cidata",
                "-rational-rock",
                "-joliet",
            ])
            .args(&source_names);
        run_builder_with_timeout(&mut command, builder, timeout)?;
        if !staging.is_file() {
            bail!(
                "ISO builder {} did not create {}",
                builder.display(),
                staging.display()
            );
        }

        self.publish_iso_observed(&request.id, &staging, observe)
    }

    pub fn create_iso_staging_path(&self) -> Result<PathBuf> {
        let directory = self.roots.media.join(".uploads");
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("failed to create {}", directory.display()))?;
        Ok(directory.join(format!("{}.partial", Uuid::new_v4())))
    }

    pub fn validate_iso_id(&self, id: &str) -> Result<()> {
        validate_iso_id(id)
    }

    pub fn publish_iso(&self, id: &str, staging: &Path) -> Result<IsoPublishOutcome> {
        self.publish_iso_observed(id, staging, |_| Ok(()))
    }

    fn publish_iso_observed(
        &self,
        id: &str,
        staging: &Path,
        observe: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<IsoPublishOutcome> {
        let _guard = self.lock_resources()?;
        validate_iso_id(id)?;
        let staged_iso = iso_from_path(id, staging)?;
        if staged_iso.status != ManagedIsoStatus::Ready {
            bail!("ISO {id:?} is not a valid ISO9660 image");
        }
        File::open(staging)
            .with_context(|| format!("failed to open staged ISO {id:?}"))?
            .sync_all()
            .with_context(|| format!("failed to sync staged ISO {id:?}"))?;
        std::fs::set_permissions(staging, std::fs::Permissions::from_mode(0o660))
            .with_context(|| format!("failed to set ISO permissions for {id:?}"))?;

        let destination = self.roots.media.join(id);
        match std::fs::symlink_metadata(&destination) {
            Ok(_) => return Ok(IsoPublishOutcome::Exists),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        observe(staging)?;
        match std::fs::hard_link(staging, &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(IsoPublishOutcome::Exists);
            }
            Err(error) => return Err(error.into()),
        }
        let iso = match iso_from_path(id, &destination) {
            Ok(iso) => iso,
            Err(error) => {
                let _ = std::fs::remove_file(&destination);
                return Err(error);
            }
        };
        if let Err(error) = sync_directory(&self.roots.media) {
            let _ = std::fs::remove_file(&destination);
            let _ = sync_directory(&self.roots.media);
            return Err(error);
        }
        if let Err(error) = std::fs::remove_file(staging) {
            let _ = std::fs::remove_file(&destination);
            let _ = sync_directory(&self.roots.media);
            return Err(error.into());
        }
        if let Some(parent) = staging.parent() {
            sync_directory(parent)?;
        }
        Ok(IsoPublishOutcome::Created(iso))
    }

    pub fn delete_iso<F>(&self, id: &str, vm_users: F) -> Result<IsoDeleteOutcome>
    where
        F: FnOnce(&Path) -> Result<Vec<String>>,
    {
        self.delete_iso_checked(id, vm_users, || Ok(()))
    }

    pub(crate) fn delete_iso_checked<F, C>(
        &self,
        id: &str,
        vm_users: F,
        check: C,
    ) -> Result<IsoDeleteOutcome>
    where
        F: FnOnce(&Path) -> Result<Vec<String>>,
        C: FnOnce() -> Result<()>,
    {
        let _guard = self.lock_resources()?;
        check()?;
        validate_iso_id(id)?;
        let path = self.roots.media.join(id);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(IsoDeleteOutcome::NotFound);
            }
            Err(error) => return Err(error.into()),
        };
        if !metadata.file_type().is_file() {
            bail!("ISO {id:?} is not a regular file");
        }
        if let Some(job_id) = self.store.active_media_users(id)?.into_iter().next() {
            return Ok(IsoDeleteOutcome::InUse(format!(
                "ISO is referenced by automated install job {job_id}"
            )));
        }
        if let Some(vm_name) = vm_users(&path)?.into_iter().next() {
            return Ok(IsoDeleteOutcome::InUse(format!(
                "ISO is attached to VM {vm_name}"
            )));
        }
        std::fs::remove_file(path)?;
        Ok(IsoDeleteOutcome::Deleted)
    }

    pub fn with_resource_lock<T, E>(
        &self,
        operation: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<anyhow::Error>,
    {
        let _guard = self.lock_resources().map_err(E::from)?;
        operation()
    }

    pub fn serial_log_path(&self, vm_name: &str) -> Result<PathBuf> {
        validate_id(vm_name, "VM name")?;
        Ok(self.roots.logs.join(format!("{vm_name}.serial.log")))
    }

    fn lock_resources(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.resource_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("resource operation lock poisoned"))
    }
}

fn run_job(
    store: &JobStore,
    controls: &Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>,
    roots: &JobRoots,
    id: &str,
) {
    let result = (|| -> Result<()> {
        let cancelled = Arc::new(AtomicBool::new(false));
        controls
            .lock()
            .map_err(|_| anyhow::anyhow!("install control lock poisoned"))?
            .insert(id.to_string(), cancelled.clone());
        let Some(request) = store.claim(id)? else {
            controls.lock().unwrap().remove(id);
            return Ok(());
        };
        let phase_store = store.clone();
        let phase_id = id.to_string();
        let control = InstallControl::new(cancelled.clone(), move |phase| {
            if let Err(error) = phase_store.set_phase(&phase_id, phase) {
                tracing::error!(%error, job_id = %phase_id, "failed to persist install phase");
            }
        });
        let args = match resolve_request(roots, id, &request) {
            Ok(args) => args,
            Err(error) => {
                controls.lock().unwrap().remove(id);
                return Err(error);
            }
        };
        let key_path = args.ssh_key.clone();
        let install_result = installer::install_fedora_with_control(args, &control);
        let _ = std::fs::remove_file(key_path);
        controls.lock().unwrap().remove(id);
        match install_result {
            Ok(()) => store.finish(id, JobStatus::Succeeded, None)?,
            Err(error) if cancelled.load(Ordering::Relaxed) => {
                store.finish(id, JobStatus::Cancelled, Some(&format!("{error:#}")))?
            }
            Err(error) => store.finish(id, JobStatus::Failed, Some(&format!("{error:#}")))?,
        }
        Ok(())
    })();
    if let Err(error) = result {
        tracing::error!(%error, job_id = id, "install worker failed");
        let _ = store.finish(id, JobStatus::Failed, Some(&format!("{error:#}")));
    }
}

fn resolve_request(
    roots: &JobRoots,
    id: &str,
    request: &FedoraInstallRequest,
) -> Result<VmInstallFedoraArgs> {
    let ssh_key = roots.state.join("jobs").join(format!("{id}.pub"));
    std::fs::write(&ssh_key, format!("{}\n", request.ssh_authorized_key.trim()))?;
    Ok(VmInstallFedoraArgs {
        name: request.name.clone(),
        iso: resolve_resource(&roots.media, &request.media_id, "ISO")?,
        disk: roots.images.join(&request.image_id),
        disk_size: request.disk_size.clone(),
        output: roots
            .state
            .join("vms")
            .join(format!("{}.yaml", request.name)),
        serial_log: Some(roots.logs.join(format!("{}.serial.log", request.name))),
        install_log: Some(roots.logs.join(format!("{}.install.log", request.name))),
        ssh_key,
        memory_mib: request.memory_mib,
        vcpus: request.vcpus,
        network: request.network.clone(),
        hostname: request.hostname.clone(),
        mirror: match request.mirror {
            FedoraInstallMirror::Official => FedoraMirror::Official,
            FedoraInstallMirror::Tuna => FedoraMirror::Tuna,
        },
        timeout_secs: request.timeout_secs,
        verify_timeout_secs: request.verify_timeout_secs,
        connect_uri: roots.connect_uri.clone(),
        dry_run: false,
        keep_failed: request.keep_failed,
    })
}

fn prepare_roots(roots: &JobRoots) -> Result<()> {
    for path in [
        roots.state.as_path(),
        roots.images.as_path(),
        roots.logs.as_path(),
        roots.media.as_path(),
        roots.state.join("jobs").as_path(),
        roots.state.join("vms").as_path(),
        roots.images.join(".uploads").as_path(),
        roots.media.join(".uploads").as_path(),
    ] {
        std::fs::create_dir_all(path)
            .with_context(|| format!("failed to create {}", path.display()))?;
    }
    cleanup_staging(&roots.media.join(".uploads"))?;
    cleanup_staging(&roots.images.join(".uploads"))?;
    Ok(())
}

fn list_images(root: &Path) -> Result<Vec<ManagedImage>> {
    let mut images = Vec::new();
    for entry in std::fs::read_dir(root)
        .with_context(|| format!("failed to read image root {}", root.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        images.push(image_from_path(&id, &entry.path())?);
    }
    images.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(images)
}

fn list_isos(root: &Path) -> Result<Vec<ManagedIso>> {
    let mut isos = Vec::new();
    for entry in std::fs::read_dir(root)
        .with_context(|| format!("failed to read media root {}", root.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        isos.push(iso_from_path(&id, &entry.path())?);
    }
    isos.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(isos)
}

fn iso_from_path(id: &str, path: &Path) -> Result<ManagedIso> {
    let resource = resource_from_path(id, path)?;
    let status = (|| -> std::io::Result<bool> {
        use std::io::{Read, Seek};

        let mut file = std::fs::File::open(path)?;
        file.seek(std::io::SeekFrom::Start(32_769))?;
        let mut signature = [0_u8; 5];
        file.read_exact(&mut signature)?;
        Ok(&signature == b"CD001")
    })()
    .is_ok_and(|valid| valid);
    Ok(ManagedIso {
        id: resource.id,
        size_bytes: resource.size_bytes,
        modified_at_ms: resource.modified_at_ms,
        status: if status {
            ManagedIsoStatus::Ready
        } else {
            ManagedIsoStatus::Invalid
        },
    })
}

fn image_from_path(id: &str, path: &Path) -> Result<ManagedImage> {
    let resource = resource_from_path(id, path)?;
    let info = disk::image_info(path).ok().filter(|info| {
        let id = id.to_ascii_lowercase();
        match info.format {
            DiskFormat::Raw => id.ends_with(".raw"),
            DiskFormat::Qcow2 => id.ends_with(".qcow2"),
        }
    });
    let backing_image_id = info.as_ref().and_then(|info| {
        info.backing_file
            .as_deref()
            .and_then(|backing_file| managed_backing_image_id(path, backing_file))
    });
    Ok(ManagedImage {
        id: resource.id,
        size_bytes: resource.size_bytes,
        virtual_size_bytes: info.as_ref().map(|info| info.virtual_size_bytes),
        modified_at_ms: resource.modified_at_ms,
        format: info.as_ref().map(|info| info.format),
        backing_image_id,
        status: if info.is_some() {
            ManagedImageStatus::Ready
        } else {
            ManagedImageStatus::Invalid
        },
    })
}

fn managed_backing_image_id(image_path: &Path, backing_file: &Path) -> Option<String> {
    let image_root = image_path.parent()?.canonicalize().ok()?;
    let backing_file = resolve_backing_file(image_path, backing_file)
        .canonicalize()
        .ok()?;
    if backing_file.parent() != Some(image_root.as_path()) {
        return None;
    }
    backing_file
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

fn dependent_image_ids(root: &Path, backing_file: &Path) -> Result<Vec<String>> {
    let backing_file = backing_file
        .canonicalize()
        .with_context(|| format!("failed to resolve backing image {}", backing_file.display()))?;
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(root)
        .with_context(|| format!("failed to read image root {}", root.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if path.canonicalize().ok().as_ref() == Some(&backing_file) {
            continue;
        }
        let is_qcow2_candidate = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("qcow2"));
        let info = match disk::image_info(&path) {
            Ok(info) => info,
            Err(error) if is_qcow2_candidate => {
                return Err(error).with_context(|| {
                    format!(
                        "cannot verify whether managed qcow2 image {} depends on {}",
                        path.display(),
                        backing_file.display()
                    )
                });
            }
            Err(_) => continue,
        };
        if is_qcow2_candidate && info.format != DiskFormat::Qcow2 {
            bail!(
                "cannot verify whether managed qcow2 image {} depends on {}: image format is not qcow2",
                path.display(),
                backing_file.display()
            );
        }
        let Some(candidate) = info.backing_file.as_deref() else {
            continue;
        };
        if resolve_backing_file(&path, candidate)
            .canonicalize()
            .ok()
            .as_ref()
            == Some(&backing_file)
            && let Some(id) = entry.file_name().to_str()
        {
            ids.push(id.to_string());
        }
    }
    ids.sort();
    Ok(ids)
}

fn resolve_backing_file(image_path: &Path, backing_file: &Path) -> PathBuf {
    if backing_file.is_absolute() {
        backing_file.to_path_buf()
    } else {
        image_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(backing_file)
    }
}

fn resolve_resource(root: &Path, id: &str, kind: &str) -> Result<PathBuf> {
    validate_id(id, &format!("{kind} ID"))?;
    let path = root.join(id);
    let metadata = path
        .symlink_metadata()
        .with_context(|| format!("{kind} {id:?} does not exist"))?;
    if !metadata.file_type().is_file() {
        bail!("{kind} {id:?} is not a regular file");
    }
    Ok(path)
}

fn validate_iso_id(id: &str) -> Result<()> {
    validate_id(id, "ISO ID")?;
    if id.len() > 255 {
        bail!("ISO ID must not exceed 255 bytes");
    }
    if id.starts_with('.') {
        bail!("ISO ID must not start with a dot");
    }
    if !id.to_ascii_lowercase().ends_with(".iso") {
        bail!("ISO ID must end with .iso");
    }
    Ok(())
}

fn validate_image_id(id: &str, format: DiskFormat) -> Result<()> {
    validate_id(id, "image ID")?;
    if id.len() > 255 {
        bail!("image ID must not exceed 255 bytes");
    }
    if id.starts_with('.') {
        bail!("image ID must not start with a dot");
    }
    let extension = match format {
        DiskFormat::Raw => ".raw",
        DiskFormat::Qcow2 => ".qcow2",
    };
    if !id.to_ascii_lowercase().ends_with(extension) {
        bail!(
            "{} image ID must end with {extension}",
            format.as_qemu_arg()
        );
    }
    Ok(())
}

fn image_format_for_id(id: &str) -> Result<DiskFormat> {
    validate_existing_image_id(id)?;
    if id.to_ascii_lowercase().ends_with(".raw") {
        Ok(DiskFormat::Raw)
    } else {
        Ok(DiskFormat::Qcow2)
    }
}

fn validate_existing_image_id(id: &str) -> Result<()> {
    validate_id(id, "image ID")?;
    if id.len() > 255 {
        bail!("image ID must not exceed 255 bytes");
    }
    if id.starts_with('.') {
        bail!("image ID must not start with a dot");
    }
    let id = id.to_ascii_lowercase();
    if !id.ends_with(".raw") && !id.ends_with(".qcow2") {
        bail!("image ID must end with .raw or .qcow2");
    }
    Ok(())
}

fn validate_image_size(size_bytes: u64) -> Result<()> {
    if size_bytes == 0 {
        bail!("image size must be greater than zero");
    }
    if size_bytes > MAX_IMAGE_SIZE_BYTES {
        bail!("image size must not exceed {MAX_IMAGE_SIZE_BYTES} bytes");
    }
    Ok(())
}

fn resource_from_path(id: &str, path: &Path) -> Result<ManagedResource> {
    let metadata = path.symlink_metadata()?;
    if !metadata.file_type().is_file() {
        bail!("resource {id:?} is not a regular file");
    }
    let modified_at_ms = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .and_then(|value| value.as_millis().try_into().ok());
    Ok(ManagedResource {
        id: id.to_string(),
        size_bytes: metadata.len(),
        virtual_size_bytes: None,
        modified_at_ms,
    })
}

struct TemporaryDirectory(PathBuf);

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let parent = self.0.parent().map(Path::to_path_buf);
        if std::fs::remove_dir_all(&self.0).is_ok()
            && let Some(parent) = parent
        {
            let _ = sync_directory(&parent);
        }
    }
}

fn run_builder_with_timeout(
    command: &mut Command,
    builder: &Path,
    timeout: Duration,
) -> Result<()> {
    const STDERR_LIMIT: usize = 64 * 1024;

    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to execute ISO builder {}", builder.display()))?;
    let mut stderr = child
        .stderr
        .take()
        .context("failed to capture ISO builder stderr")?;
    let stderr_reader = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut kept = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            let count = stderr.read(&mut buffer)?;
            if count == 0 {
                return Ok(kept);
            }
            let remaining = STDERR_LIMIT.saturating_sub(kept.len());
            kept.extend_from_slice(&buffer[..count.min(remaining)]);
        }
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let kill_result = child.kill();
                let wait_result = child.wait();
                let _ = stderr_reader.join();
                kill_result.with_context(|| {
                    format!(
                        "failed to terminate timed-out ISO builder {}",
                        builder.display()
                    )
                })?;
                wait_result.with_context(|| {
                    format!("failed to reap timed-out ISO builder {}", builder.display())
                })?;
                bail!(
                    "ISO builder {} timed out after {} seconds",
                    builder.display(),
                    timeout.as_secs_f64()
                );
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_reader.join();
                return Err(error).with_context(|| {
                    format!("failed to wait for ISO builder {}", builder.display())
                });
            }
        }
    };
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("ISO builder stderr reader panicked"))?
        .context("failed to read ISO builder stderr")?;
    if !status.success() {
        bail!(
            "ISO builder {} failed with {}: {}",
            builder.display(),
            status,
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok(())
}

fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync {}", path.display()))?;
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .with_context(|| format!("failed to open directory {}", path.display()))?
        .sync_all()
        .with_context(|| format!("failed to sync directory {}", path.display()))
}

fn remove_staging_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to remove staged image"
            );
        }
    }
}

fn cleanup_staging(directory: &Path) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let file_type = entry.file_type()?;
        if name.ends_with(".partial") && file_type.is_file() {
            std::fs::remove_file(entry.path())?;
        } else if name.starts_with("cloud-init-") && file_type.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn validate_id(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        bail!("{label} must contain only letters, numbers, dot, underscore or hyphen");
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

fn default_disk_size() -> String {
    "40GiB".to_string()
}
fn default_memory_mib() -> u64 {
    4096
}
fn default_vcpus() -> u32 {
    2
}
fn default_network() -> String {
    "default".to_string()
}
fn default_install_timeout() -> u64 {
    7200
}
fn default_verify_timeout() -> u64 {
    300
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> FedoraInstallRequest {
        FedoraInstallRequest {
            name: "fedora-test".to_string(),
            media_id: "Fedora-Server.iso".to_string(),
            image_id: "fedora-test.qcow2".to_string(),
            ssh_authorized_key: "ssh-ed25519 AAAA test".to_string(),
            disk_size: default_disk_size(),
            memory_mib: default_memory_mib(),
            vcpus: default_vcpus(),
            network: default_network(),
            hostname: None,
            mirror: FedoraInstallMirror::Official,
            timeout_secs: default_install_timeout(),
            verify_timeout_secs: default_verify_timeout(),
            keep_failed: false,
        }
    }

    fn store() -> (PathBuf, JobStore) {
        let directory = std::env::temp_dir().join(format!("qtr-job-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let store = JobStore::open(directory.join("jobs.sqlite3")).unwrap();
        (directory, store)
    }

    fn service(directory: &Path) -> JobService {
        JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap()
    }

    fn cloud_init_request() -> CloudInitSeedRequest {
        CloudInitSeedRequest {
            id: "node-1-seed.iso".to_string(),
            instance_id: "node-1".to_string(),
            local_hostname: "node-1".to_string(),
            user_data: String::new(),
            network_config: Some("version: 2\n".to_string()),
            vendor_data: Some("#cloud-config\npackages: []\n".to_string()),
        }
    }

    fn fake_iso_builder(directory: &Path, fail: bool) -> PathBuf {
        std::fs::create_dir_all(directory).unwrap();
        let builder = directory.join("genisoimage");
        let body = if fail {
            "#!/bin/sh\necho builder-failed >&2\nexit 42\n".to_string()
        } else {
            r#"#!/bin/sh
set -eu
capture=$(dirname "$0")
printf '%s\n' "$@" > "$capture/args"
for name in user-data meta-data network-config vendor-data; do
  if test -f "$name"; then cp "$name" "$capture/$name"; fi
done
output=
while test "$#" -gt 0; do
  if test "$1" = "-output"; then output=$2; break; fi
  shift
done
test -n "$output"
dd if=/dev/zero of="$output" bs=32774 count=1 2>/dev/null
printf CD001 | dd of="$output" bs=1 seek=32769 conv=notrunc 2>/dev/null
"#
            .to_string()
        };
        std::fs::write(&builder, body).unwrap();
        let mut permissions = std::fs::metadata(&builder).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&builder, permissions).unwrap();
        builder
    }

    fn blocking_iso_builder(directory: &Path) -> PathBuf {
        std::fs::create_dir_all(directory).unwrap();
        let builder = directory.join("genisoimage-blocking");
        std::fs::write(
            &builder,
            r#"#!/bin/sh
set -eu
printf '%s' "$PWD" > "$(dirname "$0")/started"
while :; do :; done
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&builder).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&builder, permissions).unwrap();
        builder
    }

    #[test]
    fn persists_and_cancels_queued_jobs() {
        let (directory, store) = store();
        let job = store.create(&request()).unwrap();
        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(
            store.active_media_users("Fedora-Server.iso").unwrap(),
            vec![job.id.clone()]
        );

        let cancelled = store.request_cancel(&job.id).unwrap().unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert!(cancelled.cancel_requested);
        assert!(cancelled.finished_at_ms.is_some());
        assert!(
            store
                .active_media_users("Fedora-Server.iso")
                .unwrap()
                .is_empty()
        );
        assert!(store.claim(&job.id).unwrap().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn marks_running_jobs_interrupted_when_store_reopens() {
        let (directory, store) = store();
        let job = store.create(&request()).unwrap();
        assert!(store.claim(&job.id).unwrap().is_some());
        drop(store);

        let reopened = JobStore::open(directory.join("jobs.sqlite3")).unwrap();
        let interrupted = reopened.get(&job.id).unwrap().unwrap();
        assert_eq!(interrupted.status, JobStatus::Interrupted);
        assert_eq!(interrupted.phase, "interrupted");
        assert!(interrupted.finished_at_ms.is_some());
        assert_eq!(
            reopened.active_media_users("Fedora-Server.iso").unwrap(),
            vec![job.id.clone()]
        );

        let cancelled = reopened.request_cancel(&job.id).unwrap().unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert!(cancelled.cancel_requested);
        assert!(
            reopened
                .active_media_users("Fedora-Server.iso")
                .unwrap()
                .is_empty()
        );
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn active_jobs_reserve_vm_names_and_images() {
        let (directory, store) = store();
        let job = store.create(&request()).unwrap();

        assert_eq!(
            store
                .active_resource_user("fedora-test", &["other.qcow2".to_string()])
                .unwrap(),
            Some(job.id.clone())
        );
        assert_eq!(
            store
                .active_resource_user("other-vm", &["fedora-test.qcow2".to_string()])
                .unwrap(),
            Some(job.id.clone())
        );
        assert!(
            store
                .active_resource_user("other-vm", &["other.qcow2".to_string()])
                .unwrap()
                .is_none()
        );

        store.finish(&job.id, JobStatus::Succeeded, None).unwrap();
        assert!(
            store
                .active_resource_user("fedora-test", &["fedora-test.qcow2".to_string()])
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn resource_lock_serializes_mutations() {
        let directory = std::env::temp_dir().join(format!("qtr-lock-test-{}", Uuid::new_v4()));
        let service = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let managed = directory.join("images/managed.qcow2");
        let external = directory.join("external.qcow2");
        std::fs::write(&managed, b"managed").unwrap();
        std::fs::write(&external, b"external").unwrap();
        assert_eq!(
            service
                .managed_image_ids([managed.as_path(), external.as_path()])
                .unwrap(),
            ["managed.qcow2"]
        );
        let (first_entered_tx, first_entered_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let first_service = service.clone();
        let first = std::thread::spawn(move || {
            first_service
                .with_resource_lock(|| {
                    first_entered_tx.send(()).unwrap();
                    release_first_rx.recv().unwrap();
                    Ok::<_, anyhow::Error>(())
                })
                .unwrap();
        });
        first_entered_rx.recv().unwrap();

        let (second_entered_tx, second_entered_rx) = mpsc::channel();
        let second_service = service.clone();
        let second = std::thread::spawn(move || {
            second_service
                .with_resource_lock(|| {
                    second_entered_tx.send(()).unwrap();
                    Ok::<_, anyhow::Error>(())
                })
                .unwrap();
        });
        assert!(
            second_entered_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        release_first_tx.send(()).unwrap();
        second_entered_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();

        first.join().unwrap();
        second.join().unwrap();
        drop(service);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn image_publish_preserves_active_install_reservations() {
        let directory =
            std::env::temp_dir().join(format!("qtr-image-publish-test-{}", Uuid::new_v4()));
        let service = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let reserved = service.store.create(&request()).unwrap();
        let staging = service.create_image_staging_path().unwrap();
        disk::create_image(&staging, DiskFormat::Qcow2, "1048576").unwrap();

        let outcome = service
            .publish_image("fedora-test.qcow2", DiskFormat::Qcow2, &staging)
            .unwrap();
        match outcome {
            ImagePublishOutcome::Conflict(detail) => {
                assert!(detail.contains(&reserved.id));
            }
            _ => panic!("reserved image publish should conflict"),
        }
        assert!(!directory.join("images/fedora-test.qcow2").exists());

        std::fs::remove_file(staging).unwrap();
        drop(service);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejects_resource_ids_that_can_escape_roots() {
        let mut request = request();
        request.media_id = "../Fedora.iso".to_string();
        assert!(request.validate().is_err());
        request.media_id = "/tmp/Fedora.iso".to_string();
        assert!(request.validate().is_err());
        request.media_id = "Fedora-Server.iso".to_string();
        assert!(request.validate().is_ok());
        request.image_id = "fedora-test.raw".to_string();
        assert!(request.validate().is_ok());
        request.image_id = "../fedora-test.raw".to_string();
        assert!(request.validate().is_err());
        request.image_id = "fedora-test.qcow2".to_string();
        request.disk_size = (MAX_IMAGE_SIZE_BYTES + 1).to_string();
        assert!(request.validate().is_err());
    }

    #[test]
    fn lists_only_regular_resources_in_stable_order() {
        let directory = std::env::temp_dir().join(format!("qtr-resource-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("b.iso"), b"bb").unwrap();
        std::fs::write(directory.join("a.iso"), b"a").unwrap();
        std::fs::create_dir(directory.join("ignored")).unwrap();
        std::os::unix::fs::symlink(directory.join("a.iso"), directory.join("linked.iso")).unwrap();

        let resources = list_isos(&directory).unwrap();
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0].id, "a.iso");
        assert_eq!(resources[0].size_bytes, 1);
        assert_eq!(resources[0].status, ManagedIsoStatus::Invalid);
        assert_eq!(resources[1].id, "b.iso");
        assert!(resolve_resource(&directory, "linked.iso", "ISO").is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn isolates_invalid_images_while_listing() {
        let directory = std::env::temp_dir().join(format!("qtr-image-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("broken.qcow2"), b"not an image").unwrap();
        std::fs::write(directory.join("other.qcow2"), b"also not an image").unwrap();

        let images = list_images(&directory).unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].id, "broken.qcow2");
        assert_eq!(images[0].status, ManagedImageStatus::Invalid);
        assert_eq!(images[1].status, ManagedImageStatus::Invalid);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn dependency_discovery_fails_closed_for_uninspectable_qcow2_images() {
        let directory =
            std::env::temp_dir().join(format!("qtr-dependency-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let backing = directory.join("base.raw");
        disk::create_image(&backing, DiskFormat::Raw, "1048576").unwrap();
        std::fs::write(directory.join("uninspectable.qcow2"), b"not a qcow2 image").unwrap();

        let error = dependent_image_ids(&directory, &backing).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot verify whether managed qcow2 image")
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn validates_cloud_init_seed_requests_and_serializes_metadata() {
        let request = cloud_init_request();
        assert!(request.validate().is_ok());
        assert_eq!(
            request.metadata_yaml().unwrap(),
            "instance-id: node-1\nlocal-hostname: node-1\n"
        );

        let mut invalid = request.clone();
        invalid.instance_id = " ".to_string();
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("instanceId")
        );
        invalid = request.clone();
        invalid.local_hostname = "bad_host".to_string();
        assert!(invalid.validate().is_err());
        invalid = request.clone();
        invalid.user_data = "x".repeat(MAX_CLOUD_INIT_FIELD_BYTES + 1);
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("userData")
        );
        invalid = request;
        invalid.network_config = Some("x".repeat(MAX_CLOUD_INIT_FIELD_BYTES));
        invalid.vendor_data = Some("x".repeat(MAX_CLOUD_INIT_FIELD_BYTES));
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("cloud-init seed content")
        );
    }

    #[test]
    fn creates_cloud_init_seed_with_exact_sources_and_cleans_staging() {
        let directory =
            std::env::temp_dir().join(format!("qtr-cloud-init-test-{}", Uuid::new_v4()));
        let service = service(&directory);
        let builder_directory = directory.join("builder");
        let builder = fake_iso_builder(&builder_directory, false);
        let request = cloud_init_request();

        let outcome = service
            .create_cloud_init_seed_with_builder(&request, &builder)
            .unwrap();
        let created = match outcome {
            IsoPublishOutcome::Created(created) => created,
            IsoPublishOutcome::Exists => panic!("first seed creation unexpectedly conflicted"),
        };
        assert_eq!(created.id, request.id);
        assert_eq!(created.status, ManagedIsoStatus::Ready);
        assert_eq!(
            std::fs::read_to_string(builder_directory.join("user-data")).unwrap(),
            request.user_data
        );
        assert_eq!(
            std::fs::read_to_string(builder_directory.join("meta-data")).unwrap(),
            request.metadata_yaml().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(builder_directory.join("network-config")).unwrap(),
            request.network_config.as_deref().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(builder_directory.join("vendor-data")).unwrap(),
            request.vendor_data.as_deref().unwrap()
        );
        let args = std::fs::read_to_string(builder_directory.join("args")).unwrap();
        assert!(args.contains("-volid\ncidata\n"));
        assert!(args.contains("-rational-rock\n-joliet\n"));
        for name in ["user-data", "meta-data", "network-config", "vendor-data"] {
            assert!(args.lines().any(|arg| arg == name));
        }
        let mode = std::fs::metadata(directory.join("media/node-1-seed.iso"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o660);
        assert_eq!(service.list_media().unwrap().len(), 1);
        assert!(
            std::fs::read_dir(directory.join("media/.uploads"))
                .unwrap()
                .next()
                .is_none()
        );

        assert!(matches!(
            service
                .create_cloud_init_seed_with_builder(&request, &builder)
                .unwrap(),
            IsoPublishOutcome::Exists
        ));
        assert!(
            std::fs::read_dir(directory.join("media/.uploads"))
                .unwrap()
                .next()
                .is_none()
        );

        drop(service);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cloud_init_builder_timeout_keeps_partial_output_private_and_cleans_it() {
        let directory =
            std::env::temp_dir().join(format!("qtr-cloud-init-timeout-test-{}", Uuid::new_v4()));
        let service = service(&directory);
        let builder_directory = directory.join("builder");
        let builder = blocking_iso_builder(&builder_directory);
        let worker_service = service.clone();
        let worker_builder = builder.clone();
        let worker = thread::spawn(move || {
            worker_service.create_cloud_init_seed_with_builder_timeout(
                &cloud_init_request(),
                &worker_builder,
                Duration::from_millis(500),
            )
        });
        let started = builder_directory.join("started");
        for _ in 0..100 {
            if started.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let source_directory = PathBuf::from(std::fs::read_to_string(&started).unwrap());
        let mode = std::fs::metadata(&source_directory)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        assert!(
            std::fs::read_dir(directory.join("media/.uploads"))
                .unwrap()
                .all(|entry| entry.unwrap().file_type().unwrap().is_dir())
        );

        let error = match worker.join().unwrap() {
            Ok(_) => panic!("blocking builder unexpectedly created an ISO"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("timed out"));
        assert!(!directory.join("media/node-1-seed.iso").exists());
        assert!(
            std::fs::read_dir(directory.join("media/.uploads"))
                .unwrap()
                .next()
                .is_none()
        );

        drop(service);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cloud_init_builder_failure_does_not_publish_or_leak_staging() {
        let directory =
            std::env::temp_dir().join(format!("qtr-cloud-init-failure-test-{}", Uuid::new_v4()));
        let service = service(&directory);
        let builder = fake_iso_builder(&directory.join("builder"), true);
        let error =
            match service.create_cloud_init_seed_with_builder(&cloud_init_request(), &builder) {
                Ok(_) => panic!("failing builder unexpectedly created an ISO"),
                Err(error) => error,
            };

        assert!(error.to_string().contains("builder-failed"));
        assert!(!directory.join("media/node-1-seed.iso").exists());
        assert!(
            std::fs::read_dir(directory.join("media/.uploads"))
                .unwrap()
                .next()
                .is_none()
        );

        drop(service);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn validates_public_iso_ids() {
        assert!(validate_iso_id("Fedora-Server.iso").is_ok());
        assert!(validate_iso_id("Fedora-Server.ISO").is_ok());
        assert!(validate_iso_id("Fedora-Server.img").is_err());
        assert!(validate_iso_id(".hidden.iso").is_err());
        assert!(validate_iso_id("../escape.iso").is_err());
        assert!(validate_iso_id(&format!("{}.iso", "a".repeat(252))).is_err());
    }

    #[test]
    fn validates_image_ids_against_their_format() {
        assert!(validate_image_id("system.qcow2", DiskFormat::Qcow2).is_ok());
        assert!(validate_image_id("data.raw", DiskFormat::Raw).is_ok());
        assert!(validate_image_id("system.raw", DiskFormat::Qcow2).is_err());
        assert!(validate_image_id(".hidden.qcow2", DiskFormat::Qcow2).is_err());
        assert!(validate_image_id("../escape.qcow2", DiskFormat::Qcow2).is_err());
    }
}
