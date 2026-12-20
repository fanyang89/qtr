use super::*;
use crate::libvirt::Connect;
use crate::runs::{self, Run, RunResource};
use serde_json::{Value, json};
use virt::domain::Domain;

fn managed_serial_path(jobs: &JobService, resource: &RunResource) -> anyhow::Result<PathBuf> {
    let uuid = uuid::Uuid::parse_str(&resource.token)?;
    jobs.serial_log_path(&format!("{}.{uuid}", resource.id))
}

fn serial_snapshot(jobs: &JobService, resource: &RunResource) -> anyhow::Result<Value> {
    use rustix::fs::OFlags;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(managed_serial_path(jobs, resource)?)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "expected regular log");
    let offset = meta.len().saturating_sub(MAX_SERIAL_LOG_BYTES as u64);
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.take(meta.len() - offset).read_to_end(&mut data)?;
    Ok(
        json!({"totalBytes":meta.len(),"truncated":offset>0 || data.len() as u64 != meta.len(),
        "capturedAtMs":runs::now_ms(),"content":String::from_utf8_lossy(&data)}),
    )
}

fn vm_request(resource: &RunResource) -> Option<CreateVmRequest> {
    match serde_json::from_str(&resource.request).ok()? {
        RunCreateRequest::Vm { request } => Some(request),
        _ => None,
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct Evidence {
    manifest: Value,
    run: Run,
    topology: Vec<Value>,
    events: Vec<runs::RunEvent>,
    serial: std::collections::BTreeMap<String, Value>,
}

#[utoipa::path(get, path = "/runs/{id}/evidence", tag = "runs", security(("bearerAuth" = [])),
    params(("id" = String, Path)),
    responses((status = OK, body = Evidence), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn evidence(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Evidence>> {
    let jobs = job_service(&state)?;
    locked(jobs, move |jobs| {
        let mut run = jobs.runs.get(&id)?.ok_or(AppError::NotFound)?;
        let mut events = jobs.runs.list_events(&id)?.ok_or(AppError::NotFound)?;
        // Diagnostics can contain host paths and command lines.
        for event in &mut events {
            if let Some(detail) = event.detail.as_object_mut() {
                detail.remove("error");
            }
        }
        for fault in &mut run.faults {
            fault.error = None;
        }
        let mut topology = Vec::new();
        let mut serial = std::collections::BTreeMap::new();
        let mut issues = Vec::new();
        for resource in run.resources.iter().filter(|r| r.kind == "vm") {
            let name = &resource.id;
            let Some(vm) = vm_request(resource) else {
                issues.push(format!("{name}: missing VM metadata"));
                continue;
            };
            topology.push(
                json!({"name":name,"resources":vm.resources,"disks":vm.disks,
                "networkId":vm.network_id,"interfaces":vm.interfaces,"state":resource.state}),
            );
            if !vm.console.serial_log {
                issues.push(format!("{name}: serial disabled"));
                continue;
            }
            let saved = jobs.runs.serial(&id, name).ok().flatten();
            let snapshot = if resource.state == "ready"
                && owned_domain(&state.connect_uri, resource)
                    .ok()
                    .flatten()
                    .is_some()
            {
                serial_snapshot(&jobs, resource).ok().or(saved)
            } else {
                saved
            };
            if let Some(log) = snapshot {
                if log["truncated"] == true {
                    issues.push(format!("{name}: serial truncated"));
                }
                serial.insert(name.clone(), log);
            } else {
                issues.push(format!("{name}: serial unavailable"));
            }
        }
        let manifest = json!({"version":1,"qtrVersion":env!("CARGO_PKG_VERSION"),"runId":id,
            "collectedAtMs":runs::now_ms(),"partial":!issues.is_empty(),"issues":issues});
        Ok(Json(Evidence {
            manifest,
            run,
            topology,
            events,
            serial,
        }))
    })
    .await
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum RunCreateRequest {
    ImageClone {
        #[serde(rename = "sourceImageId")]
        source_image_id: String,
        request: CloneImageRequest,
    },
    CloudInit {
        request: CloudInitSeedRequest,
    },
    Vm {
        request: CreateVmRequest,
    },
}

async fn locked<T: Send + 'static>(
    jobs: JobService,
    operation: impl FnOnce(JobService) -> AppResult<T> + Send + 'static,
) -> AppResult<T> {
    let permit = jobs
        .runs
        .gate
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| AppError::Internal(error.into()))?;
    // Keep serialization inside the worker even if the HTTP request is cancelled.
    run_libvirt(move || {
        let _permit = permit;
        operation(jobs)
    })
    .await
}

fn conflict(error: anyhow::Error) -> AppError {
    AppError::Conflict(error.to_string())
}

#[utoipa::path(put, path = "/runs/{id}", tag = "runs", security(("bearerAuth" = [])),
    params(("id" = String, Path, description = "Stable caller-chosen run ID")),
    responses((status = OK, body = Run), (status = BAD_REQUEST, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn create_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Run>> {
    runs::validate_run_id(&id).map_err(AppError::BadRequest)?;
    let jobs = job_service(&state)?;
    locked(jobs, move |jobs| Ok(Json(jobs.runs.create(&id)?))).await
}

#[utoipa::path(get, path = "/runs", tag = "runs", security(("bearerAuth" = [])),
    responses((status = OK, body = [Run]), (status = UNAUTHORIZED, body = ProblemDetails),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn list_runs(State(state): State<AppState>) -> AppResult<Json<Vec<Run>>> {
    locked(job_service(&state)?, |jobs| Ok(Json(jobs.runs.list()?))).await
}

#[utoipa::path(get, path = "/runs/{id}", tag = "runs", security(("bearerAuth" = [])),
    params(("id" = String, Path)),
    responses((status = OK, body = Run), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn get_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Run>> {
    locked(job_service(&state)?, move |jobs| {
        Ok(Json(jobs.runs.get(&id)?.ok_or(AppError::NotFound)?))
    })
    .await
}

#[utoipa::path(get, path = "/runs/{id}/events", tag = "runs", security(("bearerAuth" = [])),
    params(("id" = String, Path)),
    responses((status = OK, body = [runs::RunEvent]), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn list_run_events(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<runs::RunEvent>>> {
    locked(job_service(&state)?, move |jobs| {
        Ok(Json(jobs.runs.list_events(&id)?.ok_or(AppError::NotFound)?))
    })
    .await
}

#[utoipa::path(get, path = "/runs/{id}/faults", tag = "faults", security(("bearerAuth" = [])),
    params(("id" = String, Path)),
    responses((status = OK, body = [runs::RunFault]), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn list_run_faults(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<runs::RunFault>>> {
    locked(job_service(&state)?, move |jobs| {
        let run = jobs.runs.get(&id)?.ok_or(AppError::NotFound)?;
        Ok(Json(run.faults))
    })
    .await
}

#[utoipa::path(post, path = "/runs/{id}/faults", tag = "faults", security(("bearerAuth" = [])),
    params(("id" = String, Path)), request_body = crate::fault::InjectFaultRequest,
    responses((status = CREATED, body = runs::RunFault), (status = BAD_REQUEST, body = ProblemDetails),
        (status = FORBIDDEN, body = ProblemDetails), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = CONFLICT, body = ProblemDetails),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn inject_fault(
    State(state): State<AppState>,
    Path(id): Path<String>,
    request: std::result::Result<Json<crate::fault::InjectFaultRequest>, JsonRejection>,
) -> AppResult<(StatusCode, Json<runs::RunFault>)> {
    let request = api_json(request)?;
    let uri = state.connect_uri.clone();
    let fault = locked(job_service(&state)?, move |jobs| {
        jobs.with_resource_lock(|| {
            Ok(crate::fault::apply_fault(
                &uri,
                &jobs.runs,
                jobs.image_root(),
                &id,
                request,
            )?)
        })
    })
    .await?;
    Ok((StatusCode::CREATED, Json(fault)))
}

#[utoipa::path(get, path = "/runs/{id}/faults/{faultId}/observe", tag = "faults", security(("bearerAuth" = [])),
    params(("id" = String, Path), ("faultId" = String, Path)),
    responses((status = OK, body = crate::fault::FaultObservation), (status = FORBIDDEN, body = ProblemDetails),
        (status = NOT_FOUND, body = ProblemDetails), (status = UNAUTHORIZED, body = ProblemDetails),
        (status = CONFLICT, body = ProblemDetails), (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn observe_run_fault(
    State(state): State<AppState>,
    Path((id, fault_id)): Path<(String, String)>,
) -> AppResult<Json<crate::fault::FaultObservation>> {
    let uri = state.connect_uri.clone();
    locked(job_service(&state)?, move |jobs| {
        let fault = jobs
            .runs
            .get_fault(&id, &fault_id)?
            .ok_or(AppError::NotFound)?;
        let observation = crate::fault::observe_fault(&uri, &fault)?;
        jobs.runs.observe(&id, &observation)?;
        Ok(Json(observation))
    })
    .await
}

#[utoipa::path(post, path = "/runs/{id}/faults/{faultId}/heal", tag = "faults", security(("bearerAuth" = [])),
    params(("id" = String, Path), ("faultId" = String, Path)),
    responses((status = OK, body = runs::RunFault), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = CONFLICT, body = ProblemDetails),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn heal_run_fault(
    State(state): State<AppState>,
    Path((id, fault_id)): Path<(String, String)>,
) -> AppResult<Json<runs::RunFault>> {
    let uri = state.connect_uri.clone();
    locked(job_service(&state)?, move |jobs| {
        let fault = jobs
            .runs
            .get_fault(&id, &fault_id)?
            .ok_or(AppError::NotFound)?;
        if fault.state == "healed" {
            return Ok(Json(fault));
        }
        Ok(Json(heal_one_fault(&jobs, &uri, &fault)?))
    })
    .await
}

#[utoipa::path(post, path = "/runs/{id}/faults/heal-all", tag = "faults", security(("bearerAuth" = [])),
    params(("id" = String, Path)),
    responses((status = OK, body = [runs::RunFault]), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = CONFLICT, body = ProblemDetails),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn heal_all_run_faults(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<runs::RunFault>>> {
    let uri = state.connect_uri.clone();
    locked(job_service(&state)?, move |jobs| {
        jobs.runs.get(&id)?.ok_or(AppError::NotFound)?;
        for fault in jobs.runs.list_unhealed_faults(&id)? {
            heal_one_fault(&jobs, &uri, &fault)?;
        }
        let run = jobs.runs.get(&id)?.ok_or(AppError::NotFound)?;
        Ok(Json(run.faults))
    })
    .await
}

fn heal_one_fault(
    jobs: &JobService,
    uri: &str,
    fault: &runs::RunFault,
) -> AppResult<runs::RunFault> {
    jobs.runs.set_fault_state(&fault.id, "healing", None)?;
    match jobs.with_resource_lock(|| crate::fault::heal_fault(uri, fault)) {
        Ok(()) => Ok(jobs.runs.set_fault_state(&fault.id, "healed", None)?),
        Err(error) => {
            let message = format!("{error:#}");
            jobs.runs
                .set_fault_state(&fault.id, "failed", Some(&message))?;
            Err(AppError::Conflict(format!(
                "failed to heal fault {}: {message}",
                fault.id
            )))
        }
    }
}

fn owned_domain(uri: &str, resource: &RunResource) -> AppResult<Option<Domain>> {
    let connection = Connect::open(Some(uri)).map_err(|e| AppError::Internal(e.into()))?;
    match Domain::lookup_by_name(&connection, &resource.id) {
        Ok(domain) => {
            if domain
                .get_uuid_string()
                .map_err(|e| AppError::Internal(e.into()))?
                != resource.token
            {
                return Err(AppError::Conflict(format!(
                    "VM identity mismatch: {}",
                    resource.id
                )));
            }
            Ok(Some(domain))
        }
        Err(e) if e.code() == virt::error::ErrorNumber::NoDomain => Ok(None),
        Err(e) => Err(AppError::Internal(e.into())),
    }
}

fn check_resource(jobs: &JobService, uri: &str, resource: &RunResource) -> AppResult<bool> {
    match resource.kind.as_str() {
        "vm" => Ok(owned_domain(uri, resource)?.is_some()),
        "image" => runs::check_file(jobs.image_root(), resource).map_err(conflict),
        "media" => runs::check_file(jobs.media_root(), resource).map_err(conflict),
        _ => Err(AppError::Internal(anyhow::anyhow!(
            "unknown recorded resource kind"
        ))),
    }
}

#[utoipa::path(post, path = "/runs/{id}/resources", tag = "runs", security(("bearerAuth" = [])),
    params(("id" = String, Path)), request_body = RunCreateRequest,
    responses((status = OK, body = RunResource), (status = BAD_REQUEST, body = ProblemDetails),
        (status = NOT_FOUND, body = ProblemDetails), (status = UNAUTHORIZED, body = ProblemDetails),
        (status = CONFLICT, body = ProblemDetails), (status = PAYLOAD_TOO_LARGE, body = ProblemDetails),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn create_resource(
    State(state): State<AppState>,
    Path(id): Path<String>,
    request: std::result::Result<Json<RunCreateRequest>, JsonRejection>,
) -> AppResult<Json<RunResource>> {
    let request = api_json(request)?;
    let jobs = job_service(&state)?;
    let uri = state.connect_uri;
    // Bound seed generation with the same semaphore as the ordinary seed API.
    let iso_permit = if matches!(request, RunCreateRequest::CloudInit { .. }) {
        Some(
            state
                .iso_uploads
                .acquire_owned()
                .await
                .map_err(|e| AppError::Internal(e.into()))?,
        )
    } else {
        None
    };
    locked(jobs, move |jobs| {
        let _iso_permit = iso_permit;
        let (kind, resource_id) = match &request {
            RunCreateRequest::ImageClone {
                source_image_id,
                request,
            } => {
                jobs.validate_existing_image_id(source_image_id)
                    .map_err(AppError::BadRequest)?;
                jobs.validate_existing_image_id(&request.id)
                    .map_err(AppError::BadRequest)?;
                ("image", request.id.clone())
            }
            RunCreateRequest::CloudInit { request } => {
                request.validate().map_err(AppError::BadRequest)?;
                ("media", request.id.clone())
            }
            RunCreateRequest::Vm { request } => {
                runs::validate_run_id(&request.name).map_err(AppError::BadRequest)?;
                request.network_interfaces().map_err(AppError::BadRequest)?;
                ("vm", request.name.clone())
            }
        };
        jobs.runs.get(&id)?.ok_or(AppError::NotFound)?;
        let intent = serde_json::to_string(&request).map_err(|e| AppError::Internal(e.into()))?;
        let mut resource = jobs
            .runs
            .reserve(&id, kind, &resource_id, &intent)
            .map_err(conflict)?;
        if jobs.with_resource_lock(|| check_resource(&jobs, &uri, &resource))? {
            if resource.state != "ready" {
                jobs.runs.resource_state(&resource, "ready")?;
                resource.state = "ready".to_string();
            }
            return Ok(Json(resource));
        }
        if resource.state != "creating" {
            return Err(AppError::Conflict(
                "recorded resource is missing; clean up the run instead of recreating it"
                    .to_string(),
            ));
        }
        let root = match kind {
            "image" => Some(jobs.image_root()),
            "media" => Some(jobs.media_root()),
            _ => None,
        };
        if root.is_some_and(|root| runs::pin_path(root, &resource).exists()) {
            return Err(AppError::Conflict(
                "unpublished or removed pinned resource; clean up the run".to_string(),
            ));
        }
        match request {
            RunCreateRequest::ImageClone {
                source_image_id,
                request,
            } => {
                match jobs.clone_image_observed(
                    &source_image_id,
                    &request.id,
                    |path| vm::domains_using_image(&uri, path),
                    |path| runs::pin_file(jobs.image_root(), &resource, path),
                )? {
                    ImageCloneOutcome::Created(_) => {}
                    ImageCloneOutcome::NotFound => return Err(AppError::NotFound),
                    ImageCloneOutcome::InUse(detail) | ImageCloneOutcome::Conflict(detail) => {
                        return Err(AppError::Conflict(detail));
                    }
                }
            }
            RunCreateRequest::CloudInit { request } => {
                match jobs.create_cloud_init_seed_observed(&request, |path| {
                    runs::pin_file(jobs.media_root(), &resource, path)
                })? {
                    IsoPublishOutcome::Created(_) => {}
                    IsoPublishOutcome::Exists => {
                        return Err(AppError::Conflict("media already exists".to_string()));
                    }
                }
            }
            RunCreateRequest::Vm { mut request } => {
                jobs.with_resource_lock(|| -> AppResult<()> {
                    let mut slices = Vec::new();
                    for (index, disk) in request.disks.iter_mut().enumerate() {
                        if disk.block_faults.take() != Some(true) {
                            continue;
                        }
                        if disk.format != crate::config::DiskFormat::Raw
                            || disk.bus != vm::VmDiskBus::VirtioBlk
                        {
                            return Err(AppError::BadRequest(anyhow::anyhow!(
                                "blockFaults requires raw virtio-blk"
                            )));
                        }
                        let image = crate::fault::block::owned(
                            &jobs.runs.get(&id)?.ok_or(AppError::NotFound)?,
                            "image",
                            &disk.image_id,
                        )
                        .map_err(conflict)?;
                        if !runs::check_file(jobs.image_root(), &image).map_err(conflict)? {
                            return Err(AppError::Conflict("missing managed clone".into()));
                        }
                        slices.push((
                            index,
                            std::fs::metadata(jobs.image_root().join(&image.id))
                                .context("stat raw clone")?
                                .len(),
                        ));
                    }
                    let image_ids = request
                        .disks
                        .iter()
                        .map(|d| d.image_id.clone())
                        .collect::<Vec<_>>();
                    reject_active_install(&jobs, &request.name, &image_ids)?;
                    reject_writable_backing_images(&jobs, &image_ids)?;
                    let mut manifest =
                        request.into_manifest(&jobs).map_err(AppError::BadRequest)?;
                    if manifest.serial_log.is_some() {
                        manifest.serial_log = Some(managed_serial_path(&jobs, &resource)?);
                    }
                    ensure_manifest_networks_active(&uri, &manifest)
                        .map_err(AppError::BadRequest)?;
                    for attachment in vm::managed_image_attachments(&uri, jobs.image_root())? {
                        if image_ids.contains(&attachment.image_id) {
                            return Err(AppError::Conflict(format!(
                                "image {} is already attached",
                                attachment.image_id
                            )));
                        }
                    }
                    vm::define_managed(&uri, manifest, &resource.token, &slices)?;
                    Ok(())
                })?;
            }
        }
        if let Some(root) = root {
            std::fs::File::open(root)
                .and_then(|file| file.sync_all())
                .context("failed to sync resource directory")?;
        }
        jobs.runs.resource_state(&resource, "ready")?;
        resource.state = "ready".to_string();
        Ok(Json(resource))
    })
    .await
}

#[utoipa::path(post, path = "/runs/{id}/cleanup", tag = "runs", security(("bearerAuth" = [])),
    params(("id" = String, Path)),
    responses((status = OK, body = Run), (status = NOT_FOUND, body = ProblemDetails),
        (status = UNAUTHORIZED, body = ProblemDetails), (status = CONFLICT, body = ProblemDetails),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails)))]
pub(super) async fn cleanup_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Run>> {
    let uri = state.connect_uri.clone();
    locked(job_service(&state)?, move |jobs| {
        let run = jobs.runs.get(&id)?.ok_or(AppError::NotFound)?;
        if run.state == "closed" {
            return Ok(Json(run));
        }
        jobs.runs.run_state(&id, "cleaning")?;
        // Heal active host-side faults in reverse creation order before tearing down resources.
        for fault in jobs.runs.list_unhealed_faults(&id)? {
            heal_one_fault(&jobs, &uri, &fault)?;
        }
        let mut resources = run
            .resources
            .into_iter()
            .filter(|r| r.state != "deleted")
            .collect::<Vec<_>>();
        // Reverse creation order within each kind; never delete a base before its overlays.
        resources.reverse();
        resources.sort_by_key(|r| match r.kind.as_str() {
            "vm" => 0,
            "media" => 1,
            _ => 2,
        });
        jobs.with_resource_lock(|| -> AppResult<()> {
            for resource in &resources {
                check_resource(&jobs, &uri, resource)?;
            }
            Ok(())
        })?;
        for resource in resources {
            match resource.kind.as_str() {
                "vm" => jobs.with_resource_lock(|| -> AppResult<()> {
                    reject_active_install(&jobs, &resource.id, &[])?;
                    if let Some(domain) = owned_domain(&uri, &resource)? {
                        if domain
                            .is_active()
                            .map_err(|e| AppError::Internal(e.into()))?
                        {
                            domain.destroy().map_err(|e| AppError::Internal(e.into()))?;
                        }
                        // Preserve the final tail before losing the UUID ownership check.
                        if vm_request(&resource).is_some_and(|vm| vm.console.serial_log)
                            && let Ok(log) = serial_snapshot(&jobs, &resource)
                        {
                            let _ = jobs.runs.save_serial(&id, &resource.id, &log);
                        }
                        domain
                            .undefine()
                            .map_err(|e| AppError::Internal(e.into()))?;
                    }
                    Ok(())
                })?,
                "image" => {
                    match jobs
                        .delete_image_checked(
                            &resource.id,
                            |path| vm::domains_using_image(&uri, path),
                            || runs::check_file(jobs.image_root(), &resource).map(|_| ()),
                        )
                        .map_err(conflict)?
                    {
                        ImageDeleteOutcome::Deleted | ImageDeleteOutcome::NotFound => {}
                        ImageDeleteOutcome::InUse(detail) => {
                            return Err(AppError::Conflict(detail));
                        }
                    }
                    std::fs::File::open(jobs.image_root())
                        .and_then(|file| file.sync_all())
                        .context("failed to sync resource directory")?;
                    runs::unpin_file(jobs.image_root(), &resource)?;
                }
                "media" => {
                    match jobs
                        .delete_iso_checked(
                            &resource.id,
                            |path| vm::domains_using_media(&uri, path),
                            || runs::check_file(jobs.media_root(), &resource).map(|_| ()),
                        )
                        .map_err(conflict)?
                    {
                        IsoDeleteOutcome::Deleted | IsoDeleteOutcome::NotFound => {}
                        IsoDeleteOutcome::InUse(detail) => return Err(AppError::Conflict(detail)),
                    }
                    std::fs::File::open(jobs.media_root())
                        .and_then(|file| file.sync_all())
                        .context("failed to sync resource directory")?;
                    runs::unpin_file(jobs.media_root(), &resource)?;
                }
                _ => return Err(AppError::Internal(anyhow::anyhow!("unknown resource kind"))),
            }
            jobs.runs.resource_state(&resource, "deleted")?;
        }
        jobs.runs.run_state(&id, "closed")?;
        Ok(Json(jobs.runs.get(&id)?.ok_or(AppError::NotFound)?))
    })
    .await
}

#[cfg(test)]
mod tests;
