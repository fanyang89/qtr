use super::{FaultError, FaultObservation, InjectFaultRequest};
use crate::{
    libvirt::Connect,
    qmp::{Monitor, Rule, Slice},
    runs::{self, Run, RunFault, RunResource, RunStore},
    vm,
};
use anyhow::{Context, Result, bail, ensure};
use roxmltree::Document;
use serde::{Deserialize, Serialize};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use virt::domain::Domain;
pub mod worker;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, utoipa::ToSchema, clap::ValueEnum)]
#[serde(rename_all = "camelCase")]
#[schema(as = BlockFaultMode)]
pub enum Mode {
    ReadEio,
    WriteEio,
    ReadLatency,
    WriteLatency,
    FlushError,
    FlushStall,
    /// Buffer writes until flush or normal heal.
    VolatileCache,
    /// Discard pending writes and fail I/O until heal. Requires the active cache ID.
    PowerLoss,
}

impl Mode {
    fn rules(self, delay: Option<u32>) -> Result<Vec<Rule>> {
        use Mode::*;
        let timed = matches!(self, ReadLatency | WriteLatency | FlushStall);
        ensure!(
            if timed {
                matches!(delay, Some(1..=5000))
            } else {
                delay.is_none()
            },
            "delayMs (1..5000) is required only for latency and stall"
        );
        let ops: &[&str] = match self {
            ReadEio | ReadLatency => &["read"],
            WriteEio | WriteLatency => &["write", "write-zeroes"],
            FlushStall => &["flush"],
            FlushError | VolatileCache | PowerLoss => &[],
        };
        Ok(ops
            .iter()
            .map(|op| Rule {
                event: "none",
                iotype: op,
                errno: if timed { 0 } else { 5 },
                delay: delay.map(|ms| u64::from(ms) * 1_000_000),
            })
            .collect())
    }
}

// A full-size slice prevents libvirt from eliding the raw parent.
pub(crate) fn prepare(xml: &str, slices: &[(usize, u64)]) -> Result<String> {
    let doc = Document::parse(xml)?;
    let mut edits = vec![];
    for &(i, size) in slices {
        ensure!(
            size > 0 && size % 512 == 0,
            "expected sector-aligned raw image"
        );
        let disk = doc
            .descendants()
            .filter(|n| n.has_tag_name("disk") && n.attribute("device") == Some("disk"))
            .nth(i)
            .context("missing disk")?;
        for (tag, tail) in [
            ("driver", " error_policy='report'/>".to_owned()),
            (
                "source",
                format!(
                    "><slices><slice type='storage' offset='0' size='{size}'/></slices></source>"
                ),
            ),
        ] {
            let range = disk
                .children()
                .find(|n| n.has_tag_name(tag))
                .context("missing disk element")?
                .range();
            ensure!(xml[range.clone()].ends_with("/>"), "unexpected disk XML");
            edits.push((range.end, tail));
        }
    }
    edits.sort_by_key(|e| e.0);
    let mut result = xml.to_owned();
    for (end, tail) in edits.into_iter().rev() {
        result.replace_range(end - 2..end, &tail);
    }
    Ok(result)
}

pub(crate) fn owned(run: &Run, kind: &str, id: &str) -> Result<RunResource> {
    run.resources
        .iter()
        .find(|r| r.kind == kind && r.id == id && r.state == "ready")
        .cloned()
        .context("resource is not owned and ready in this run")
}

#[derive(Serialize, Deserialize)]
struct Target {
    vm: String,
    uuid: String,
    root: PathBuf,
    image: String,
    pin: String,
    dev: u64,
    ino: u64,
}

impl Target {
    fn connect(&self, uri: &str) -> Result<Option<(Monitor, String, u64)>> {
        ensure!(
            matches!(uri, "qemu:///session" | "qemu:///system"),
            "local QEMU required"
        );
        let conn = Connect::open(Some(uri))?;
        let domain = match Domain::lookup_by_name(&conn, &self.vm) {
            Ok(d) => d,
            Err(e) if e.code() == virt::error::ErrorNumber::NoDomain => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            domain.get_uuid_string()? == self.uuid,
            "VM identity changed"
        );
        if !domain.is_active()? {
            return Ok(None);
        }
        let path = self.root.join(&self.image);
        for file in [&path, &self.root.join(".run-pins").join(&self.pin)] {
            let m = file.symlink_metadata()?;
            ensure!(
                m.is_file() && (m.dev(), m.ino(), m.nlink()) == (self.dev, self.ino, 2),
                "disk identity changed or shared"
            );
        }
        ensure!(
            vm::domains_using_image(uri, &path)? == [self.vm.as_str()],
            "disk is not exclusive"
        );
        let xml = domain.get_xml_desc(0)?;
        let doc = Document::parse(&xml)?;
        let mut disks = doc.descendants().filter(|d| {
            d.has_tag_name("disk")
                && d.children()
                    .any(|n| n.has_tag_name("source") && n.attribute("file") == path.to_str())
        });
        let disk = disks.next().context("missing live disk")?;
        ensure!(
            disks.next().is_none()
                && !disk
                    .children()
                    .any(|n| n.has_tag_name("shareable") || n.has_tag_name("readonly")),
            "ambiguous or shared disk"
        );
        let alias = disk
            .children()
            .find(|n| n.has_tag_name("alias"))
            .and_then(|n| n.attribute("name"))
            .context("missing disk alias")?;
        let size = path.metadata()?.len();
        ensure!(
            disk.descendants().any(|n| n.has_tag_name("slice")
                && n.attribute("offset") == Some("0")
                && n.attribute("size") == Some(size.to_string().as_str())),
            "disk requires blockFaults: true"
        );
        let q = Monitor(domain);
        q.verify_open_file(&path, self.dev, self.ino)?;
        Ok(Some((q, alias.into(), size)))
    }
}

#[derive(Serialize, Deserialize)]
struct Handle {
    proxy: bool,
    #[serde(default)]
    guarded: bool,
    target: Target,
    alias: String,
    slice: Slice,
    filter: String,
}

struct Attachment {
    q: Monitor,
    active: bool,
    present: bool,
    guard: bool,
}

impl Handle {
    fn inspect(&self, uri: &str) -> Result<Option<Attachment>> {
        let Some((q, alias, size)) = self.target.connect(uri)? else {
            return Ok(None);
        };
        ensure!(
            alias == self.alias && size == self.slice.size,
            "disk attachment changed"
        );
        let disk = q.disk(&alias)?;
        let nodes = q.nodes()?;
        let base = nodes
            .iter()
            .find(|n| n.name == self.slice.base)
            .context("missing original QMP node")?;
        ensure!(
            base.drv == "file"
                && Path::new(&base.file) == self.target.root.join(&self.target.image)
                && disk.name == self.slice.name,
            "disk graph changed"
        );
        let filter = nodes.iter().find(|n| n.name == self.filter);
        if let Some(f) = filter {
            ensure!(
                if self.proxy {
                    f.drv == "nbd" && f.file.contains(&self.filter)
                } else {
                    f.drv == "blkdebug"
                        && f.children.len() == 1
                        && f.children[0].name == self.slice.base
                },
                "filter identity changed"
            );
        }
        let child = &disk.children[0].name;
        let active = child == &self.filter && filter.is_some();
        ensure!(
            active || child == &self.slice.base,
            "unexpected disk parent"
        );
        let guard = nodes
            .iter()
            .find(|n| n.name == format!("{}-g", self.filter));
        let holder = nodes
            .iter()
            .find(|n| n.name == format!("{}-h", self.filter));
        if let (Some(g), Some(h)) = (guard, holder) {
            let expected = if active {
                &self.slice.base
            } else {
                &self.filter
            };
            ensure!(
                self.guarded
                    && filter.is_some()
                    && g.drv == "blkdebug"
                    && g.children.len() == 1
                    && g.children[0].name == h.name
                    && h.drv == "raw"
                    && h.children.len() == 1
                    && &h.children[0].name == expected,
                "unexpected write guard graph"
            );
        } else {
            ensure!(
                guard.is_none() && holder.is_none() && !(self.guarded && active),
                "missing write guard"
            );
        }
        Ok(Some(Attachment {
            q,
            active,
            present: filter.is_some(),
            guard: guard.is_some(),
        }))
    }
}

fn conflict(e: anyhow::Error) -> FaultError {
    FaultError::Conflict(format!("{e:#}"))
}

pub(super) fn apply(
    uri: &str,
    runs: &RunStore,
    root: &Path,
    run: &Run,
    request: &InjectFaultRequest,
) -> Result<RunFault, FaultError> {
    let InjectFaultRequest::Block {
        id,
        vm,
        image_id,
        mode,
        delay_ms,
    } = request
    else {
        unreachable!()
    };
    let rules = mode.rules(*delay_ms).map_err(FaultError::BadRequest)?;
    if rules.is_empty() && uri != "qemu:///session" {
        return Err(FaultError::Conflict(
            "flush error and volatile cache require qemu:///session".into(),
        ));
    }
    if let Some(id) = id {
        runs::validate_run_id(id).map_err(FaultError::BadRequest)?;
    }
    if matches!(mode, Mode::PowerLoss) {
        let f = run
            .faults
            .iter()
            .find(|f| {
                f.kind == "block"
                    && f.state == "active"
                    && f.target == *image_id
                    && f.spec["vm"] == *vm
                    && f.spec["mode"] == "volatileCache"
                    && Some(&f.id) == id.as_ref()
            })
            .context("powerLoss requires the active volatileCache id, VM and image")
            .map_err(conflict)?;
        let h: Handle = serde_json::from_str(&f.handle).map_err(|e| conflict(e.into()))?;
        if !h
            .inspect(uri)
            .map_err(conflict)?
            .is_some_and(|a| a.active && a.guard)
        {
            return Err(FaultError::Conflict("cache not attached".into()));
        }
        runs.record_power_loss(&run.id, &f.id, "power_loss_requested", &f.spec)?;
        let counters = worker::control(&h.filter, b'x').map_err(conflict)?;
        runs.record_power_loss(&run.id, &f.id, "power_loss", &counters)?;
        return Ok(f.clone());
    }
    let (h, q) = (|| -> Result<_> {
        ensure!(
            !run.faults
                .iter()
                .any(|f| f.kind == "block" && f.target == *image_id && f.state != "healed"),
            "disk has an unhealed fault"
        );
        let image = owned(run, "image", image_id)?;
        let owner = owned(run, "vm", vm)?;
        let intent: serde_json::Value = serde_json::from_str(&owner.request)?;
        ensure!(
            intent["request"]["disks"].as_array().is_some_and(|ds| ds
                .iter()
                .any(|d| d["imageId"] == *image_id
                    && d["blockFaults"] == true
                    && d["format"] == "raw")),
            "disk requires managed blockFaults: true"
        );
        ensure!(runs::check_file(root, &image)?, "missing disk");
        let m = root.join(image_id).metadata()?;
        let target = Target {
            vm: vm.clone(),
            uuid: owner.token,
            root: root.canonicalize()?,
            image: image_id.clone(),
            pin: image.token,
            dev: m.dev(),
            ino: m.ino(),
        };
        let (q, alias, size) = target.connect(uri)?.context("VM must be running")?;
        let disk = q.disk(&alias)?;
        let slice = Slice {
            name: disk.name,
            size,
            base: disk.children[0].name.clone(),
        };
        let h = Handle {
            proxy: rules.is_empty(),
            guarded: rules.is_empty(),
            target,
            alias,
            slice,
            filter: format!("qtr-{}", &uuid::Uuid::new_v4().simple().to_string()[..20]),
        };
        ensure!(
            h.inspect(uri)?.is_some_and(|a| !a.present),
            "disk already filtered"
        );
        Ok((h, q))
    })()
    .map_err(conflict)?;
    let f = runs
        .reserve_fault(
            &run.id,
            id.as_deref(),
            "block",
            image_id,
            &serde_json::json!(request),
            &serde_json::json!(h).to_string(),
        )
        .map_err(conflict)?;
    let result = (|| -> Result<()> {
        if h.proxy {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(h.target.root.join(&h.target.image))?;
            let m = file.metadata()?;
            ensure!(
                (m.dev(), m.ino()) == (h.target.dev, h.target.ino),
                "disk changed before cache launch"
            );
            worker::launch(file, &h.filter, *mode)?;
            q.nbd(&h.filter)?;
            q.guard(&h.filter, h.slice.size)?;
        } else {
            q.debug(&h.filter, &h.slice.base, &rules)?;
        }
        q.switch(
            &h.slice,
            &h.filter,
            h.guarded.then_some((&h.filter, &h.slice.base)),
        )?;
        ensure!(
            h.inspect(uri)?.is_some_and(|a| a.active),
            "filter was not installed"
        );
        // Reopening the guard also flushes its old NBD child.
        if matches!(mode, Mode::FlushError) {
            worker::control(&h.filter, b'a')?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        let mut msg = format!("{e:#}");
        if let Err(rollback) = heal(uri, &f) {
            msg.push_str(&format!("; rollback failed: {rollback:#}"));
        }
        runs.set_fault_state(&f.id, "failed", Some(&msg))?;
        return Err(FaultError::Conflict(msg));
    }
    Ok(runs.set_fault_state(&f.id, "active", None)?)
}

pub(super) fn heal(uri: &str, f: &RunFault) -> Result<()> {
    let h: Handle = serde_json::from_str(&f.handle)?;
    if let Some(Attachment {
        q,
        active,
        present,
        guard,
    }) = h.inspect(uri)?
    {
        if active {
            if h.proxy {
                worker::control(&h.filter, b'h')?;
            }
            q.switch(
                &h.slice,
                &h.slice.base,
                guard.then_some((&h.filter, &h.filter)),
            )?;
        }
        if guard {
            q.remove(&format!("{}-g", h.filter))?;
        }
        if present {
            q.remove(&h.filter)?;
        }
        if h.inspect(uri)?.is_some_and(|a| a.present) {
            bail!("filter still present");
        }
    }
    Ok(())
}
pub(super) fn observe(uri: &str, f: &RunFault) -> Result<FaultObservation> {
    let h: Handle = serde_json::from_str(&f.handle)?;
    let active = f.state != "healed" && h.inspect(uri)?.is_some_and(|a| a.active);
    let counters = if h.proxy && active {
        worker::control(&h.filter, b'?')?
    } else {
        serde_json::json!({})
    };
    Ok(FaultObservation {
        fault_id: f.id.clone(),
        kind: f.kind.clone(),
        state: f.state.clone(),
        active_on_host: active
            && counters["healed"] != true
            && (f.spec["mode"] != "flushError" || counters["flushErrorActive"] != false),
        counters,
    })
}

#[test]
fn delays_are_bounded_and_only_for_timed_modes() {
    for delay in [None, Some(0), Some(5001)] {
        assert!(Mode::FlushStall.rules(delay).is_err());
    }
    assert!(Mode::WriteEio.rules(Some(2)).is_err());
    assert_eq!(
        Mode::ReadLatency.rules(Some(5000)).unwrap()[0].delay,
        Some(5_000_000_000)
    );
}

#[test]
fn only_requested_disk_gets_a_slice() {
    let xml = "<devices><disk device='disk'><driver/><source file='a'/></disk><disk device='disk'><driver/><source file='b'/></disk></devices>";
    assert_eq!(prepare(xml, &[]).unwrap(), xml);
    assert!(prepare(xml, &[(1, 513)]).is_err());
    let prepared = prepare(xml, &[(1, 512)]).unwrap();
    assert!(prepared.contains("<driver/><source file='a'/>"));
    assert!(prepared.contains("<source file='b'><slices>"));
    Document::parse(&prepared).unwrap();
}
