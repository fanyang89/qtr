mod run_api;

use std::{
    collections::HashMap,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Body,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::{
    fs::OpenOptions,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};
use utoipa::OpenApi as _;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa_axum::{router::OpenApiRouter, routes};
use utoipa_swagger_ui::SwaggerUi;
use uuid::Uuid;
use virt::error::clear_error_callback;

use crate::config::GraphicsMode;
use crate::{
    config::WebArgs,
    jobs::{
        CloudInitSeedRequest, FedoraInstallRequest, ImageCloneOutcome, ImageCreateOutcome,
        ImageDeleteOutcome, ImagePublishOutcome, ImageResizeOutcome, InstallJob,
        InstallJobCreateOutcome, IsoDeleteOutcome, IsoPublishOutcome, JobRoots, JobService,
        ManagedImage, ManagedImageStatus, ManagedIso, ManagedIsoStatus,
    },
    network, vm,
};

const MAX_CLOUD_INIT_JSON_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    connect_uri: String,
    api_token: Arc<str>,
    vnc_tickets: Arc<Mutex<HashMap<String, VncTicket>>>,
    jobs: Option<JobService>,
    max_image_upload_bytes: u64,
    max_iso_upload_bytes: u64,
    image_uploads: Arc<Semaphore>,
    iso_uploads: Arc<Semaphore>,
}

#[derive(utoipa::OpenApi)]
struct ApiDoc;

struct BinaryUpload;

impl utoipa::PartialSchema for BinaryUpload {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .format(Some(utoipa::openapi::schema::SchemaFormat::KnownFormat(
                utoipa::openapi::schema::KnownFormat::Binary,
            )))
            .into()
    }
}

impl utoipa::ToSchema for BinaryUpload {}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct HealthStatus {
    ok: bool,
    libvirt_uri: String,
    version: &'static str,
}

#[derive(Serialize, utoipa::ToSchema)]
struct ProblemDetails {
    #[serde(rename = "type")]
    problem_type: &'static str,
    title: &'static str,
    status: u16,
    detail: String,
}

impl ProblemDetails {
    fn response(status: StatusCode, title: &'static str, detail: impl Into<String>) -> Response {
        let mut response = (
            status,
            Json(Self {
                problem_type: "about:blank",
                title,
                status: status.as_u16(),
                detail: detail.into(),
            }),
        )
            .into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

struct VncTicket {
    vm_name: String,
    expires_at: Instant,
}

#[derive(Deserialize)]
struct VncTicketQuery {
    ticket: String,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct VncTicketResponse {
    ticket: String,
    expires_in_seconds: u64,
}

#[derive(Debug)]
enum AppError {
    Vm(vm::VmApiError),
    BadRequest(anyhow::Error),
    Forbidden(String),
    NotFound,
    Conflict(String),
    PayloadTooLarge,
    UnsupportedMediaType,
    Internal(anyhow::Error),
}

type AppResult<T> = std::result::Result<T, AppError>;

impl AppError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Vm(vm::VmApiError::InvalidRequest(_)) => StatusCode::BAD_REQUEST,
            Self::Vm(vm::VmApiError::NotFound(_)) => StatusCode::NOT_FOUND,
            Self::Vm(vm::VmApiError::Conflict(_)) => StatusCode::CONFLICT,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::Vm(vm::VmApiError::Internal(_)) | Self::Internal(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    fn error(&self) -> &dyn std::fmt::Debug {
        match self {
            Self::Vm(error) => error,
            Self::BadRequest(error) => error,
            Self::Forbidden(error) => error,
            Self::NotFound => &"resource not found",
            Self::Conflict(error) => error,
            Self::PayloadTooLarge => &"payload too large",
            Self::UnsupportedMediaType => &"unsupported media type",
            Self::Internal(error) => error,
        }
    }
}

impl From<anyhow::Error> for AppError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl From<vm::VmApiError> for AppError {
    fn from(error: vm::VmApiError) -> Self {
        Self::Vm(error)
    }
}

impl From<crate::fault::FaultError> for AppError {
    fn from(error: crate::fault::FaultError) -> Self {
        match error {
            crate::fault::FaultError::BadRequest(error) => Self::BadRequest(error),
            crate::fault::FaultError::NotFound(_) => Self::NotFound,
            crate::fault::FaultError::Forbidden(detail) => Self::Forbidden(detail),
            crate::fault::FaultError::Conflict(detail) => Self::Conflict(detail),
            crate::fault::FaultError::Internal(error) => Self::Internal(error),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status();
        tracing::error!(error = ?self.error(), %status, "request failed");
        let (title, detail) = match &self {
            Self::Vm(vm::VmApiError::InvalidRequest(error)) => ("Bad Request", error.to_string()),
            Self::BadRequest(error) => ("Bad Request", error.to_string()),
            Self::Forbidden(detail) => ("Forbidden", detail.clone()),
            Self::Vm(vm::VmApiError::NotFound(detail)) => ("Not Found", detail.clone()),
            Self::NotFound => ("Not Found", "The resource was not found.".to_string()),
            Self::Conflict(detail) => ("Conflict", detail.clone()),
            Self::PayloadTooLarge => (
                "Payload Too Large",
                "The upload exceeds the configured size limit.".to_string(),
            ),
            Self::UnsupportedMediaType => (
                "Unsupported Media Type",
                "Uploads require application/octet-stream.".to_string(),
            ),
            Self::Vm(vm::VmApiError::Conflict(error)) => ("Conflict", error.to_string()),
            Self::Vm(vm::VmApiError::Internal(_)) | Self::Internal(_) => (
                "Internal Server Error",
                "The server could not complete the request.".to_string(),
            ),
        };
        ProblemDetails::response(status, title, detail)
    }
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateVmRequest {
    name: String,
    resources: CreateVmResources,
    disks: Vec<CreateVmDisk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interfaces: Option<Vec<CreateVmInterface>>,
    media_id: Option<String>,
    cdroms: Option<Vec<CreateVmCdrom>>,
    console: CreateVmConsole,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateVmInterface {
    id: String,
    network_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtu: Option<u32>,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateVmCdrom {
    id: String,
    media_id: Option<String>,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateVmResources {
    vcpus: u32,
    #[serde(rename = "memoryMib")]
    memory_mib: u64,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateVmDisk {
    /// Prepare a managed raw virtio-blk clone for live block faults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    block_faults: Option<bool>,
    image_id: String,
    format: crate::config::DiskFormat,
    #[serde(default)]
    bus: vm::VmDiskBus,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateVmConsole {
    graphics: GraphicsMode,
    #[serde(default)]
    serial_log: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateImageRequest {
    id: String,
    format: crate::config::DiskFormat,
    size_bytes: u64,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CloneImageRequest {
    /// Destination ID: .raw for a raw reflink or .qcow2 for a linked overlay.
    id: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AttachImageRequest {
    #[serde(default)]
    bus: vm::VmDiskBus,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AddCdromTrayRequest {
    id: String,
    media_id: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetCdromMediaRequest {
    media_id: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResizeImageRequest {
    size_bytes: u64,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct ManagedImageResponse {
    id: String,
    size_bytes: u64,
    virtual_size_bytes: Option<u64>,
    modified_at_ms: Option<i64>,
    format: Option<crate::config::DiskFormat>,
    backing_image_id: Option<String>,
    status: ManagedImageStatus,
    attachments: Vec<vm::VmImageAttachment>,
    reserved_by_job_id: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct ManagedIsoResponse {
    id: String,
    size_bytes: u64,
    modified_at_ms: Option<i64>,
    status: ManagedIsoStatus,
    attachments: Vec<vm::VmIsoAttachment>,
    reserved_by_job_ids: Vec<String>,
}

impl ManagedIsoResponse {
    fn new(
        iso: ManagedIso,
        attachments: Vec<vm::VmIsoAttachment>,
        reserved_by_job_ids: Vec<String>,
    ) -> Self {
        Self {
            id: iso.id,
            size_bytes: iso.size_bytes,
            modified_at_ms: iso.modified_at_ms,
            status: iso.status,
            attachments,
            reserved_by_job_ids,
        }
    }
}

impl ManagedImageResponse {
    fn new(
        image: ManagedImage,
        attachments: Vec<vm::VmImageAttachment>,
        reserved_by_job_id: Option<String>,
    ) -> Self {
        Self {
            id: image.id,
            size_bytes: image.size_bytes,
            virtual_size_bytes: image.virtual_size_bytes,
            modified_at_ms: image.modified_at_ms,
            format: image.format,
            backing_image_id: image.backing_image_id,
            status: image.status,
            attachments,
            reserved_by_job_id,
        }
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateVmRequest {
    name: String,
    #[schema(value_type = Option<Object>)]
    machine: Option<vm::VmMachine>,
    #[schema(value_type = Option<Object>)]
    cpu: Option<vm::VmCpu>,
    #[schema(value_type = Option<Object>)]
    memory: Option<vm::VmMemory>,
    io_threads: Option<vm::VmIoThreads>,
    #[serde(default)]
    #[schema(value_type = Option<vm::VmVcpuTune>)]
    vcpu_tune: vm::VmVcpuTuneConfig,
    #[serde(default)]
    #[schema(value_type = Option<vm::VmNumaTune>)]
    numa_tune: vm::VmNumaTuneConfig,
    #[schema(value_type = Vec<Object>)]
    disks: Vec<vm::VmDisk>,
    #[schema(value_type = Option<String>)]
    cdrom: Option<PathBuf>,
    boot: Option<Vec<String>>,
    #[serde(default = "default_memory_gib", rename = "memoryGiB")]
    memory_gib: u64,
    #[serde(default = "default_vcpus")]
    vcpus: u32,
    network: Option<String>,
    #[schema(value_type = Option<Vec<Object>>)]
    interfaces: Option<Vec<vm::VmInterface>>,
    #[serde(default = "default_graphics")]
    graphics: GraphicsMode,
    #[serde(default = "default_vnc_listen")]
    vnc_listen: String,
    vnc_port: Option<u16>,
    #[schema(value_type = Option<String>)]
    serial_log: Option<PathBuf>,
}

impl UpdateVmRequest {
    fn into_manifest(self) -> vm::VmManifest {
        vm::VmManifest {
            name: self.name,
            machine: self.machine,
            cpu: self.cpu,
            memory: self.memory,
            io_threads: self.io_threads,
            vcpu_tune: self.vcpu_tune,
            numa_tune: self.numa_tune,
            disks: self
                .disks
                .into_iter()
                .map(vm::VmDiskEntry::present)
                .collect(),
            cdrom: self.cdrom,
            cdroms: None,
            boot: self.boot,
            memory_gib: self.memory_gib,
            vcpus: self.vcpus,
            network: self.network,
            interfaces: self.interfaces.map(|interfaces| {
                interfaces
                    .into_iter()
                    .map(vm::VmInterfaceEntry::present)
                    .collect()
            }),
            graphics: self.graphics,
            vnc_listen: self.vnc_listen,
            vnc_port: self.vnc_port,
            serial_log: self.serial_log,
        }
    }
}

fn default_memory_gib() -> u64 {
    4
}

fn default_vcpus() -> u32 {
    2
}

fn default_graphics() -> GraphicsMode {
    GraphicsMode::Vnc
}

fn default_vnc_listen() -> String {
    "127.0.0.1".to_string()
}

impl CreateVmRequest {
    fn network_interfaces(&self) -> Result<Option<Vec<vm::VmInterfaceEntry>>> {
        let list = match (&self.network_id, &self.interfaces) {
            (Some(_), Some(_)) => anyhow::bail!("networkId and interfaces are mutually exclusive"),
            (None, None) => anyhow::bail!("networkId or interfaces is required"),
            (Some(id), None) if id.trim().is_empty() => {
                anyhow::bail!("networkId must not be empty")
            }
            (Some(_), None) => return Ok(None),
            (None, Some(list)) if list.is_empty() => {
                anyhow::bail!("at least one interface is required")
            }
            (None, Some(list)) => list,
        };
        let entries = list
            .iter()
            .map(|iface| {
                vm::VmInterfaceEntry::present(vm::VmInterface {
                    id: iface.id.clone(),
                    interface_type: vm::VmInterfaceType::Network,
                    source: iface.network_id.clone(),
                    model: "virtio".to_string(),
                    mac: iface.mac.clone(),
                    mode: vm::VmOptionalValue::Preserve,
                    vlan: vm::VmOptionalValue::Preserve,
                    mtu: iface.mtu.map_or(
                        vm::VmOptionalValue::Preserve,
                        vm::VmOptionalValue::configured,
                    ),
                    link: vm::VmOptionalValue::Preserve,
                })
            })
            .collect::<Vec<_>>();
        vm::validate_interfaces(&entries)?;
        Ok(Some(entries))
    }

    fn into_manifest(self, jobs: &JobService) -> Result<vm::VmManifest> {
        let interfaces = self.network_interfaces()?;
        if self.disks.is_empty() {
            anyhow::bail!("at least one managed image is required");
        }
        if self.resources.memory_mib == 0 {
            anyhow::bail!("memoryMib must be greater than zero");
        }
        if self.resources.vcpus == 0 {
            anyhow::bail!("vcpus must be greater than zero");
        }
        let disks = self
            .disks
            .into_iter()
            .map(|disk| {
                if disk.block_faults == Some(true) {
                    anyhow::bail!("blockFaults requires a managed run");
                }
                let image = jobs.inspect_image(&disk.image_id)?;
                let format = image
                    .format
                    .with_context(|| format!("image {:?} is not a valid disk", disk.image_id))?;
                if disk.format != format {
                    anyhow::bail!(
                        "image {:?} uses {} format, not {}",
                        disk.image_id,
                        format.as_qemu_arg(),
                        disk.format.as_qemu_arg()
                    );
                }
                let path = jobs.resolve_image(&disk.image_id)?;
                Ok(vm::VmDiskEntry::present(vm::VmDisk {
                    id: Some(format!("image-{}", Uuid::new_v4().simple())),
                    disk_type: vm::VmDiskType::File,
                    path,
                    format,
                    target: None,
                    bus: disk.bus,
                    cache: None,
                    io: None,
                    discard: None,
                    detect_zeroes: None,
                    readonly: None,
                    serial: Default::default(),
                    io_tune: Default::default(),
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        if self.media_id.is_some() && self.cdroms.is_some() {
            anyhow::bail!("mediaId and cdroms are mutually exclusive");
        }
        let cdrom = self
            .media_id
            .as_deref()
            .map(|id| ready_iso_path(jobs, id))
            .transpose()?;
        let cdroms = self
            .cdroms
            .map(|cdroms| {
                cdroms
                    .into_iter()
                    .map(|cdrom| {
                        Ok(vm::VmCdromEntry::present(vm::VmCdrom {
                            id: cdrom.id,
                            media: cdrom
                                .media_id
                                .as_deref()
                                .map(|id| ready_iso_path(jobs, id))
                                .transpose()?,
                            target: None,
                        }))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        let serial_log = self
            .console
            .serial_log
            .then(|| jobs.serial_log_path(&self.name))
            .transpose()?;
        let has_cdrom =
            cdrom.is_some() || cdroms.as_deref().is_some_and(|cdroms| !cdroms.is_empty());
        Ok(vm::VmManifest {
            name: self.name,
            machine: None,
            cpu: None,
            memory: Some(vm::VmMemory {
                size_mib: self.resources.memory_mib,
                max_mib: None,
            }),
            io_threads: None,
            vcpu_tune: Default::default(),
            numa_tune: Default::default(),
            disks,
            cdrom,
            cdroms,
            boot: Some(if has_cdrom {
                vec!["cdrom".to_string(), "hd".to_string()]
            } else {
                vec!["hd".to_string()]
            }),
            memory_gib: self.resources.memory_mib.div_ceil(1024),
            vcpus: self.resources.vcpus,
            network: self.network_id,
            interfaces,
            graphics: self.console.graphics,
            vnc_listen: "127.0.0.1".to_string(),
            vnc_port: None,
            serial_log,
        })
    }
}

pub(super) fn ensure_manifest_networks_active(uri: &str, manifest: &vm::VmManifest) -> Result<()> {
    if let Some(network_id) = manifest.network.as_deref() {
        network::ensure_active(uri, network_id)?;
    }
    if let Some(interfaces) = manifest.interfaces.as_deref() {
        let mut checked = std::collections::HashSet::new();
        for iface in interfaces.iter().filter_map(|entry| entry.as_present()) {
            if iface.interface_type == vm::VmInterfaceType::Network && checked.insert(&iface.source)
            {
                network::ensure_active(uri, &iface.source)?;
            }
        }
    }
    Ok(())
}

pub fn run(args: WebArgs) -> Result<()> {
    clear_error_callback();
    init_tracing();
    let api_token = load_api_token(&args)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")?;

    runtime.block_on(run_async(args, api_token))
}

async fn run_async(args: WebArgs, api_token: String) -> Result<()> {
    let listen = args.listen;
    if !listen.ip().is_loopback() {
        let warning = format!(
            "qtr web uses unencrypted HTTP at {listen}; use a trusted network or a TLS reverse proxy"
        );
        eprintln!("[qtr] WARNING: {warning}");
        tracing::warn!(warning);
    }
    let jobs = JobService::start(JobRoots {
        state: args.state_dir,
        images: args.image_root,
        media: args.media_root,
        logs: args.log_root,
        connect_uri: args.connect_uri.clone(),
    })?;
    let app = app_with_upload_limits(
        args.connect_uri,
        args.web_dir,
        api_token,
        Some(jobs),
        args.max_image_upload_bytes,
        args.max_iso_upload_bytes,
    );
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("failed to bind web server at {listen}"))?;

    tracing::info!(%listen, "serving qtr web UI");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("web server failed")
}

fn load_api_token(args: &WebArgs) -> Result<String> {
    let token = match (&args.api_token, &args.api_token_file) {
        (Some(token), None) => token.clone(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .with_context(|| format!("failed to read API token file {}", path.display()))?,
        _ => anyhow::bail!("configure exactly one of --api-token or --api-token-file"),
    };
    let token = token.trim();
    if token.is_empty() {
        anyhow::bail!("API token must not be empty");
    }
    if token.chars().any(char::is_whitespace) {
        anyhow::bail!("API token must not contain whitespace");
    }
    Ok(token.to_string())
}

#[cfg(test)]
fn app(
    connect_uri: String,
    web_dir: PathBuf,
    api_token: String,
    jobs: Option<JobService>,
) -> Router {
    app_with_upload_limits(
        connect_uri,
        web_dir,
        api_token,
        jobs,
        68_719_476_736,
        34_359_738_368,
    )
}

#[cfg(test)]
fn app_with_iso_limit(
    connect_uri: String,
    web_dir: PathBuf,
    api_token: String,
    jobs: Option<JobService>,
    max_iso_upload_bytes: u64,
) -> Router {
    app_with_upload_limits(
        connect_uri,
        web_dir,
        api_token,
        jobs,
        68_719_476_736,
        max_iso_upload_bytes,
    )
}

#[cfg(test)]
pub(crate) fn test_app_router(
    connect_uri: String,
    web_dir: PathBuf,
    api_token: String,
    jobs: Option<JobService>,
) -> Router {
    app(connect_uri, web_dir, api_token, jobs)
}

fn app_with_upload_limits(
    connect_uri: String,
    web_dir: PathBuf,
    api_token: String,
    jobs: Option<JobService>,
    max_image_upload_bytes: u64,
    max_iso_upload_bytes: u64,
) -> Router {
    let state = AppState {
        connect_uri,
        api_token: api_token.into(),
        vnc_tickets: Arc::new(Mutex::new(HashMap::new())),
        jobs,
        max_image_upload_bytes,
        max_iso_upload_bytes,
        image_uploads: Arc::new(Semaphore::new(1)),
        iso_uploads: Arc::new(Semaphore::new(1)),
    };
    let index_html = web_dir.join("index.html");
    let (api_router, openapi) = documented_api(&state);

    Router::new()
        .merge(api_router)
        .merge(SwaggerUi::new("/docs").url("/api/v1/openapi.json", openapi))
        .route("/api", any(api_not_found))
        .route("/api/{*path}", any(api_not_found))
        .fallback_service(
            ServeDir::new(web_dir)
                .append_index_html_on_directories(true)
                .fallback(ServeFile::new(index_html)),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn documented_api(state: &AppState) -> (Router<AppState>, utoipa::openapi::OpenApi) {
    let cloud_init_api = OpenApiRouter::new()
        .routes(routes!(create_cloud_init_seed))
        .routes(routes!(run_api::create_resource))
        .layer(DefaultBodyLimit::max(MAX_CLOUD_INIT_JSON_BYTES));
    let protected_api = OpenApiRouter::new()
        .routes(routes!(run_api::create_run, run_api::get_run))
        .routes(routes!(run_api::list_runs))
        .routes(routes!(run_api::list_run_events))
        .routes(routes!(run_api::evidence))
        .routes(routes!(run_api::list_run_faults, run_api::inject_fault))
        .routes(routes!(run_api::heal_all_run_faults))
        .routes(routes!(run_api::observe_run_fault))
        .routes(routes!(run_api::heal_run_fault))
        .routes(routes!(run_api::cleanup_run))
        .routes(routes!(list_vms, create_vm))
        .routes(routes!(get_vm, update_vm, undefine_vm))
        .routes(routes!(get_vm_guest_status))
        .routes(routes!(get_vm_serial_log))
        .routes(routes!(start_vm))
        .routes(routes!(reboot_vm))
        .routes(routes!(reset_vm))
        .routes(routes!(suspend_vm))
        .routes(routes!(resume_vm))
        .routes(routes!(shutdown_vm))
        .routes(routes!(destroy_vm))
        .routes(routes!(create_vnc_ticket))
        .routes(routes!(session))
        .routes(routes!(list_install_jobs, create_install_job))
        .routes(routes!(get_install_job))
        .routes(routes!(cancel_install_job))
        .routes(routes!(list_images, create_image))
        .routes(routes!(upload_image))
        .routes(routes!(clone_image))
        .routes(routes!(resize_image, delete_image))
        .routes(routes!(attach_image, detach_image))
        .routes(routes!(add_cdrom_tray))
        .routes(routes!(set_cdrom_media, eject_cdrom_media))
        .routes(routes!(remove_cdrom_tray))
        .routes(routes!(list_media))
        .merge(cloud_init_api)
        .routes(routes!(upload_iso, delete_iso))
        .routes(routes!(list_networks))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_token,
        ));
    let api = OpenApiRouter::new()
        .routes(routes!(health))
        .routes(routes!(vnc_ws))
        .merge(protected_api);
    let mut documented = OpenApiRouter::with_openapi(ApiDoc::openapi()).nest("/api/v1", api);
    let spec = documented.get_openapi_mut();
    // OpenAPI 3.1 requires a description, but utoipa 6 omits empty strings.
    for path in spec.paths.paths.values_mut() {
        let operations = [
            &mut path.get,
            &mut path.put,
            &mut path.post,
            &mut path.delete,
            &mut path.options,
            &mut path.head,
            &mut path.patch,
            &mut path.trace,
        ];
        for operation in operations.into_iter().flatten() {
            for (code, response) in &mut operation.responses.responses {
                if let utoipa::openapi::RefOr::T(response) = response
                    && response.description.is_empty()
                {
                    response.description = code
                        .parse::<StatusCode>()
                        .ok()
                        .and_then(|status| status.canonical_reason())
                        .unwrap_or("Response")
                        .to_owned();
                }
            }
        }
    }
    spec.components.get_or_insert_default().add_security_scheme(
        "bearerAuth",
        SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build()),
    );
    documented.split_for_parts()
}

pub fn openapi_document() -> utoipa::openapi::OpenApi {
    let state = AppState {
        connect_uri: String::new(),
        api_token: Arc::from("unused"),
        vnc_tickets: Arc::new(Mutex::new(HashMap::new())),
        jobs: None,
        max_image_upload_bytes: 68_719_476_736,
        max_iso_upload_bytes: 34_359_738_368,
        image_uploads: Arc::new(Semaphore::new(1)),
        iso_uploads: Arc::new(Semaphore::new(1)),
    };
    documented_api(&state).1
}

#[utoipa::path(
    get,
    path = "/health",
    tag = "system",
    responses((status = OK, body = HealthStatus))
)]
async fn health(State(state): State<AppState>) -> Json<HealthStatus> {
    let connect_uri = state.connect_uri.clone();
    let ok = run_libvirt(move || vm::list_summaries(&connect_uri))
        .await
        .is_ok();

    Json(HealthStatus {
        ok,
        libvirt_uri: state.connect_uri,
        version: env!("CARGO_PKG_VERSION"),
    })
}

#[utoipa::path(
    get,
    path = "/session",
    tag = "system",
    security(("bearerAuth" = [])),
    responses(
        (status = NO_CONTENT),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn session() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[utoipa::path(
    get,
    path = "/vms",
    tag = "vms",
    security(("bearerAuth" = [])),
    responses(
        (status = OK, body = [vm::VmSummary]),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn list_vms(State(state): State<AppState>) -> AppResult<Json<Vec<vm::VmSummary>>> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let vms = run_libvirt(move || {
        vm::list_summaries(&connect_uri)?
            .into_iter()
            .map(|summary| managed_vm_summary(&jobs, summary))
            .collect::<Result<Vec<_>>>()
    })
    .await?;
    Ok(Json(vms))
}

#[utoipa::path(
    get,
    path = "/networks",
    tag = "resources",
    security(("bearerAuth" = [])),
    responses(
        (status = OK, body = [network::NetworkSummary]),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn list_networks(
    State(state): State<AppState>,
) -> AppResult<Json<Vec<network::NetworkSummary>>> {
    let connect_uri = state.connect_uri;
    let networks = run_libvirt(move || network::list_summaries(&connect_uri)).await?;
    Ok(Json(networks))
}

#[utoipa::path(
    get,
    path = "/vms/{name}",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = OK, body = vm::VmSummary),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn get_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<Json<vm::VmSummary>> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let vm = run_libvirt(move || {
        let summary = vm::get_summary(&connect_uri, &name)?;
        managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
    })
    .await?;
    Ok(Json(vm))
}

#[utoipa::path(
    get,
    path = "/vms/{name}/guest-status",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = OK, body = vm::VmGuestStatus),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn get_vm_guest_status(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<Json<vm::VmGuestStatus>> {
    let connect_uri = state.connect_uri;
    let status = run_libvirt(move || vm::get_guest_status(&connect_uri, &name)).await?;
    Ok(Json(status))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
struct SerialLogQuery {
    /// Maximum trailing bytes to return (default 262144, max 4194304).
    #[param(minimum = 1)]
    max_bytes: Option<usize>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct VmSerialLogResponse {
    name: String,
    path: String,
    total_bytes: u64,
    truncated: bool,
    content: String,
}

const DEFAULT_SERIAL_LOG_BYTES: usize = 256 * 1024;
const MAX_SERIAL_LOG_BYTES: usize = 4 * 1024 * 1024;

#[utoipa::path(
    get,
    path = "/vms/{name}/serial-log",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name"), SerialLogQuery),
    responses(
        (status = OK, body = VmSerialLogResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn get_vm_serial_log(
    State(state): State<AppState>,
    Path(name): Path<String>,
    query: std::result::Result<Query<SerialLogQuery>, QueryRejection>,
) -> AppResult<Json<VmSerialLogResponse>> {
    let Query(query) = query.map_err(|error| AppError::BadRequest(error.into()))?;
    let limit = match query.max_bytes {
        Some(0) => {
            return Err(AppError::BadRequest(anyhow::anyhow!(
                "maxBytes must be greater than zero"
            )));
        }
        Some(value) => value.min(MAX_SERIAL_LOG_BYTES),
        None => DEFAULT_SERIAL_LOG_BYTES,
    };
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let vm_name = name.clone();
    let summary = run_libvirt(move || vm::get_summary(&connect_uri, &vm_name)).await?;
    let Some(serial_path_str) = summary.serial_log else {
        return Err(AppError::Vm(vm::VmApiError::NotFound(format!(
            "VM {name} has no serial log configured"
        ))));
    };
    let serial_path = PathBuf::from(&serial_path_str);
    if !serial_path.is_absolute() {
        return Err(AppError::Conflict(
            "VM serial log path is outside managed log root".to_string(),
        ));
    }
    let log_root = jobs
        .log_root()
        .canonicalize()
        .context("failed to resolve managed log root")?;
    let parent = serial_path.parent().ok_or_else(|| {
        AppError::Conflict("VM serial log path is outside managed log root".to_string())
    })?;
    let canonical_parent = match parent.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::Conflict(
                "VM serial log path is outside managed log root".to_string(),
            ));
        }
        Err(error) => return Err(AppError::Internal(error.into())),
    };
    if !canonical_parent.starts_with(&log_root) {
        return Err(AppError::Conflict(
            "VM serial log path is outside managed log root".to_string(),
        ));
    }
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(&serial_path)
        .await
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Err(AppError::Conflict(
                "VM serial log must be a regular file".to_string(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Json(VmSerialLogResponse {
                name,
                path: serial_path_str,
                total_bytes: 0,
                truncated: false,
                content: String::new(),
            }));
        }
        Err(error) => return Err(AppError::Internal(error.into())),
    };
    let metadata = file
        .metadata()
        .await
        .context("failed to inspect VM serial log")?;
    if !metadata.is_file() {
        return Err(AppError::Conflict(
            "VM serial log path is outside managed log root".to_string(),
        ));
    }
    let (total_bytes, buffer) = read_serial_tail(&mut file, metadata.len(), limit).await?;
    Ok(Json(VmSerialLogResponse {
        name,
        path: serial_path_str,
        total_bytes,
        truncated: total_bytes > buffer.len() as u64,
        content: String::from_utf8_lossy(&buffer).into_owned(),
    }))
}

async fn read_serial_tail(
    file: &mut tokio::fs::File,
    size: u64,
    limit: usize,
) -> Result<(u64, Vec<u8>)> {
    let offset = size.saturating_sub(limit as u64);
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let count = size - offset;
    let mut buffer = Vec::with_capacity(count as usize);
    file.take(count).read_to_end(&mut buffer).await?;
    if buffer.len() as u64 == count {
        return Ok((size, buffer));
    }
    // The file shrank after stat. Retry once against the new end.
    let size = file.metadata().await?.len();
    let offset = size.saturating_sub(limit as u64);
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    buffer.clear();
    file.take(size - offset).read_to_end(&mut buffer).await?;
    Ok((size, buffer))
}

#[utoipa::path(
    post,
    path = "/vms",
    tag = "vms",
    security(("bearerAuth" = [])),
    request_body = CreateVmRequest,
    responses(
        (status = CREATED, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn create_vm(
    State(state): State<AppState>,
    request: std::result::Result<Json<CreateVmRequest>, JsonRejection>,
) -> AppResult<(StatusCode, Json<vm::VmSummary>)> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let vm = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            let vm_name = request.name.clone();
            let image_ids = request
                .disks
                .iter()
                .map(|disk| disk.image_id.clone())
                .collect::<Vec<_>>();
            if let Some(job_id) = jobs.active_install_user(&vm_name, &image_ids)? {
                return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
                    "VM name or image is reserved by automated install job {job_id}"
                )));
            }
            let manifest = request
                .into_manifest(&jobs)
                .map_err(vm::VmApiError::InvalidRequest)?;
            reject_writable_backing_images(&jobs, &image_ids)?;
            ensure_manifest_networks_active(&connect_uri, &manifest)
                .map_err(vm::VmApiError::InvalidRequest)?;
            let attachments = vm::managed_image_attachments(&connect_uri, jobs.image_root())
                .map_err(vm::VmApiError::Internal)?;
            for attachment in attachments {
                if image_ids.contains(&attachment.image_id) {
                    return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
                        "image {} is already attached to VM {}",
                        attachment.image_id,
                        attachment.vm_name
                    )));
                }
            }
            let summary = vm::create_by_manifest(&connect_uri, manifest)?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok((StatusCode::CREATED, Json(vm)))
}

#[utoipa::path(
    put,
    path = "/vms/{name}",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    request_body = UpdateVmRequest,
    responses(
        (status = OK, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn update_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
    request: std::result::Result<Json<UpdateVmRequest>, JsonRejection>,
) -> AppResult<Json<vm::VmSummary>> {
    let request = api_json(request)?;
    let mut manifest = request.into_manifest();
    manifest.name = name;
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let vm_name = manifest.name.clone();
    let vm = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            let image_ids = jobs.managed_image_ids(
                manifest
                    .disks
                    .iter()
                    .filter_map(vm::VmDiskEntry::as_present)
                    .map(|disk| disk.path.as_path()),
            )?;
            let writable_image_ids = jobs.managed_image_ids(
                manifest
                    .disks
                    .iter()
                    .filter_map(vm::VmDiskEntry::as_present)
                    .filter(|disk| disk.readonly != Some(true))
                    .map(|disk| disk.path.as_path()),
            )?;
            reject_active_install(&jobs, &vm_name, &image_ids)?;
            reject_writable_backing_images(&jobs, &writable_image_ids)?;
            for attachment in vm::managed_image_attachments(&connect_uri, jobs.image_root())? {
                if attachment.vm_name != vm_name && image_ids.contains(&attachment.image_id) {
                    return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
                        "image {} is already attached to VM {}",
                        attachment.image_id,
                        attachment.vm_name
                    )));
                }
            }
            let summary = vm::apply_by_manifest(&connect_uri, manifest)?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok(Json(vm))
}

#[utoipa::path(
    post,
    path = "/vms/{name}/start",
    tag = "vm lifecycle",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn start_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    run_libvirt(move || {
        jobs.with_resource_lock(|| {
            reject_active_install(&jobs, &name, &[])?;
            vm::start_by_name(&connect_uri, &name)
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn run_locked_vm_action<T>(
    state: AppState,
    name: String,
    action: fn(&str, &str) -> vm::VmApiResult<T>,
) -> AppResult<StatusCode>
where
    T: Send + 'static,
{
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    run_libvirt(move || {
        jobs.with_resource_lock(|| {
            reject_active_install(&jobs, &name, &[])?;
            action(&connect_uri, &name).map(|_| ())
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/vms/{name}/reboot",
    tag = "vm lifecycle",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn reboot_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    run_locked_vm_action(state, name, vm::reboot_by_name).await
}

#[utoipa::path(
    post,
    path = "/vms/{name}/reset",
    tag = "vm lifecycle",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn reset_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    run_locked_vm_action(state, name, vm::reset_by_name).await
}

#[utoipa::path(
    post,
    path = "/vms/{name}/suspend",
    tag = "vm lifecycle",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn suspend_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    run_locked_vm_action(state, name, vm::suspend_by_name).await
}

#[utoipa::path(
    post,
    path = "/vms/{name}/resume",
    tag = "vm lifecycle",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn resume_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    run_locked_vm_action(state, name, vm::resume_by_name).await
}

#[utoipa::path(
    post,
    path = "/vms/{name}/shutdown",
    tag = "vm lifecycle",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn shutdown_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    run_libvirt(move || {
        jobs.with_resource_lock(|| {
            reject_active_install(&jobs, &name, &[])?;
            vm::shutdown_by_name(&connect_uri, &name, false)
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/vms/{name}/destroy",
    tag = "vm lifecycle",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn destroy_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    run_libvirt(move || {
        jobs.with_resource_lock(|| {
            reject_active_install(&jobs, &name, &[])?;
            vm::destroy_by_name(&connect_uri, &name)
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    delete,
    path = "/vms/{name}",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = NO_CONTENT),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn undefine_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    run_libvirt(move || {
        jobs.with_resource_lock(|| {
            reject_active_install(&jobs, &name, &[])?;
            vm::undefine_by_name(&connect_uri, &name)
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/install-jobs",
    tag = "install jobs",
    security(("bearerAuth" = [])),
    responses(
        (status = OK, body = [InstallJob]),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn list_install_jobs(State(state): State<AppState>) -> AppResult<Json<Vec<InstallJob>>> {
    let jobs = job_service(&state)?;
    Ok(Json(run_job_store(move || jobs.list()).await?))
}

#[utoipa::path(
    post,
    path = "/install-jobs",
    tag = "install jobs",
    security(("bearerAuth" = [])),
    request_body = FedoraInstallRequest,
    responses(
        (status = ACCEPTED, body = InstallJob),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn create_install_job(
    State(state): State<AppState>,
    request: std::result::Result<Json<FedoraInstallRequest>, JsonRejection>,
) -> AppResult<(StatusCode, Json<InstallJob>)> {
    let request = api_json(request)?;
    request.validate().map_err(AppError::BadRequest)?;
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let outcome = run_job_store(move || {
        jobs.create(request, |name| {
            Ok(vm::list_summaries(&connect_uri)?
                .into_iter()
                .any(|vm| vm.name == name))
        })
    })
    .await?;
    match outcome {
        InstallJobCreateOutcome::Created(job) => Ok((StatusCode::ACCEPTED, Json(*job))),
        InstallJobCreateOutcome::Conflict(detail) => Err(AppError::Conflict(detail)),
    }
}

fn reject_active_install(
    jobs: &JobService,
    vm_name: &str,
    image_ids: &[String],
) -> vm::VmApiResult<()> {
    if let Some(job_id) = jobs.active_install_user(vm_name, image_ids)? {
        return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
            "VM is reserved by automated install job {job_id}"
        )));
    }
    Ok(())
}

fn reject_writable_backing_images(jobs: &JobService, image_ids: &[String]) -> vm::VmApiResult<()> {
    for image_id in image_ids {
        if let Some(dependent_id) = jobs.managed_image_dependents(image_id)?.into_iter().next() {
            return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
                "image {image_id} is the backing image for managed overlay {dependent_id}"
            )));
        }
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/install-jobs/{id}",
    tag = "install jobs",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "Job ID")),
    responses(
        (status = OK, body = InstallJob),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn get_install_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<InstallJob>> {
    let jobs = job_service(&state)?;
    let job = run_job_store(move || jobs.get(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(job))
}

#[utoipa::path(
    post,
    path = "/install-jobs/{id}/cancel",
    tag = "install jobs",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "Job ID")),
    responses(
        (status = ACCEPTED, body = InstallJob),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn cancel_install_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<(StatusCode, Json<InstallJob>)> {
    let jobs = job_service(&state)?;
    let job = run_job_store(move || jobs.cancel(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[utoipa::path(
    get,
    path = "/images",
    tag = "resources",
    security(("bearerAuth" = [])),
    responses(
        (status = OK, body = [ManagedImageResponse]),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn list_images(State(state): State<AppState>) -> AppResult<Json<Vec<ManagedImageResponse>>> {
    let jobs = job_service(&state)?;
    let inventory_jobs = jobs.clone();
    let images = run_job_store(move || {
        inventory_jobs
            .list_images()?
            .into_iter()
            .map(|image| {
                let reserved_by_job_id = inventory_jobs.active_image_user(&image.id)?;
                Ok((image, reserved_by_job_id))
            })
            .collect::<Result<Vec<_>>>()
    })
    .await?;
    let connect_uri = state.connect_uri;
    let image_root = jobs.image_root().to_path_buf();
    let attachments =
        run_libvirt(move || vm::managed_image_attachments(&connect_uri, &image_root)).await?;
    Ok(Json(
        images
            .into_iter()
            .map(|(image, reserved_by_job_id)| {
                let image_attachments = attachments
                    .iter()
                    .filter(|attachment| attachment.image_id == image.id)
                    .cloned()
                    .collect();
                ManagedImageResponse::new(image, image_attachments, reserved_by_job_id)
            })
            .collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/images",
    tag = "resources",
    security(("bearerAuth" = [])),
    request_body = CreateImageRequest,
    responses(
        (status = CREATED, body = ManagedImageResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn create_image(
    State(state): State<AppState>,
    request: std::result::Result<Json<CreateImageRequest>, JsonRejection>,
) -> AppResult<(StatusCode, Json<ManagedImageResponse>)> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    jobs.validate_image_id(&request.id, request.format)
        .map_err(AppError::BadRequest)?;
    jobs.validate_image_size(request.size_bytes)
        .map_err(AppError::BadRequest)?;
    let outcome =
        run_job_store(move || jobs.create_image(&request.id, request.format, request.size_bytes))
            .await?;
    match outcome {
        ImageCreateOutcome::Created(image) => Ok((
            StatusCode::CREATED,
            Json(ManagedImageResponse::new(image, Vec::new(), None)),
        )),
        ImageCreateOutcome::Conflict(detail) => Err(AppError::Conflict(detail)),
    }
}

#[utoipa::path(
    put,
    path = "/images/{id}",
    tag = "resources",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "Managed image ID ending in .qcow2 or .raw")),
    request_body(content = inline(BinaryUpload), content_type = "application/octet-stream"),
    responses(
        (status = CREATED, body = ManagedImageResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn upload_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<(StatusCode, Json<ManagedImageResponse>)> {
    validate_upload_headers(&headers, state.max_image_upload_bytes)?;
    let jobs = job_service(&state)?;
    let expected_format = jobs
        .image_format_for_id(&id)
        .map_err(AppError::BadRequest)?;
    let _permit = state
        .image_uploads
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    let staging = jobs
        .create_image_staging_path()
        .map_err(AppError::Internal)?;
    let partial = receive_upload(
        body,
        state.max_image_upload_bytes,
        staging.clone(),
        "disk image",
    )
    .await?;

    let publish_jobs = jobs.clone();
    let publish_id = id.clone();
    let outcome =
        run_job_store(move || publish_jobs.publish_image(&publish_id, expected_format, &staging))
            .await?;
    let image = match outcome {
        ImagePublishOutcome::Created(image) => image,
        ImagePublishOutcome::Invalid(detail) => {
            return Err(AppError::BadRequest(anyhow::anyhow!(detail)));
        }
        ImagePublishOutcome::Conflict(detail) => return Err(AppError::Conflict(detail)),
    };
    drop(partial);
    Ok((
        StatusCode::CREATED,
        Json(ManagedImageResponse::new(image, Vec::new(), None)),
    ))
}

#[utoipa::path(
    post,
    path = "/images/{id}/clone",
    tag = "resources",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "Managed source image ID")),
    request_body = CloneImageRequest,
    responses(
        (status = CREATED, body = ManagedImageResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn clone_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    request: std::result::Result<Json<CloneImageRequest>, JsonRejection>,
) -> AppResult<(StatusCode, Json<ManagedImageResponse>)> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    jobs.validate_existing_image_id(&id)
        .map_err(AppError::BadRequest)?;
    jobs.validate_existing_image_id(&request.id)
        .map_err(AppError::BadRequest)?;
    let connect_uri = state.connect_uri;
    let outcome = run_job_store(move || {
        jobs.clone_image(&id, &request.id, |path| {
            vm::domains_using_image(&connect_uri, path)
        })
    })
    .await?;
    match outcome {
        ImageCloneOutcome::Created(image) => Ok((
            StatusCode::CREATED,
            Json(ManagedImageResponse::new(image, Vec::new(), None)),
        )),
        ImageCloneOutcome::NotFound => Err(AppError::NotFound),
        ImageCloneOutcome::InUse(detail) | ImageCloneOutcome::Conflict(detail) => {
            Err(AppError::Conflict(detail))
        }
    }
}

#[utoipa::path(
    post,
    path = "/images/{id}/resize",
    tag = "resources",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "Managed image ID")),
    request_body = ResizeImageRequest,
    responses(
        (status = OK, body = ManagedImageResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn resize_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    request: std::result::Result<Json<ResizeImageRequest>, JsonRejection>,
) -> AppResult<Json<ManagedImageResponse>> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    jobs.validate_existing_image_id(&id)
        .map_err(AppError::BadRequest)?;
    jobs.validate_image_size(request.size_bytes)
        .map_err(AppError::BadRequest)?;
    let connect_uri = state.connect_uri;
    let resize_jobs = jobs.clone();
    let outcome = run_job_store(move || {
        resize_jobs.resize_image(&id, request.size_bytes, |path| {
            vm::image_resize_blocker(&connect_uri, path, request.size_bytes)
        })
    })
    .await?;
    match outcome {
        ImageResizeOutcome::Resized(image) => {
            Ok(Json(ManagedImageResponse::new(image, Vec::new(), None)))
        }
        ImageResizeOutcome::NotFound => Err(AppError::NotFound),
        ImageResizeOutcome::InUse(detail) | ImageResizeOutcome::Conflict(detail) => {
            Err(AppError::Conflict(detail))
        }
    }
}

#[utoipa::path(
    delete,
    path = "/images/{id}",
    tag = "resources",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "Managed image ID")),
    responses(
        (status = NO_CONTENT),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn delete_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    let jobs = job_service(&state)?;
    jobs.validate_existing_image_id(&id)
        .map_err(AppError::BadRequest)?;
    let connect_uri = state.connect_uri;
    let delete_jobs = jobs.clone();
    let outcome = run_job_store(move || {
        delete_jobs.delete_image(&id, |path| vm::domains_using_image(&connect_uri, path))
    })
    .await?;
    match outcome {
        ImageDeleteOutcome::Deleted => Ok(StatusCode::NO_CONTENT),
        ImageDeleteOutcome::NotFound => Err(AppError::NotFound),
        ImageDeleteOutcome::InUse(detail) => Err(AppError::Conflict(detail)),
    }
}

#[utoipa::path(
    put,
    path = "/vms/{name}/disks/{image_id}",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(
        ("name" = String, Path, description = "VM name"),
        ("image_id" = String, Path, description = "Managed image ID")
    ),
    request_body = AttachImageRequest,
    responses(
        (status = OK, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn attach_image(
    State(state): State<AppState>,
    Path((name, image_id)): Path<(String, String)>,
    request: std::result::Result<Json<AttachImageRequest>, JsonRejection>,
) -> AppResult<Json<vm::VmSummary>> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    jobs.validate_existing_image_id(&image_id)
        .map_err(AppError::BadRequest)?;
    let connect_uri = state.connect_uri;
    let summary = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            if let Some(job_id) = jobs.active_image_user(&image_id)? {
                return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
                    "image is reserved by automated install job {job_id}"
                )));
            }
            let image = jobs
                .inspect_image(&image_id)
                .map_err(vm::VmApiError::InvalidRequest)?;
            let format = image.format.ok_or_else(|| {
                vm::VmApiError::InvalidRequest(anyhow::anyhow!(
                    "image {image_id:?} is not a valid disk"
                ))
            })?;
            reject_writable_backing_images(&jobs, std::slice::from_ref(&image_id))?;
            for attachment in vm::managed_image_attachments(&connect_uri, jobs.image_root())? {
                if attachment.image_id == image_id && attachment.vm_name != name {
                    return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
                        "image is already attached to VM {}",
                        attachment.vm_name
                    )));
                }
            }
            let path = jobs
                .resolve_image(&image_id)
                .map_err(vm::VmApiError::InvalidRequest)?;
            let summary =
                vm::attach_managed_image(&connect_uri, &name, &path, format, request.bus)?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok(Json(summary))
}

#[utoipa::path(
    delete,
    path = "/vms/{name}/disks/{image_id}",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(
        ("name" = String, Path, description = "VM name"),
        ("image_id" = String, Path, description = "Managed image ID")
    ),
    responses(
        (status = OK, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn detach_image(
    State(state): State<AppState>,
    Path((name, image_id)): Path<(String, String)>,
) -> AppResult<Json<vm::VmSummary>> {
    let jobs = job_service(&state)?;
    jobs.validate_existing_image_id(&image_id)
        .map_err(AppError::BadRequest)?;
    let connect_uri = state.connect_uri;
    let summary = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            if let Some(job_id) = jobs.active_image_user(&image_id)? {
                return Err(vm::VmApiError::Conflict(anyhow::anyhow!(
                    "image is reserved by automated install job {job_id}"
                )));
            }
            let path = jobs
                .resolve_image(&image_id)
                .map_err(vm::VmApiError::InvalidRequest)?;
            let summary = vm::detach_managed_image(&connect_uri, &name, &path)?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok(Json(summary))
}

#[utoipa::path(
    post,
    path = "/vms/{name}/cdroms",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    request_body = AddCdromTrayRequest,
    responses(
        (status = CREATED, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn add_cdrom_tray(
    State(state): State<AppState>,
    Path(name): Path<String>,
    request: std::result::Result<Json<AddCdromTrayRequest>, JsonRejection>,
) -> AppResult<(StatusCode, Json<vm::VmSummary>)> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    if let Some(media_id) = request.media_id.as_deref() {
        jobs.validate_iso_id(media_id)
            .map_err(AppError::BadRequest)?;
    }
    let connect_uri = state.connect_uri;
    let summary = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            let media = request
                .media_id
                .as_deref()
                .map(|id| managed_iso_path(&jobs, id))
                .transpose()?;
            let summary =
                vm::add_managed_cdrom(&connect_uri, &name, &request.id, media.as_deref())?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok((StatusCode::CREATED, Json(summary)))
}

#[utoipa::path(
    put,
    path = "/vms/{name}/cdroms/{tray_id}/media",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(
        ("name" = String, Path, description = "VM name"),
        ("tray_id" = String, Path, description = "Stable CD-ROM tray ID")
    ),
    request_body = SetCdromMediaRequest,
    responses(
        (status = OK, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn set_cdrom_media(
    State(state): State<AppState>,
    Path((name, tray_id)): Path<(String, String)>,
    request: std::result::Result<Json<SetCdromMediaRequest>, JsonRejection>,
) -> AppResult<Json<vm::VmSummary>> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    jobs.validate_iso_id(&request.media_id)
        .map_err(AppError::BadRequest)?;
    let connect_uri = state.connect_uri;
    let summary = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            let media = managed_iso_path(&jobs, &request.media_id)?;
            let summary = vm::set_managed_cdrom_media(&connect_uri, &name, &tray_id, Some(&media))?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok(Json(summary))
}

#[utoipa::path(
    delete,
    path = "/vms/{name}/cdroms/{tray_id}/media",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(
        ("name" = String, Path, description = "VM name"),
        ("tray_id" = String, Path, description = "Stable CD-ROM tray ID")
    ),
    responses(
        (status = OK, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn eject_cdrom_media(
    State(state): State<AppState>,
    Path((name, tray_id)): Path<(String, String)>,
) -> AppResult<Json<vm::VmSummary>> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let summary = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            let summary = vm::set_managed_cdrom_media(&connect_uri, &name, &tray_id, None)?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok(Json(summary))
}

#[utoipa::path(
    delete,
    path = "/vms/{name}/cdroms/{tray_id}",
    tag = "vms",
    security(("bearerAuth" = [])),
    params(
        ("name" = String, Path, description = "VM name"),
        ("tray_id" = String, Path, description = "Stable CD-ROM tray ID")
    ),
    responses(
        (status = OK, body = vm::VmSummary),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn remove_cdrom_tray(
    State(state): State<AppState>,
    Path((name, tray_id)): Path<(String, String)>,
) -> AppResult<Json<vm::VmSummary>> {
    let jobs = job_service(&state)?;
    let connect_uri = state.connect_uri;
    let summary = run_libvirt(move || {
        jobs.with_resource_lock(|| {
            let summary = vm::remove_managed_cdrom(&connect_uri, &name, &tray_id)?;
            managed_vm_summary(&jobs, summary).map_err(vm::VmApiError::Internal)
        })
    })
    .await?;
    Ok(Json(summary))
}

#[utoipa::path(
    get,
    path = "/media",
    tag = "resources",
    security(("bearerAuth" = [])),
    responses(
        (status = OK, body = [ManagedIsoResponse]),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn list_media(State(state): State<AppState>) -> AppResult<Json<Vec<ManagedIsoResponse>>> {
    let jobs = job_service(&state)?;
    let inventory_jobs = jobs.clone();
    let isos = run_job_store(move || {
        inventory_jobs
            .list_media()?
            .into_iter()
            .map(|iso| {
                let reservations = inventory_jobs.active_media_users(&iso.id)?;
                Ok((iso, reservations))
            })
            .collect::<Result<Vec<_>>>()
    })
    .await?;
    let connect_uri = state.connect_uri;
    let media_root = jobs.media_root().to_path_buf();
    let attachments =
        run_libvirt(move || vm::managed_iso_attachments(&connect_uri, &media_root)).await?;
    Ok(Json(
        isos.into_iter()
            .map(|(iso, reservations)| {
                let iso_attachments = attachments
                    .iter()
                    .filter(|attachment| attachment.media_id == iso.id)
                    .cloned()
                    .collect();
                ManagedIsoResponse::new(iso, iso_attachments, reservations)
            })
            .collect(),
    ))
}

struct PartialUpload(PathBuf);

impl Drop for PartialUpload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn validate_upload_headers(headers: &HeaderMap, max_bytes: u64) -> AppResult<()> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if content_type != "application/octet-stream" {
        return Err(AppError::UnsupportedMediaType);
    }
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > max_bytes)
    {
        return Err(AppError::PayloadTooLarge);
    }
    Ok(())
}

async fn receive_upload(
    body: Body,
    max_bytes: u64,
    staging: PathBuf,
    kind: &str,
) -> AppResult<PartialUpload> {
    let partial = PartialUpload(staging.clone());
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&staging)
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    let mut stream = body.into_data_stream();
    let mut written = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| AppError::BadRequest(error.into()))?;
        written = written
            .checked_add(chunk.len() as u64)
            .ok_or(AppError::PayloadTooLarge)?;
        if written > max_bytes {
            return Err(AppError::PayloadTooLarge);
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| AppError::Internal(error.into()))?;
    }
    if written == 0 {
        return Err(AppError::BadRequest(anyhow::anyhow!(
            "{kind} upload must not be empty"
        )));
    }
    file.flush()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    file.sync_all()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    drop(file);
    Ok(partial)
}

#[utoipa::path(
    post,
    path = "/media/cloud-init",
    tag = "resources",
    security(("bearerAuth" = [])),
    request_body = CloudInitSeedRequest,
    responses(
        (status = CREATED, body = ManagedIsoResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn create_cloud_init_seed(
    State(state): State<AppState>,
    request: std::result::Result<Json<CloudInitSeedRequest>, JsonRejection>,
) -> AppResult<(StatusCode, Json<ManagedIsoResponse>)> {
    let request = api_json(request)?;
    request.validate().map_err(AppError::BadRequest)?;
    let jobs = job_service(&state)?;
    let seed_id = request.id.clone();
    let outcome = run_serialized_job(state.iso_uploads, move || {
        jobs.create_cloud_init_seed(&request)
    })
    .await?;
    let resource = match outcome {
        IsoPublishOutcome::Created(resource) => resource,
        IsoPublishOutcome::Exists => {
            return Err(AppError::Conflict(format!(
                "ISO {seed_id:?} already exists"
            )));
        }
    };
    Ok((
        StatusCode::CREATED,
        Json(ManagedIsoResponse::new(resource, Vec::new(), Vec::new())),
    ))
}

#[utoipa::path(
    put,
    path = "/media/{id}",
    tag = "resources",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "ISO ID")),
    request_body(content = inline(BinaryUpload), content_type = "application/octet-stream"),
    responses(
        (status = CREATED, body = ManagedIsoResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn upload_iso(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<(StatusCode, Json<ManagedIsoResponse>)> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if content_type != "application/octet-stream" {
        return Err(AppError::UnsupportedMediaType);
    }
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > state.max_iso_upload_bytes)
    {
        return Err(AppError::PayloadTooLarge);
    }

    let jobs = job_service(&state)?;
    jobs.validate_iso_id(&id).map_err(AppError::BadRequest)?;
    let _permit = state
        .iso_uploads
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    let staging = jobs.create_iso_staging_path().map_err(AppError::Internal)?;
    let partial = PartialUpload(staging.clone());
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .read(true)
        .open(&staging)
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    let mut stream = body.into_data_stream();
    let mut written = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| AppError::BadRequest(error.into()))?;
        written = written
            .checked_add(chunk.len() as u64)
            .ok_or(AppError::PayloadTooLarge)?;
        if written > state.max_iso_upload_bytes {
            return Err(AppError::PayloadTooLarge);
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| AppError::Internal(error.into()))?;
    }
    if written == 0 {
        return Err(AppError::BadRequest(anyhow::anyhow!(
            "ISO upload must not be empty"
        )));
    }
    file.flush()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    file.sync_all()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    file.seek(std::io::SeekFrom::Start(32_769))
        .await
        .map_err(|error| AppError::BadRequest(error.into()))?;
    let mut signature = [0_u8; 5];
    file.read_exact(&mut signature)
        .await
        .map_err(|_| AppError::BadRequest(anyhow::anyhow!("file is not a valid ISO9660 image")))?;
    if &signature != b"CD001" {
        return Err(AppError::BadRequest(anyhow::anyhow!(
            "file is not a valid ISO9660 image"
        )));
    }
    drop(file);

    let publish_jobs = jobs.clone();
    let publish_id = id.clone();
    let outcome = run_job_store(move || publish_jobs.publish_iso(&publish_id, &staging)).await?;
    let resource = match outcome {
        IsoPublishOutcome::Created(resource) => resource,
        IsoPublishOutcome::Exists => {
            return Err(AppError::Conflict(format!("ISO {id:?} already exists")));
        }
    };
    drop(partial);
    Ok((
        StatusCode::CREATED,
        Json(ManagedIsoResponse::new(resource, Vec::new(), Vec::new())),
    ))
}

#[utoipa::path(
    delete,
    path = "/media/{id}",
    tag = "resources",
    security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "ISO ID")),
    responses(
        (status = NO_CONTENT),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn delete_iso(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    let jobs = job_service(&state)?;
    jobs.validate_iso_id(&id).map_err(AppError::BadRequest)?;
    let connect_uri = state.connect_uri;
    let delete_jobs = jobs.clone();
    let outcome = run_job_store(move || {
        delete_jobs.delete_iso(&id, |path| vm::domains_using_media(&connect_uri, path))
    })
    .await?;
    match outcome {
        IsoDeleteOutcome::Deleted => Ok(StatusCode::NO_CONTENT),
        IsoDeleteOutcome::NotFound => Err(AppError::NotFound),
        IsoDeleteOutcome::InUse(detail) => Err(AppError::Conflict(detail)),
    }
}

fn job_service(state: &AppState) -> AppResult<JobService> {
    state
        .jobs
        .clone()
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("install job service is not configured")))
}

fn managed_vm_summary(jobs: &JobService, mut summary: vm::VmSummary) -> Result<vm::VmSummary> {
    for cdrom in &mut summary.cdroms {
        let Some(source) = cdrom.source_path.as_deref() else {
            continue;
        };
        cdrom.media_id = jobs.managed_media_id(FsPath::new(source))?;
        if cdrom.media_id.is_some() {
            cdrom.source_path = None;
        }
    }
    Ok(summary)
}

fn managed_iso_path(jobs: &JobService, id: &str) -> vm::VmApiResult<PathBuf> {
    let iso = jobs
        .inspect_iso(id)
        .map_err(|_| vm::VmApiError::NotFound(format!("managed ISO {id:?} was not found")))?;
    if iso.status != ManagedIsoStatus::Ready {
        return Err(vm::VmApiError::InvalidRequest(anyhow::anyhow!(
            "managed ISO {id:?} is not a valid ISO9660 image"
        )));
    }
    jobs.resolve_media(id).map_err(vm::VmApiError::Internal)
}

fn ready_iso_path(jobs: &JobService, id: &str) -> Result<PathBuf> {
    let iso = jobs.inspect_iso(id)?;
    if iso.status != ManagedIsoStatus::Ready {
        anyhow::bail!("managed ISO {id:?} is not a valid ISO9660 image");
    }
    jobs.resolve_media(id)
}

async fn run_job_store<T, F>(task: F) -> AppResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| {
            AppError::Internal(anyhow::Error::new(error).context("job store task panicked"))
        })?
        .map_err(AppError::Internal)
}

async fn run_serialized_job<T, F>(semaphore: Arc<Semaphore>, task: F) -> AppResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    run_job_store(move || {
        let _permit = permit;
        task()
    })
    .await
}

const VNC_TICKET_LIFETIME: Duration = Duration::from_secs(30);

#[utoipa::path(
    post,
    path = "/vms/{name}/vnc-ticket",
    tag = "vm console",
    security(("bearerAuth" = [])),
    params(("name" = String, Path, description = "VM name")),
    responses(
        (status = CREATED, body = VncTicketResponse),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn create_vnc_ticket(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<(StatusCode, Json<VncTicketResponse>)> {
    let connect_uri = state.connect_uri.clone();
    let vm_name = name.clone();
    run_libvirt(move || vm::vnc_endpoint_by_name_api(&connect_uri, &vm_name)).await?;

    let ticket = Uuid::new_v4().to_string();
    let expires_at = Instant::now() + VNC_TICKET_LIFETIME;
    let mut tickets = state.vnc_tickets.lock().map_err(|error| {
        AppError::Internal(anyhow::anyhow!("VNC ticket store lock poisoned: {error}"))
    })?;
    tickets.retain(|_, ticket| ticket.expires_at > Instant::now());
    tickets.insert(
        ticket.clone(),
        VncTicket {
            vm_name: name,
            expires_at,
        },
    );

    Ok((
        StatusCode::CREATED,
        Json(VncTicketResponse {
            ticket,
            expires_in_seconds: VNC_TICKET_LIFETIME.as_secs(),
        }),
    ))
}

#[utoipa::path(
    get,
    path = "/vms/{name}/vnc",
    tag = "vm console",
    params(
        ("name" = String, Path, description = "VM name"),
        ("ticket" = String, Query, description = "One-time VNC ticket")
    ),
    responses(
        (status = 101, description = "WebSocket upgrade"),
        (status = UNAUTHORIZED, body = ProblemDetails, content_type = "application/problem+json"),
        (status = FORBIDDEN, body = ProblemDetails, content_type = "application/problem+json")
    )
)]
async fn vnc_ws(
    State(state): State<AppState>,
    Path(name): Path<String>,
    query: std::result::Result<Query<VncTicketQuery>, QueryRejection>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok(Query(query)) = query else {
        return ProblemDetails::response(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            "The VNC ticket query parameter is required.",
        );
    };
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !origin_matches_host(origin, host) {
            tracing::warn!(%origin, %host, "rejected cross-origin VNC WebSocket");
            return ProblemDetails::response(
                StatusCode::FORBIDDEN,
                "Forbidden",
                "The WebSocket origin does not match the request host.",
            );
        }
    }
    if !consume_vnc_ticket(&state, &name, &query.ticket) {
        return ProblemDetails::response(
            StatusCode::UNAUTHORIZED,
            "Unauthorized",
            "A valid one-time VNC ticket is required.",
        );
    }

    let connect_uri = state.connect_uri;
    ws.on_upgrade(move |socket| async move {
        if let Err(error) = handle_vnc_upgrade(socket, connect_uri, name).await {
            tracing::debug!(%error, "VNC bridge closed with error");
        }
    })
    .into_response()
}

fn consume_vnc_ticket(state: &AppState, vm_name: &str, token: &str) -> bool {
    let Ok(mut tickets) = state.vnc_tickets.lock() else {
        tracing::error!("VNC ticket store lock poisoned");
        return false;
    };
    let Some(ticket) = tickets.get(token) else {
        return false;
    };
    if ticket.expires_at <= Instant::now() {
        tickets.remove(token);
        return false;
    }
    if ticket.vm_name != vm_name {
        return false;
    }
    tickets.remove(token);
    true
}

async fn require_bearer_token(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let supplied_token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|value| !value.is_empty());
    let authenticated = supplied_token
        .is_some_and(|token| state.api_token.as_bytes().ct_eq(token.as_bytes()).into());

    if authenticated {
        next.run(request).await
    } else {
        ProblemDetails::response(
            StatusCode::UNAUTHORIZED,
            "Unauthorized",
            "A valid bearer token is required.",
        )
    }
}

fn api_json<T>(request: std::result::Result<Json<T>, JsonRejection>) -> AppResult<T> {
    request.map(|Json(value)| value).map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            AppError::PayloadTooLarge
        } else {
            vm::VmApiError::InvalidRequest(anyhow::anyhow!(error.body_text())).into()
        }
    })
}

async fn api_not_found() -> Response {
    ProblemDetails::response(
        StatusCode::NOT_FOUND,
        "Not Found",
        "The API endpoint was not found.",
    )
}

fn origin_matches_host(origin: &str, host: &str) -> bool {
    let origin_authority = origin
        .trim_end_matches('/')
        .split("://")
        .nth(1)
        .unwrap_or(origin);
    !host.is_empty() && origin_authority.eq_ignore_ascii_case(host)
}

async fn run_libvirt<T, E, F>(task: F) -> AppResult<T>
where
    T: Send + 'static,
    E: Into<AppError> + Send + 'static,
    F: FnOnce() -> std::result::Result<T, E> + Send + 'static,
{
    let result = tokio::task::spawn_blocking(task).await.map_err(|error| {
        AppError::Internal(anyhow::Error::new(error).context("libvirt task panicked"))
    })?;
    result.map_err(Into::into)
}

async fn handle_vnc_upgrade(
    mut socket: WebSocket,
    connect_uri: String,
    name: String,
) -> Result<()> {
    let endpoint =
        match tokio::task::spawn_blocking(move || vm::vnc_endpoint_by_name(&connect_uri, &name))
            .await
            .context("libvirt task panicked")?
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                close_with_error(&mut socket, &error.to_string()).await;
                return Err(error);
            }
        };

    let host = endpoint.connect_host().to_string();
    let port = match endpoint.port_number() {
        Ok(port) => port,
        Err(error) => {
            close_with_error(&mut socket, &error.to_string()).await;
            return Err(error);
        }
    };
    let tcp = match TcpStream::connect((host.as_str(), port)).await {
        Ok(tcp) => tcp,
        Err(error) => {
            let error = anyhow::Error::new(error)
                .context(format!("failed to connect to VNC endpoint {host}:{port}"));
            close_with_error(&mut socket, &error.to_string()).await;
            return Err(error);
        }
    };

    bridge_vnc(socket, tcp).await
}

async fn close_with_error(socket: &mut WebSocket, reason: &str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: close_code::ERROR,
            reason: close_reason(reason).into(),
        })))
        .await;
}

fn close_reason(reason: &str) -> String {
    const MAX_REASON_BYTES: usize = 120;
    if reason.len() <= MAX_REASON_BYTES {
        return reason.to_string();
    }

    let mut end = MAX_REASON_BYTES;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &reason[..end])
}

async fn bridge_vnc(socket: WebSocket, tcp: TcpStream) -> Result<()> {
    let (mut ws_sender, mut ws_receiver) = socket.split();
    let (mut tcp_reader, mut tcp_writer) = tcp.into_split();

    let browser_to_vnc = async {
        while let Some(message) = ws_receiver.next().await {
            match message.context("failed to receive WebSocket message")? {
                Message::Binary(bytes) => {
                    tcp_writer.write_all(&bytes).await?;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }

        tcp_writer.shutdown().await?;
        Result::<()>::Ok(())
    };

    let vnc_to_browser = async {
        let mut buffer = vec![0; 16 * 1024];
        loop {
            let bytes_read = tcp_reader.read(&mut buffer).await?;
            if bytes_read == 0 {
                break;
            }

            ws_sender
                .send(Message::Binary(buffer[..bytes_read].to_vec().into()))
                .await
                .context("failed to send WebSocket message")?;
        }

        let _ = ws_sender.send(Message::Close(None)).await;
        Result::<()>::Ok(())
    };

    tokio::select! {
        result = browser_to_vnc => result,
        result = vnc_to_browser => result,
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            let _ = signal.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "qtr=info,tower_http=info".into());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libvirt::Connect;
    use axum::{body::Body, http::Request, routing::get};
    use tower::ServiceExt;
    use virt::{domain::Domain, sys};

    fn test_state() -> AppState {
        AppState {
            connect_uri: "test:///default".to_string(),
            api_token: Arc::from("test-token"),
            vnc_tickets: Arc::new(Mutex::new(HashMap::new())),
            jobs: None,
            max_image_upload_bytes: 1024,
            max_iso_upload_bytes: 1024,
            image_uploads: Arc::new(Semaphore::new(1)),
            iso_uploads: Arc::new(Semaphore::new(1)),
        }
    }

    fn web_args(api_token: Option<&str>, api_token_file: Option<PathBuf>) -> WebArgs {
        WebArgs {
            listen: "127.0.0.1:8080".parse().unwrap(),
            connect_uri: "test:///default".to_string(),
            web_dir: PathBuf::from("web/dist"),
            api_token: api_token.map(str::to_string),
            api_token_file,
            state_dir: PathBuf::from(".qtr/server"),
            image_root: PathBuf::from(".tmp/disks"),
            media_root: PathBuf::from(".tmp/iso"),
            log_root: PathBuf::from(".tmp/logs"),
            max_image_upload_bytes: 1024,
            max_iso_upload_bytes: 1024,
        }
    }

    #[test]
    fn loads_api_token_from_value_or_file() {
        assert_eq!(
            load_api_token(&web_args(Some("token"), None)).unwrap(),
            "token"
        );

        let directory = std::env::temp_dir().join(format!("qtr-token-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("api-token");
        std::fs::write(&path, "file-token\n").unwrap();
        assert_eq!(
            load_api_token(&web_args(None, Some(path))).unwrap(),
            "file-token"
        );
        assert!(load_api_token(&web_args(Some("bad token"), None)).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn update_request_keeps_disk_detach_out_of_http_api() {
        let present = r#"{
            "name": "vm",
            "disks": [{"id": "root", "path": "/tmp/root.qcow2", "format": "qcow2"}]
        }"#;
        let absent = r#"{
            "name": "vm",
            "disks": [{"id": "root", "state": "absent"}]
        }"#;
        let cdroms = r#"{
            "name": "vm",
            "disks": [{"id": "root", "path": "/tmp/root.qcow2", "format": "qcow2"}],
            "cdroms": []
        }"#;

        assert!(serde_json::from_str::<UpdateVmRequest>(present).is_ok());
        assert!(serde_json::from_str::<UpdateVmRequest>(absent).is_err());
        assert!(serde_json::from_str::<UpdateVmRequest>(cdroms).is_err());
    }

    #[test]
    fn update_request_distinguishes_omitted_null_and_configured_tuning() {
        let omitted: UpdateVmRequest = serde_json::from_str(
            r#"{"name":"vm","disks":[{"path":"/tmp/root.qcow2","format":"qcow2"}]}"#,
        )
        .unwrap();
        assert!(omitted.vcpu_tune.is_preserve());
        assert!(omitted.numa_tune.is_preserve());

        let removed: UpdateVmRequest = serde_json::from_str(
            r#"{"name":"vm","disks":[{"path":"/tmp/root.qcow2","format":"qcow2"}],"vcpuTune":null,"numaTune":null}"#,
        )
        .unwrap();
        assert_eq!(removed.vcpu_tune, vm::VmVcpuTuneConfig::Remove);
        assert_eq!(removed.numa_tune, vm::VmNumaTuneConfig::Remove);

        let configured: UpdateVmRequest = serde_json::from_str(
            r#"{"name":"vm","disks":[{"path":"/tmp/root.qcow2","format":"qcow2"}],"vcpuTune":{"vcpuPins":[{"vcpu":0,"cpuset":"2-3"}]},"numaTune":{"memory":{"mode":"strict","placement":"static","nodeset":"0"}}}"#,
        )
        .unwrap();
        assert_eq!(
            configured.vcpu_tune.as_ref().unwrap().vcpu_pins[0].cpuset,
            "2-3"
        );
        assert_eq!(
            configured
                .numa_tune
                .as_ref()
                .unwrap()
                .memory
                .as_ref()
                .unwrap()
                .nodeset
                .as_deref(),
            Some("0")
        );
    }

    #[tokio::test]
    async fn typed_errors_map_to_http_statuses() {
        let app = Router::new()
            .route(
                "/invalid",
                get(|| async {
                    Err::<StatusCode, AppError>(
                        vm::VmApiError::InvalidRequest(anyhow::anyhow!("bad input")).into(),
                    )
                }),
            )
            .route(
                "/missing",
                get(|| async {
                    Err::<StatusCode, AppError>(vm::VmApiError::NotFound("missing".into()).into())
                }),
            )
            .route(
                "/conflict",
                get(|| async {
                    Err::<StatusCode, AppError>(
                        vm::VmApiError::Conflict(anyhow::anyhow!("already exists")).into(),
                    )
                }),
            )
            .route(
                "/internal",
                get(|| async {
                    Err::<StatusCode, AppError>(
                        vm::VmApiError::Internal(anyhow::anyhow!("libvirt failed")).into(),
                    )
                }),
            );

        for (path, status, title) in [
            ("/invalid", StatusCode::BAD_REQUEST, "Bad Request"),
            ("/missing", StatusCode::NOT_FOUND, "Not Found"),
            ("/conflict", StatusCode::CONFLICT, "Conflict"),
            (
                "/internal",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/problem+json"
            );

            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["type"], "about:blank");
            assert_eq!(body["title"], title);
            assert_eq!(body["status"], status.as_u16());
        }
    }

    #[tokio::test]
    async fn bearer_authentication_protects_management_routes() {
        let state = test_state();
        let app = Router::new()
            .route("/", get(|| async { StatusCode::NO_CONTENT }))
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                require_bearer_token,
            ))
            .with_state(state);

        for authorization in [None, Some("Bearer wrong-token")] {
            let mut request = Request::get("/");
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/problem+json"
            );
        }

        let response = app
            .oneshot(
                Request::get("/")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn cancelled_serialized_job_retains_permit_until_worker_exits() {
        let semaphore = Arc::new(Semaphore::new(1));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task_semaphore = semaphore.clone();
        let task = tokio::spawn(async move {
            run_serialized_job(task_semaphore, move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok::<_, anyhow::Error>(())
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .expect("worker did not start in time")
            .expect("worker exited before signaling start");

        task.abort();
        tokio::task::yield_now().await;
        assert!(semaphore.try_acquire().is_err());
        release_tx.send(()).unwrap();
        for _ in 0..100 {
            if semaphore.available_permits() == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("worker did not release serialized job permit");
    }

    #[tokio::test]
    async fn vm_detail_preserves_not_found_status() {
        let directory =
            std::env::temp_dir().join(format!("qtr-web-detail-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
        );
        let name = format!("qtr-missing-{}", Uuid::new_v4());
        let response = router
            .oneshot(
                Request::get(format!("/api/v1/vms/{name}"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["status"], 404);
        assert_eq!(body["detail"], name);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn guest_status_reports_inactive_test_driver_domain_without_agent() {
        // Isolate process-global libvirt test-driver mutations.
        if crate::test_support::in_subprocess() {
            return;
        }
        let connect_uri = "test:///default";
        let connection = Connect::open(Some(connect_uri)).unwrap();
        let template = Domain::lookup_by_name(&connection, "test").unwrap();
        let mut xml = template.get_xml_desc(sys::VIR_DOMAIN_XML_INACTIVE).unwrap();
        let name = format!("qtr-guest-status-test-{}", Uuid::new_v4());
        xml = xml.replacen("<name>test</name>", &format!("<name>{name}</name>"), 1);
        let uuid_start = xml.find("<uuid>").unwrap() + "<uuid>".len();
        let uuid_end = xml[uuid_start..].find("</uuid>").unwrap() + uuid_start;
        xml.replace_range(uuid_start..uuid_end, &Uuid::new_v4().to_string());
        let domain = Domain::define_xml(&connection, &xml).unwrap();

        let router = app(
            connect_uri.to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            None,
        );
        let path = format!("/api/v1/vms/{name}/guest-status");
        let unauthorized = router
            .clone()
            .oneshot(Request::get(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = router
            .oneshot(
                Request::get(&path)
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["name"], name);
        assert_eq!(body["domainState"], "shutoff");
        assert_eq!(body["guestAgentReady"], false);
        assert_eq!(body["networkInterfacesAvailable"], false);
        assert_eq!(body["interfaces"], serde_json::json!([]));
        assert!(body["observedAtMs"].as_u64().is_some());

        domain.undefine().unwrap();
    }

    #[tokio::test]
    async fn fault_lifecycle_endpoints_enforce_auth_and_state_semantics() {
        // Isolate process-global libvirt test-driver mutations.
        if crate::test_support::in_subprocess() {
            return;
        }
        let directory =
            std::env::temp_dir().join(format!("qtr-web-lifecycle-test-{}", Uuid::new_v4()));
        let connect_uri = "test:///default";
        let connection = Connect::open(Some(connect_uri)).unwrap();
        let template = Domain::lookup_by_name(&connection, "test").unwrap();
        let mut xml = template.get_xml_desc(sys::VIR_DOMAIN_XML_INACTIVE).unwrap();
        let name = format!("qtr-lifecycle-test-{}", Uuid::new_v4());
        xml = xml.replacen("<name>test</name>", &format!("<name>{name}</name>"), 1);
        let uuid_start = xml.find("<uuid>").unwrap() + "<uuid>".len();
        let uuid_end = xml[uuid_start..].find("</uuid>").unwrap() + uuid_start;
        xml.replace_range(uuid_start..uuid_end, &Uuid::new_v4().to_string());
        let domain = Domain::define_xml(&connection, &xml).unwrap();
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: connect_uri.to_string(),
        })
        .unwrap();
        let router = app(
            connect_uri.to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
        );

        let response = router
            .clone()
            .oneshot(
                Request::post(format!("/api/v1/vms/{name}/reset"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        for action in ["reboot", "reset", "suspend", "resume"] {
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/api/v1/vms/{name}/{action}"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT, "{action}");
        }

        domain.create().unwrap();
        for action in ["suspend", "suspend"] {
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/api/v1/vms/{name}/{action}"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{action}");
            assert_eq!(domain.get_state().unwrap().0, sys::VIR_DOMAIN_PAUSED);
        }
        for action in ["resume", "resume"] {
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/api/v1/vms/{name}/{action}"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{action}");
            assert_eq!(domain.get_state().unwrap().0, sys::VIR_DOMAIN_RUNNING);
        }

        for action in ["reset", "reboot"] {
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/api/v1/vms/{name}/{action}"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{action}");
        }

        for action in ["reboot", "reset", "suspend", "resume"] {
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/api/v1/vms/missing-{name}/{action}"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{action}");
        }

        if domain.is_active().unwrap() {
            domain.destroy().unwrap();
        }
        domain.undefine().unwrap();
        drop(router);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn fault_lifecycle_endpoint_rejects_matching_install_reservation() {
        let directory =
            std::env::temp_dir().join(format!("qtr-web-lifecycle-job-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let request: FedoraInstallRequest = serde_json::from_value(serde_json::json!({
            "name": "test",
            "mediaId": "installer.iso",
            "imageId": "test.qcow2",
            "sshAuthorizedKey": "ssh-ed25519 AAAA"
        }))
        .unwrap();
        let reservation = jobs.create_install_reservation_for_test(&request).unwrap();
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
        );

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/vms/test/reset")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["title"], "Conflict");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(&reservation.id))
        );

        drop(router);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn fault_lifecycle_endpoint_waits_for_resource_lock() {
        // Isolate process-global libvirt test-driver mutations.
        if crate::test_support::in_subprocess() {
            return;
        }
        let directory =
            std::env::temp_dir().join(format!("qtr-web-lifecycle-lock-test-{}", Uuid::new_v4()));
        let connect_uri = "test:///default";
        let connection = Connect::open(Some(connect_uri)).unwrap();
        let template = Domain::lookup_by_name(&connection, "test").unwrap();
        let mut xml = template.get_xml_desc(sys::VIR_DOMAIN_XML_INACTIVE).unwrap();
        let name = format!("qtr-lifecycle-lock-test-{}", Uuid::new_v4());
        xml = xml.replacen("<name>test</name>", &format!("<name>{name}</name>"), 1);
        let uuid_start = xml.find("<uuid>").unwrap() + "<uuid>".len();
        let uuid_end = xml[uuid_start..].find("</uuid>").unwrap() + uuid_start;
        xml.replace_range(uuid_start..uuid_end, &Uuid::new_v4().to_string());
        let domain = Domain::define_xml(&connection, &xml).unwrap();
        domain.create().unwrap();
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: connect_uri.to_string(),
        })
        .unwrap();
        let router = app(
            connect_uri.to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs.clone()),
        );

        let (lock_entered_tx, lock_entered_rx) = std::sync::mpsc::channel();
        let (release_lock_tx, release_lock_rx) = std::sync::mpsc::channel();
        let lock_jobs = jobs.clone();
        let lock_holder = std::thread::spawn(move || {
            lock_jobs
                .with_resource_lock(|| {
                    lock_entered_tx.send(()).unwrap();
                    release_lock_rx.recv().unwrap();
                    Ok::<_, anyhow::Error>(())
                })
                .unwrap();
        });
        lock_entered_rx.recv().unwrap();

        let path = format!("/api/v1/vms/{name}/suspend");
        let mut action = tokio::spawn(
            router.clone().oneshot(
                Request::post(path)
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            ),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut action)
                .await
                .is_err()
        );
        assert_eq!(domain.get_state().unwrap().0, sys::VIR_DOMAIN_RUNNING);

        release_lock_tx.send(()).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(1), action)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(domain.get_state().unwrap().0, sys::VIR_DOMAIN_PAUSED);
        lock_holder.join().unwrap();

        domain.destroy().unwrap();
        domain.undefine().unwrap();
        drop(router);
        drop(jobs);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn openapi_document_describes_versioned_bearer_api() {
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            None,
        );
        let response = router
            .oneshot(
                Request::get("/api/v1/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let document: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(document["openapi"], "3.1.0");
        assert!(document["paths"]["/api/v1/vms"].is_object());
        assert!(document["paths"]["/api/v1/vms/{name}/guest-status"].is_object());
        assert_eq!(
            document["paths"]["/api/v1/vms/{name}/guest-status"]["get"]["security"][0],
            serde_json::json!({"bearerAuth": []})
        );
        for action in ["reboot", "reset", "suspend", "resume"] {
            let path = format!("/api/v1/vms/{{name}}/{action}");
            let operation = &document["paths"].get(&path).unwrap()["post"];
            assert_eq!(
                operation["security"][0],
                serde_json::json!({"bearerAuth": []})
            );
            assert!(operation["responses"]["409"].is_object());
            assert!(operation["responses"]["500"].is_object());
        }
        assert!(
            document["paths"]["/api/v1/vms/{name}/guest-status"]["get"]["responses"]["409"]
                .is_object()
        );
        assert!(document["paths"]["/api/v1/install-jobs"].is_object());
        assert!(document["paths"]["/api/v1/images"].is_object());
        assert!(document["paths"]["/api/v1/media"].is_object());
        assert!(document["paths"]["/api/v1/media/cloud-init"].is_object());
        assert!(document["paths"]["/api/v1/networks"].is_object());
        for path in ["/api/v1/images/{id}", "/api/v1/media/{id}"] {
            let schema = &document["paths"][path]["put"]["requestBody"]["content"]["application/octet-stream"]
                ["schema"];
            assert_eq!(schema["type"], "string");
            assert_eq!(schema["format"], "binary");
        }
        assert!(document["paths"]["/api/v1/session"].is_object());
        let create_properties = &document["components"]["schemas"]["CreateVmRequest"]["properties"];
        assert!(create_properties["resources"].is_object());
        assert!(create_properties["networkId"].is_object());
        assert!(create_properties["mediaId"].is_object());
        assert!(create_properties["memoryGiB"].is_null());
        let update_properties = &document["components"]["schemas"]["UpdateVmRequest"]["properties"];
        assert!(update_properties["vcpuTune"]["oneOf"].is_array());
        assert!(update_properties["numaTune"]["oneOf"].is_array());
        let cloud_init_properties =
            &document["components"]["schemas"]["CloudInitSeedRequest"]["properties"];
        assert_eq!(cloud_init_properties["id"]["maxLength"], 255);
        assert_eq!(cloud_init_properties["instanceId"]["maxLength"], 255);
        assert_eq!(cloud_init_properties["localHostname"]["maxLength"], 253);
        assert_eq!(cloud_init_properties["userData"]["maxLength"], 1_048_576);
        assert!(
            document["paths"]["/api/v1/media/cloud-init"]["post"]["responses"]["413"].is_object()
        );
        let install_properties =
            &document["components"]["schemas"]["FedoraInstallRequest"]["properties"];
        assert!(install_properties["mediaId"].is_object());
        assert!(install_properties["imageId"].is_object());
        assert!(install_properties["iso"].is_null());
        assert!(install_properties["disk"].is_null());
        assert_eq!(
            document["components"]["securitySchemes"]["bearerAuth"]["scheme"],
            "bearer"
        );
    }

    #[tokio::test]
    async fn cloud_init_endpoint_accepts_escaped_payloads_above_default_json_limit() {
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            None,
        );
        let body = serde_json::to_vec(&serde_json::json!({
            "id": "node-1.iso",
            "instanceId": "node-1",
            "localHostname": "node-1",
            "userData": "\u{1}".repeat(400_000),
        }))
        .unwrap();
        assert!(body.len() > 2 * 1024 * 1024);
        assert!(body.len() < MAX_CLOUD_INIT_JSON_BYTES);

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/media/cloud-init")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let response = router
            .oneshot(
                Request::post("/api/v1/media/cloud-init")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(vec![b' '; MAX_CLOUD_INIT_JSON_BYTES + 1]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn app_exposes_only_the_versioned_management_api() {
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            None,
        );

        let response = router
            .clone()
            .oneshot(Request::get("/api/v1/vms").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = router
            .clone()
            .oneshot(Request::get("/api/vms").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );

        let response = router
            .oneshot(
                Request::get("/api/v1/session")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn install_api_uses_managed_resource_ids() {
        let directory = std::env::temp_dir().join(format!("qtr-web-job-test-{}", Uuid::new_v4()));
        let media = directory.join("media");
        let images = directory.join("images");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&images).unwrap();
        std::fs::write(media.join("Fedora.iso"), b"iso").unwrap();
        std::fs::write(images.join("reserved.qcow2"), b"disk").unwrap();
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images,
            media,
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let app = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
        );

        let response = app
            .clone()
            .oneshot(
                Request::get("/api/v1/media")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let resources: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(resources[0]["id"], "Fedora.iso");

        for (id, status) in [
            ("wrong.raw", StatusCode::BAD_REQUEST),
            ("reserved.qcow2", StatusCode::CONFLICT),
        ] {
            let request = serde_json::json!({
                "id": id,
                "format": "qcow2",
                "sizeBytes": 1_073_741_824_u64
            });
            let response = app
                .clone()
                .oneshot(
                    Request::post("/api/v1/images")
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(request.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
        }

        let request = serde_json::json!({
            "name": "fedora-test",
            "mediaId": "../Fedora.iso",
            "imageId": "fedora-test.qcow2",
            "sshAuthorizedKey": "ssh-ed25519 AAAA test"
        });
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/install-jobs")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );

        let request = serde_json::json!({
            "name": "fedora-test",
            "mediaId": "Fedora.iso",
            "imageId": "reserved.qcow2",
            "sshAuthorizedKey": "ssh-ed25519 AAAA test"
        });
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/install-jobs")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn disk_upload_staging_is_private_and_removed_on_drop() {
        let directory =
            std::env::temp_dir().join(format!("qtr-upload-staging-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let staging = directory.join("image.partial");
        let partial = receive_upload(
            Body::from(b"staged bytes".as_slice()),
            1024,
            staging.clone(),
            "disk image",
        )
        .await
        .unwrap();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&staging).unwrap().permissions()
            ) & 0o777,
            0o600
        );
        drop(partial);
        assert!(!staging.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn disk_image_upload_is_streamed_validated_and_cloneable() {
        let directory =
            std::env::temp_dir().join(format!("qtr-web-image-upload-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("isos"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let qcow2_source = directory.join("source.qcow2");
        crate::disk::create_image(&qcow2_source, crate::config::DiskFormat::Qcow2, "1048576")
            .unwrap();
        let qcow2 = std::fs::read(&qcow2_source).unwrap();
        let raw_source = directory.join("source.raw");
        crate::disk::create_image(&raw_source, crate::config::DiskFormat::Raw, "1048576").unwrap();
        let raw = std::fs::read(&raw_source).unwrap();
        let overlay_source = directory.join("external-backing.qcow2");
        crate::disk::create_overlay(&overlay_source, &raw_source, crate::config::DiskFormat::Raw)
            .unwrap();
        let external_backing = std::fs::read(&overlay_source).unwrap();
        let external_data_source = directory.join("external-data.qcow2");
        let external_data_file = directory.join("external-data.raw");
        let status = std::process::Command::new("qemu-img")
            .args(["create", "-f", "qcow2", "-o"])
            .arg(format!(
                "data_file={},data_file_raw=on",
                external_data_file.display()
            ))
            .arg(&external_data_source)
            .arg("1048576")
            .status()
            .unwrap();
        assert!(status.success());
        let external_data = std::fs::read(&external_data_source).unwrap();
        let oversized_virtual_source = directory.join("oversized-virtual.qcow2");
        crate::disk::create_image(
            &oversized_virtual_source,
            crate::config::DiskFormat::Qcow2,
            &(crate::jobs::MAX_IMAGE_SIZE_BYTES + 1).to_string(),
        )
        .unwrap();
        let oversized_virtual = std::fs::read(&oversized_virtual_source).unwrap();
        let max_image_upload_bytes = 2 * 1024 * 1024;
        let router = app_with_upload_limits(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
            max_image_upload_bytes,
            40_000,
        );
        let upload = |id: &str, bytes: Vec<u8>| {
            Request::put(format!("/api/v1/images/{id}"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(bytes))
                .unwrap()
        };

        let response = router
            .clone()
            .oneshot(upload("debian.qcow2", qcow2.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let image: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(image["format"], "qcow2");
        assert_eq!(image["backingImageId"], serde_json::Value::Null);
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(directory.join("images/debian.qcow2"))
                    .unwrap()
                    .permissions()
            ) & 0o777,
            0o660
        );

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/images/debian.qcow2/clone")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":"node-1.qcow2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = router
            .clone()
            .oneshot(upload("debian.qcow2", qcow2.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = router
            .clone()
            .oneshot(upload("scratch.raw", raw))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = router
            .clone()
            .oneshot(upload("mismatch.raw", qcow2.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!directory.join("images/mismatch.raw").exists());

        let response = router
            .clone()
            .oneshot(upload("invalid.qcow2", b"not a disk image".to_vec()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!directory.join("images/invalid.qcow2").exists());

        let response = router
            .clone()
            .oneshot(upload("oversized-virtual.qcow2", oversized_virtual))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!directory.join("images/oversized-virtual.qcow2").exists());

        let response = router
            .clone()
            .oneshot(upload("external-backing.qcow2", external_backing))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!directory.join("images/external-backing.qcow2").exists());

        let response = router
            .clone()
            .oneshot(upload("external-data.qcow2", external_data))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!directory.join("images/external-data.qcow2").exists());

        let response = router
            .clone()
            .oneshot(
                Request::put("/api/v1/images/wrong-content-type.qcow2")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(qcow2.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            problem["detail"],
            "Uploads require application/octet-stream."
        );

        let response = router
            .clone()
            .oneshot(
                Request::put("/api/v1/images/declared-too-large.qcow2")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(
                        header::CONTENT_LENGTH,
                        (max_image_upload_bytes + 1).to_string(),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            problem["detail"],
            "The upload exceeds the configured size limit."
        );

        let response = router
            .clone()
            .oneshot(upload(
                "streamed-too-large.raw",
                vec![0_u8; (max_image_upload_bytes + 1) as usize],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(!directory.join("images/streamed-too-large.raw").exists());

        assert_eq!(
            std::fs::read_dir(directory.join("images/.uploads"))
                .unwrap()
                .count(),
            0
        );
        drop(router);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn iso_upload_is_atomic_limited_and_deletable() {
        let directory = std::env::temp_dir().join(format!("qtr-web-iso-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("isos"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let router = app_with_iso_limit(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
            40_000,
        );
        let mut iso = vec![0_u8; 32_774];
        iso[32_769..32_774].copy_from_slice(b"CD001");

        let upload = || {
            Request::put("/api/v1/media/test.iso")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(iso.clone()))
                .unwrap()
        };
        let response = router.clone().oneshot(upload()).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert!(directory.join("isos/test.iso").is_file());

        let response = router.clone().oneshot(upload()).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = router
            .clone()
            .oneshot(
                Request::put("/api/v1/media/not-an-iso.iso")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(Body::from(vec![0_u8; 32_774]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!directory.join("isos/not-an-iso.iso").exists());

        let response = router
            .clone()
            .oneshot(
                Request::put("/api/v1/media/large.iso")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, "40001")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let response = router
            .clone()
            .oneshot(
                Request::delete("/api/v1/media/test.iso")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(!directory.join("isos/test.iso").exists());

        drop(router);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn managed_image_clone_reports_and_protects_backing_image() {
        let directory = std::env::temp_dir().join(format!("qtr-web-clone-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("isos"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        assert!(matches!(
            jobs.create_image("base.raw", crate::config::DiskFormat::Raw, 1024 * 1024)
                .unwrap(),
            ImageCreateOutcome::Created(_)
        ));
        assert!(matches!(
            jobs.create_image("base.qcow2", crate::config::DiskFormat::Qcow2, 1024 * 1024)
                .unwrap(),
            ImageCreateOutcome::Created(_)
        ));
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
        );

        let clone_request = || {
            Request::post("/api/v1/images/base.raw/clone")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"id":"node-1.qcow2"}"#))
                .unwrap()
        };
        let response = router.clone().oneshot(clone_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let image: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(image["format"], "qcow2");
        assert_eq!(image["backingImageId"], "base.raw");

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/images/base.qcow2/clone")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":"node-2.qcow2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let image: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(image["backingImageId"], "base.qcow2");

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/vms")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{
                            "name":"backing-image-user",
                            "resources":{"vcpus":1,"memoryMib":512},
                            "disks":[{"imageId":"base.raw","format":"raw","bus":"virtio-blk"}],
                            "networkId":"default",
                            "mediaId":null,
                            "console":{"graphics":"none","serialLog":false}
                        }"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = router.clone().oneshot(clone_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/images/missing.raw/clone")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":"missing-overlay.qcow2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/images/base.raw/resize")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"sizeBytes":2097152}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = router
            .clone()
            .oneshot(
                Request::delete("/api/v1/images/base.raw")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = router
            .clone()
            .oneshot(
                Request::delete("/api/v1/images/node-1.qcow2")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(directory.join("images/base.raw").is_file());

        for id in ["node-2.qcow2", "base.qcow2"] {
            let response = router
                .clone()
                .oneshot(
                    Request::delete(format!("/api/v1/images/{id}"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        }

        let response = router
            .clone()
            .oneshot(
                Request::delete("/api/v1/images/base.raw")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            std::fs::read_dir(directory.join("images/.uploads"))
                .unwrap()
                .count(),
            0
        );

        drop(router);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn managed_image_lifecycle_is_safe_and_complete() {
        // Isolate process-global libvirt test-driver mutations.
        if crate::test_support::in_subprocess() {
            return;
        }
        // The test driver forgets domains when its last connection is closed.
        let _test_driver = Connect::open(Some("test:///default")).unwrap();
        let directory = std::env::temp_dir().join(format!("qtr-web-image-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("isos"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        for id in ["root.qcow2", "data.qcow2"] {
            assert!(matches!(
                jobs.create_image(id, crate::config::DiskFormat::Qcow2, 1024 * 1024)
                    .unwrap(),
                ImageCreateOutcome::Created(_)
            ));
        }
        let name = format!("qtr-image-test-{}", Uuid::new_v4());
        let request: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": name,
            "resources": { "vcpus": 1, "memoryMib": 512 },
            "disks": [{
                "imageId": "root.qcow2",
                "format": "qcow2",
                "bus": "virtio-blk"
            }],
            "networkId": "default",
            "mediaId": null,
            "console": { "graphics": "none", "serialLog": false }
        }))
        .unwrap();
        vm::create_by_manifest("test:///default", request.into_manifest(&jobs).unwrap()).unwrap();
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
        );

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/images/root.qcow2/clone")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":"busy-clone.qcow2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let attach = Request::put(format!("/api/v1/vms/{name}/disks/data.qcow2"))
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"bus":"virtio-blk"}"#))
            .unwrap();
        let response = router.clone().oneshot(attach).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .clone()
            .oneshot(
                Request::get("/api/v1/images")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let images: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let data = images
            .as_array()
            .unwrap()
            .iter()
            .find(|image| image["id"] == "data.qcow2")
            .unwrap();
        assert_eq!(data["format"], "qcow2");
        assert_eq!(data["attachments"][0]["vmName"], name);

        let response = router
            .clone()
            .oneshot(
                Request::delete("/api/v1/images/data.qcow2")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        vm::start_by_name("test:///default", &name).unwrap();
        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/images/data.qcow2/resize")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"sizeBytes":2097152}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        vm::destroy_by_name("test:///default", &name).unwrap();

        let response = router
            .clone()
            .oneshot(
                Request::post("/api/v1/images/data.qcow2/resize")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"sizeBytes":2097152}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .clone()
            .oneshot(
                Request::delete(format!("/api/v1/vms/{name}/disks/data.qcow2"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .clone()
            .oneshot(
                Request::delete("/api/v1/images/data.qcow2")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        vm::undefine_by_name("test:///default", &name).unwrap();
        drop(router);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn managed_cdrom_lifecycle_supports_multiple_trays() {
        // Isolate process-global libvirt test-driver mutations.
        if crate::test_support::in_subprocess() {
            return;
        }
        // The test driver forgets domains when its last connection is closed.
        let _test_driver = Connect::open(Some("test:///default")).unwrap();
        let directory = std::env::temp_dir().join(format!("qtr-web-cdrom-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("isos"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        assert!(matches!(
            jobs.create_image("root.qcow2", crate::config::DiskFormat::Qcow2, 1024 * 1024)
                .unwrap(),
            ImageCreateOutcome::Created(_)
        ));
        for id in ["first.iso", "second.iso"] {
            let mut iso = vec![0_u8; 32_774];
            iso[32_769..32_774].copy_from_slice(b"CD001");
            std::fs::write(jobs.media_root().join(id), iso).unwrap();
        }
        let name = format!("qtr-cdrom-test-{}", Uuid::new_v4());
        let request: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": name,
            "resources": { "vcpus": 1, "memoryMib": 512 },
            "disks": [{
                "imageId": "root.qcow2",
                "format": "qcow2",
                "bus": "virtio-blk"
            }],
            "networkId": "default",
            "mediaId": null,
            "console": { "graphics": "none", "serialLog": false }
        }))
        .unwrap();
        vm::create_by_manifest("test:///default", request.into_manifest(&jobs).unwrap()).unwrap();
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs),
        );

        for (id, media_id) in [("installer", Some("first.iso")), ("tools", None)] {
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/api/v1/vms/{name}/cdroms"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::json!({ "id": id, "mediaId": media_id }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
        }

        vm::start_by_name("test:///default", &name).unwrap();

        let response = router
            .clone()
            .oneshot(
                Request::post(format!("/api/v1/vms/{name}/cdroms"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":"running-add","mediaId":null}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = router
            .clone()
            .oneshot(
                Request::put(format!("/api/v1/vms/{name}/cdroms/tools/media"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"mediaId":"second.iso"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let live_device_update_supported = response.status() == StatusCode::OK;
        let response = if live_device_update_supported {
            response
        } else {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let detail = problem["detail"].as_str().unwrap();
            assert!(detail.contains("virDomainUpdateDeviceFlags"), "{detail}");

            // Older libvirt test drivers cannot update live devices. The API has
            // already rolled back the persistent definition, so retry it inactive.
            vm::destroy_by_name("test:///default", &name).unwrap();
            router
                .clone()
                .oneshot(
                    Request::put(format!("/api/v1/vms/{name}/cdroms/tools/media"))
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"mediaId":"second.iso"}"#))
                        .unwrap(),
                )
                .await
                .unwrap()
        };
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let summary: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(summary["cdroms"].as_array().unwrap().len(), 2);
        assert!(
            summary["cdroms"]
                .as_array()
                .unwrap()
                .iter()
                .any(|cdrom| { cdrom["id"] == "tools" && cdrom["mediaId"] == "second.iso" })
        );

        let response = router
            .clone()
            .oneshot(
                Request::delete(format!("/api/v1/vms/{name}/cdroms/tools/media"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        if live_device_update_supported {
            vm::destroy_by_name("test:///default", &name).unwrap();
        }

        let response = router
            .clone()
            .oneshot(
                Request::delete(format!("/api/v1/vms/{name}/cdroms/installer"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        vm::undefine_by_name("test:///default", &name).unwrap();
        drop(router);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn serial_log_limit_is_optional_query_parameter() {
        let doc = serde_json::to_value(openapi_document()).unwrap();
        let params = &doc["paths"]["/api/v1/vms/{name}/serial-log"]["get"]["parameters"];
        let limit = params
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "maxBytes")
            .unwrap();
        assert_eq!(limit["in"], "query");
        assert_ne!(limit["required"], true);
    }

    #[test]
    fn committed_openapi_document_is_current() {
        let generated = format!(
            "{}\n",
            serde_json::to_string_pretty(&openapi_document()).unwrap()
        );
        assert_eq!(generated, include_str!("../openapi/qtr-v1.json"));
    }

    #[test]
    fn vnc_tickets_are_scoped_and_single_use() {
        let state = test_state();
        state.vnc_tickets.lock().unwrap().insert(
            "ticket".to_string(),
            VncTicket {
                vm_name: "vm-one".to_string(),
                expires_at: Instant::now() + Duration::from_secs(1),
            },
        );

        assert!(!consume_vnc_ticket(&state, "vm-two", "ticket"));
        assert!(consume_vnc_ticket(&state, "vm-one", "ticket"));
        assert!(!consume_vnc_ticket(&state, "vm-one", "ticket"));
    }

    #[test]
    fn create_vm_request_resolves_only_managed_resources() {
        let directory = std::env::temp_dir().join(format!("qtr-create-vm-test-{}", Uuid::new_v4()));
        let media = directory.join("media");
        let images = directory.join("images");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&images).unwrap();
        for id in ["installer.iso", "tools.iso"] {
            let mut iso = vec![0_u8; 32_774];
            iso[32_769..32_774].copy_from_slice(b"CD001");
            std::fs::write(media.join(id), iso).unwrap();
        }
        crate::disk::create_image(
            &images.join("system.qcow2"),
            crate::config::DiskFormat::Qcow2,
            "1048576",
        )
        .unwrap();
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: images.clone(),
            media: media.clone(),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let request: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": "managed-vm",
            "resources": { "vcpus": 2, "memoryMib": 1536 },
            "disks": [{
                "imageId": "system.qcow2",
                "format": "qcow2",
                "bus": "virtio-blk"
            }],
            "networkId": "default",
            "mediaId": "installer.iso",
            "console": { "graphics": "vnc", "serialLog": true }
        }))
        .unwrap();
        let manifest = request.into_manifest(&jobs).unwrap();
        assert_eq!(manifest.memory.unwrap().size_mib, 1536);
        assert_eq!(manifest.boot.unwrap(), ["cdrom", "hd"]);
        assert_eq!(manifest.cdrom.unwrap(), media.join("installer.iso"));
        assert_eq!(
            manifest.disks[0].as_present().unwrap().path,
            images.join("system.qcow2")
        );
        assert_eq!(
            manifest.serial_log.unwrap(),
            directory.join("logs/managed-vm.serial.log")
        );

        let request: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": "multi-media-vm",
            "resources": { "vcpus": 2, "memoryMib": 1536 },
            "disks": [{
                "imageId": "system.qcow2",
                "format": "qcow2",
                "bus": "virtio-blk"
            }],
            "networkId": "default",
            "cdroms": [
                { "id": "installer", "mediaId": "installer.iso" },
                { "id": "tools", "mediaId": null }
            ],
            "console": { "graphics": "vnc", "serialLog": false }
        }))
        .unwrap();
        let manifest = request.into_manifest(&jobs).unwrap();
        let cdroms = manifest.cdroms.unwrap();
        assert_eq!(cdroms.len(), 2);
        assert_eq!(cdroms[0].as_present().unwrap().id, "installer");
        assert_eq!(
            cdroms[0].as_present().unwrap().media.as_deref(),
            Some(media.join("installer.iso").as_path())
        );
        assert!(cdroms[1].as_present().unwrap().media.is_none());

        drop(jobs);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn origin_matches_host_accepts_same_origin() {
        assert!(origin_matches_host(
            "http://127.0.0.1:8080",
            "127.0.0.1:8080"
        ));
        assert!(origin_matches_host(
            "https://vm.example.com",
            "vm.example.com"
        ));
        assert!(origin_matches_host(
            "http://LOCALHOST:8080/",
            "localhost:8080"
        ));
        assert!(origin_matches_host("http://[::1]:8080", "[::1]:8080"));
    }

    #[test]
    fn origin_matches_host_rejects_foreign_origins() {
        assert!(!origin_matches_host(
            "http://evil.example.com",
            "127.0.0.1:8080"
        ));
        assert!(!origin_matches_host(
            "http://127.0.0.1:8080.evil.example.com",
            "127.0.0.1:8080"
        ));
        assert!(!origin_matches_host(
            "http://127.0.0.1:9090",
            "127.0.0.1:8080"
        ));
        assert!(!origin_matches_host("http://127.0.0.1:8080", ""));
    }

    #[test]
    fn create_vm_request_validates_multi_nic_interfaces() {
        let directory = std::env::temp_dir().join(format!("qtr-multinic-req-{}", Uuid::new_v4()));
        let images = directory.join("images");
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: images.clone(),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        jobs.create_image(
            "system.qcow2",
            crate::config::DiskFormat::Qcow2,
            1024 * 1024,
        )
        .unwrap();

        let both: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": "bad-both",
            "resources": { "vcpus": 1, "memoryMib": 256 },
            "disks": [{ "imageId": "system.qcow2", "format": "qcow2", "bus": "virtio-blk" }],
            "networkId": "default",
            "interfaces": [{ "id": "mgmt", "networkId": "default" }],
            "console": { "graphics": "none", "serialLog": false }
        }))
        .unwrap();
        assert!(both.into_manifest(&jobs).is_err());

        let neither: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": "bad-neither",
            "resources": { "vcpus": 1, "memoryMib": 256 },
            "disks": [{ "imageId": "system.qcow2", "format": "qcow2", "bus": "virtio-blk" }],
            "console": { "graphics": "none", "serialLog": false }
        }))
        .unwrap();
        assert!(neither.into_manifest(&jobs).is_err());

        let empty: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": "bad-empty",
            "resources": { "vcpus": 1, "memoryMib": 256 },
            "disks": [{ "imageId": "system.qcow2", "format": "qcow2", "bus": "virtio-blk" }],
            "interfaces": [],
            "console": { "graphics": "none", "serialLog": false }
        }))
        .unwrap();
        assert!(empty.into_manifest(&jobs).is_err());

        let multi: CreateVmRequest = serde_json::from_value(serde_json::json!({
            "name": "good-multi",
            "resources": { "vcpus": 2, "memoryMib": 512 },
            "disks": [{ "imageId": "system.qcow2", "format": "qcow2", "bus": "virtio-blk" }],
            "interfaces": [
                { "id": "mgmt", "networkId": "default", "mac": "52:54:00:aa:bb:cc" },
                { "id": "peer", "networkId": "default", "mtu": 1450 }
            ],
            "console": { "graphics": "none", "serialLog": false }
        }))
        .unwrap();
        let manifest = multi.into_manifest(&jobs).unwrap();
        assert!(manifest.network.is_none());
        let interfaces = manifest.interfaces.unwrap();
        assert_eq!(interfaces.len(), 2);
        assert_eq!(
            interfaces[0].as_present().unwrap().mac.as_deref(),
            Some("52:54:00:aa:bb:cc")
        );
        assert_eq!(
            interfaces[1].as_present().unwrap().mtu,
            vm::VmOptionalValue::configured(1450)
        );

        drop(jobs);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn serial_tail_recovers_after_truncation() {
        let path = std::env::temp_dir().join(format!("qtr-tail-{}", Uuid::new_v4()));
        std::fs::write(&path, "0123456789abcdef").unwrap();
        let mut file = tokio::fs::File::open(&path).await.unwrap();
        let size = file.metadata().await.unwrap().len();
        std::fs::write(&path, "new").unwrap();
        std::fs::remove_file(&path).unwrap();
        let (total, bytes) = read_serial_tail(&mut file, size, 6).await.unwrap();
        assert_eq!(total, 3);
        assert_eq!(bytes, b"new");
    }

    #[tokio::test]
    async fn serial_log_endpoint_tails_and_confines_paths() {
        if crate::test_support::in_subprocess() {
            return;
        }
        let directory = std::env::temp_dir().join(format!("qtr-serial-log-{}", Uuid::new_v4()));
        let _keepalive = crate::libvirt::Connect::open(Some("test:///default")).unwrap();
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        jobs.create_image("root.qcow2", crate::config::DiskFormat::Qcow2, 1024 * 1024)
            .unwrap();
        let name = format!("qtr-serial-{}", Uuid::new_v4());
        let no_log_name = format!("qtr-nolog-{}", Uuid::new_v4());
        let outside_name = format!("qtr-outside-{}", Uuid::new_v4());
        let router = app(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "test-token".to_string(),
            Some(jobs.clone()),
        );

        let create_vm = |vm_name: &str, serial_log: bool| {
            let request: CreateVmRequest = serde_json::from_value(serde_json::json!({
                "name": vm_name,
                "resources": { "vcpus": 1, "memoryMib": 128 },
                "disks": [{ "imageId": "root.qcow2", "format": "qcow2", "bus": "virtio-blk" }],
                "networkId": "default",
                "console": { "graphics": "none", "serialLog": serial_log }
            }))
            .unwrap();
            vm::create_by_manifest("test:///default", request.into_manifest(&jobs).unwrap())
                .unwrap();
        };
        create_vm(&name, true);
        create_vm(&no_log_name, false);

        // Create a VM whose serial log points outside the managed log root.
        let outside_log = directory.join("outside.log");
        std::fs::write(&outside_log, "secret").unwrap();
        let outside_manifest = serde_json::from_value::<CreateVmRequest>(serde_json::json!({
            "name": outside_name,
            "resources": { "vcpus": 1, "memoryMib": 128 },
            "disks": [{ "imageId": "root.qcow2", "format": "qcow2", "bus": "virtio-blk" }],
            "networkId": "default",
            "console": { "graphics": "none", "serialLog": false }
        }))
        .unwrap()
        .pipe_manifest(&jobs, Some(outside_log.clone()));
        vm::create_by_manifest("test:///default", outside_manifest).unwrap();

        let fetch = |uri: &str| {
            let router = router.clone();
            let uri = uri.to_string();
            async move {
                router
                    .oneshot(
                        Request::get(uri)
                            .header(header::AUTHORIZATION, "Bearer test-token")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        };

        // Missing file returns empty response before first boot.
        let response = fetch(&format!("/api/v1/vms/{name}/serial-log")).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "unexpected status {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["totalBytes"], 0);
        assert_eq!(body["truncated"], false);
        assert_eq!(body["content"], "");

        // Populated file returns full content and supports tail truncation.
        let log_path = jobs.serial_log_path(&name).unwrap();
        std::fs::write(&log_path, "0123456789abcdef").unwrap();
        let response = fetch(&format!("/api/v1/vms/{name}/serial-log?maxBytes=6")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["totalBytes"], 16);
        assert_eq!(body["truncated"], true);
        assert_eq!(body["content"], "abcdef");

        // Zero maxBytes is rejected.
        let response = fetch(&format!("/api/v1/vms/{name}/serial-log?maxBytes=0")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // VM without serial log returns 404.
        let response = fetch(&format!("/api/v1/vms/{no_log_name}/serial-log")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // Path outside log root returns 409.
        let response = fetch(&format!("/api/v1/vms/{outside_name}/serial-log")).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);

        drop(router);
        drop(jobs);
        std::fs::remove_dir_all(directory).unwrap();
    }

    impl CreateVmRequest {
        fn pipe_manifest(self, jobs: &JobService, serial_log: Option<PathBuf>) -> vm::VmManifest {
            let mut manifest = self.into_manifest(jobs).unwrap();
            manifest.serial_log = serial_log;
            manifest
        }
    }
}
