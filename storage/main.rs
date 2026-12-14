//! Single-host userspace bcachefs worker. Built by storage/build.sh.
#[allow(dead_code)]
#[path = "../wrappers/io.rs"]
mod io;
#[path = "volume/mod.rs"]
mod volume;

use anyhow::{Context, Result, ensure};
use bcachefs_kernel::{
    btree::iter::CommitFlags,
    fs::{Fs, OpenFs},
    opts::OptsGiven,
    posix::{dev::dev_t, dirent, inode, mode::umode_t, namei, str_hash},
    snapshots::{
        format::Subvolume,
        subvolume::{self, SubvolInum},
    },
    util::errno::Errno,
};
use clap::{Parser, Subcommand};
use qtr_control::{CopyVolume, Inventory, Operation, Resize, Status, VolumeName};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CString, OsStr},
    fs::{self, File},
    io::Write,
    os::fd::AsRawFd,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};
use volume::Volume;

#[derive(Parser)]
#[command(about = "Userspace pool management and local NBD exports")]
#[command(group(clap::ArgGroup::new("target").required(true).args(["pool", "control"])))]
struct Cli {
    /// Repeat for every member of a bcachefs pool.
    #[arg(long)]
    pool: Vec<PathBuf>,
    /// Send a gRPC request to a running worker's Unix socket.
    #[arg(long)]
    control: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Format a new sparse image (--size-mib) or an unused block device (--device).
    Init {
        #[arg(long, required_unless_present = "device", conflicts_with = "device")]
        size_mib: Option<u64>,
        #[arg(long)]
        device: bool,
        /// Data and metadata copies. Required for multiple members.
        #[arg(long)]
        replicas: Option<u32>,
    },
    List,
    Create {
        name: String,
        #[arg(long)]
        size_mib: u64,
    },
    Grow {
        name: String,
        #[arg(long)]
        size_mib: u64,
    },
    /// Create an immutable point-in-time copy.
    Snapshot {
        source: String,
        name: String,
    },
    /// Create a writable copy of a volume or snapshot.
    Clone {
        source: String,
        name: String,
    },
    /// Replace an unexported writable volume with a writable copy of a snapshot.
    Rollback {
        snapshot: String,
        target: String,
    },
    Delete {
        name: String,
    },
    /// Start serving a writable volume (online only).
    Export {
        name: String,
    },
    /// Stop serving a disconnected volume (online only).
    Unexport {
        name: String,
    },
    /// Export each writable volume on DIR/NAME.sock until SIGTERM or SIGINT.
    Serve {
        #[arg(long)]
        dir: PathBuf,
        names: Vec<String>,
    },
}

fn bytes(mib: u64) -> Result<u64> {
    ensure!(
        (1..=(i64::MAX as u64 >> 20)).contains(&mib),
        "invalid capacity"
    );
    Ok(mib << 20)
}

fn init(paths: &[PathBuf], size_mib: Option<u64>, replicas: Option<u32>) -> Result<()> {
    ensure!(
        paths.len() == 1 || replicas.is_some(),
        "multiple members require --replicas"
    );
    let replicas = replicas.unwrap_or(1);
    ensure!(
        (1..=bcachefs_kernel::format::REPLICAS_MAX).contains(&replicas)
            && replicas as usize <= paths.len(),
        "invalid replica count for {} members",
        paths.len()
    );
    let formatter = std::env::current_exe()?.with_file_name("bcachefs");
    ensure!(formatter.is_file(), "missing sibling bcachefs formatter");
    if let Some(size) = size_mib {
        let len = bytes(size)?;
        let mut targets = BTreeSet::new();
        for path in paths {
            let parent = std::path::absolute(path)?
                .parent()
                .context("invalid image path")?
                .canonicalize()?;
            ensure!(
                !path.try_exists()?
                    && targets.insert(parent.join(path.file_name().context("invalid image path")?)),
                "duplicate or existing pool image: {}",
                path.display()
            );
        }
        for path in paths {
            File::create_new(path)?.set_len(len)?;
        }
    } else {
        let mut devices = BTreeSet::new();
        for path in paths {
            let meta = path.metadata()?;
            ensure!(
                meta.file_type().is_block_device(),
                "expected a block device: {}",
                path.display()
            );
            ensure!(
                devices.insert(meta.rdev()),
                "duplicate device: {}",
                path.display()
            );
        }
    }
    // Never force an overwrite. Only the explicit init operation runs mkfs.
    let status = Command::new(formatter)
        .args(["format", "--block_size=4k"])
        .arg(format!("--replicas={replicas}"))
        .args(
            paths
                .iter()
                .map(fs::canonicalize)
                .collect::<std::io::Result<Vec<_>>>()?,
        )
        .stdin(std::process::Stdio::null())
        .status()?;
    ensure!(status.success(), "bcachefs format failed: {status}");
    Ok(())
}

const ROOT: SubvolInum = SubvolInum::ROOT;
const DATA: &str = "volume.raw";
const PREFIX: &str = "qtr-";

fn key(name: &str) -> Result<String> {
    ensure!(
        (1..=63).contains(&name.len())
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "invalid volume name: {name}"
    );
    Ok(format!("{PREFIX}{name}"))
}

fn lookup(fs: &Fs, dir: SubvolInum, name: &str) -> Result<SubvolInum> {
    let parent = inode::find_by_inum(fs, dir)?;
    let hash = str_hash::hash_info_init(fs, &parent)?;
    Ok(dirent::lookup(fs, dir, &hash, OsStr::new(name))?)
}

fn find(fs: &Fs, name: &str) -> Result<(SubvolInum, SubvolInum)> {
    let dir = lookup(fs, ROOT, &key(name)?).with_context(|| format!("open volume {name}"))?;
    ensure!(dir.subvol != ROOT.subvol, "expected a qtr subvolume");
    let data = lookup(fs, dir, DATA)?;
    ensure!(
        data.subvol == dir.subvol && inode::find_by_inum(fs, data)?.bi_mode.is_reg(),
        "invalid volume inode"
    );
    Ok((dir, data))
}

fn create(
    fs: &Fs,
    parent: SubvolInum,
    name: &str,
    source: Option<SubvolInum>,
    readonly: bool,
) -> Result<SubvolInum> {
    let mut flags = namei::CreateFlags::empty();
    let mode = if parent == ROOT {
        flags |= namei::CreateFlags::SUBVOL;
        umode_t(0o040700)
    } else {
        umode_t(0o100600)
    };
    if source.is_some() {
        flags |= namei::CreateFlags::SNAPSHOT;
    }
    if readonly {
        flags |= namei::CreateFlags::SNAPSHOT_RO;
    }
    let mut parent_inode = Default::default();
    let mut inode = Default::default();
    let mut subvol = Subvolume::default();
    inode::init_early(fs, &mut inode);
    fs.trans_commit_do(None, CommitFlags::empty(), |t| {
        namei::create_trans(
            t,
            parent,
            &mut parent_inode,
            &mut inode,
            &mut subvol,
            Some(OsStr::new(name)),
            0,
            0,
            mode,
            dev_t::NONE,
            None,
            None,
            source.unwrap_or_default(),
            flags,
        )
    })?;
    lookup(fs, parent, name)
}

fn delete(fs: &Fs, name: &str, dir: SubvolInum) -> Result<()> {
    let key = key(name)?;
    let mut parent = Default::default();
    let mut inode = Default::default();
    fs.trans_commit_do(None, CommitFlags::NO_ENOSPC, |t| {
        namei::unlink_trans(
            t,
            ROOT,
            &mut parent,
            dir,
            &mut inode,
            OsStr::new(&key),
            true,
        )
    })?;
    Ok(())
}

fn rollback(fs: &Fs, snapshot: SubvolInum, target: SubvolInum, key: &str) -> Result<()> {
    let name = OsStr::new(key);
    // Publish the replacement in the same transaction that removes the old
    // directory entry. A failed clone must leave the target reachable.
    fs.trans_commit_do(None, CommitFlags::empty(), |t| {
        let mut parent = Default::default();
        namei::unlink_trans(
            t,
            ROOT,
            &mut parent,
            target,
            &mut Default::default(),
            name,
            true,
        )?;
        let mut inode = Default::default();
        inode::init_early(fs, &mut inode);
        namei::create_trans(
            t,
            ROOT,
            &mut parent,
            &mut inode,
            &mut Subvolume::default(),
            Some(name),
            0,
            0,
            umode_t(0o040700),
            dev_t::NONE,
            None,
            None,
            snapshot,
            namei::CreateFlags::SUBVOL | namei::CreateFlags::SNAPSHOT,
        )
    })?;
    Ok(())
}

#[derive(Default)]
struct Listing {
    pos: u64,
    names: BTreeSet<String>,
}

impl dirent::DirEmit for Listing {
    fn pos(&self) -> u64 {
        self.pos
    }
    fn set_pos(&mut self, pos: u64) {
        self.pos = pos;
    }
    fn emit(&mut self, name: &[u8], _: u64, _: u64, _: dirent::DType) -> bool {
        if let Ok(name) = std::str::from_utf8(name)
            && let Some(name) = name.strip_prefix(PREFIX)
        {
            self.names.insert(name.to_owned());
        }
        true
    }
}

fn readonly(fs: &Fs, id: SubvolInum) -> Result<bool> {
    match subvolume::is_ro(fs, id.subvol) {
        Ok(()) => Ok(false),
        Err(e) if e.matches(Errno::EROFS) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

fn list(fs: &Fs) -> Result<Inventory> {
    let mut listing = Listing::default();
    let mut hash = str_hash::hash_info_init(fs, &inode::find_by_inum(fs, ROOT)?)?;
    dirent::readdir(fs, ROOT, &mut hash, &mut listing)?;
    let mut volumes = Vec::new();
    for name in listing.names {
        let (_, data) = find(fs, &name)?;
        volumes.push(qtr_control::Volume {
            name,
            size_bytes: inode::find_by_inum(fs, data)?.bi_size,
            readonly: readonly(fs, data)?,
            subvol: data.subvol,
            exported: false,
        });
    }
    Ok(Inventory {
        pool_uuid: uuid::Uuid::from_bytes(fs.sb.user_uuid().b).to_string(),
        volumes,
    })
}

fn print_list(inventory: Inventory) {
    println!("pool {}", inventory.pool_uuid);
    println!("NAME\tBYTES\tMODE\tSUBVOL\tEXPORTED");
    for v in inventory.volumes {
        let mode = if v.readonly { "ro" } else { "rw" };
        println!(
            "{}\t{}\t{mode}\t{}\t{}",
            v.name, v.size_bytes, v.subvol, v.exported
        );
    }
}

struct Socket(PathBuf);
impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct Export<'s> {
    stop: UnixStream,
    closing: Arc<Mutex<bool>>,
    write_gate: Arc<Mutex<()>>,
    worker: std::thread::ScopedJoinHandle<'s, Result<()>>,
}

fn start_export<'s, 'env: 's>(
    scope: &'s std::thread::Scope<'s, 'env>,
    fs: &'s Fs,
    dir: &Path,
    name: &str,
    notify: &'s UnixStream,
) -> Result<Export<'s>> {
    use rustix::event::{PollFd, PollFlags, poll};
    let (stop, wake) = UnixStream::pair()?;
    let closing = Arc::new(Mutex::new(false));
    let state = closing.clone();
    let (_, id) = find(fs, name)?;
    let mut volume = Volume::open(fs, id)?;
    let write_gate = volume.write_gate.clone();
    let path = dir.join(format!("{name}.sock"));
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    let socket = Socket(path);
    fs::set_permissions(&socket.0, fs::Permissions::from_mode(0o660))?;
    let worker = std::thread::Builder::new().spawn_scoped(scope, move || -> Result<()> {
        bcachefs_kernel::os::sched::linux_thread_init();
        let result = (|| -> Result<()> {
            let mut events = [
                PollFd::new(&stop, PollFlags::IN),
                PollFd::new(&listener, PollFlags::IN),
            ];
            loop {
                match poll(&mut events, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    result => result?,
                };
                if !events[0].revents().is_empty() {
                    break;
                }
                // Hold through disconnect and flush. Unexport never waits on a guest.
                let guard = state.lock().unwrap();
                if *guard {
                    break;
                }
                let (stream, _) = listener.accept()?;
                if let Err(e) = qtr_nbd::session(stream, &mut volume) {
                    eprintln!("{}: {e}", socket.0.display());
                }
                volume.flush()?;
            }
            Ok(())
        })();
        bcachefs_kernel::os::sched::linux_thread_exit();
        drop(socket);
        if result.is_err() {
            // Wake the other listeners so the pool can exit as a unit.
            let _ = notify.shutdown(std::net::Shutdown::Write);
        }
        result
    })?;
    Ok(Export {
        stop: wake,
        closing,
        write_gate,
        worker,
    })
}

fn status(error: anyhow::Error) -> Status {
    use bcachefs_kernel::errcode::BchError;
    if let Some(status) = error.downcast_ref::<Status>() {
        return status.clone();
    }
    let message = format!("{error:#}");
    if let Some(e) = error.downcast_ref::<BchError>() {
        if e.matches(Errno::ENOENT) {
            return Status::not_found(message);
        }
        if e.matches(Errno::EEXIST) {
            return Status::already_exists(message);
        }
        if e.matches(Errno::ENOSPC) {
            return Status::resource_exhausted(message);
        }
    }
    Status::internal(message)
}

fn serve(fs: &Fs, dir: &Path, names: &[String]) -> Result<()> {
    // Restrict newly bound sockets before their explicit chmod.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let (stop, notify) = UnixStream::pair()?;
    for signal in [libc::SIGINT, libc::SIGTERM] {
        signal_hook::low_level::pipe::register(signal, notify.try_clone()?)?;
    }
    let path = dir.join("control.grpc");
    let listener = UnixListener::bind(&path)?;
    let socket = Socket(path);
    fs::set_permissions(&socket.0, fs::Permissions::from_mode(0o600))?;
    std::thread::scope(|scope| -> Result<()> {
        let mut exports = BTreeMap::new();
        for name in names {
            exports.insert(name.clone(), start_export(scope, fs, dir, name, &notify)?);
        }
        println!("ready: {} volumes", exports.len());
        let result = qtr_control::serve(listener, stop, |op| {
            use Operation::*;
            let validate =
                |name: &str| key(name).map_err(|e| Status::invalid_argument(e.to_string()));
            match &op {
                List => {
                    let mut inventory = list(fs).map_err(status)?;
                    for v in &mut inventory.volumes {
                        v.exported = exports.contains_key(&v.name);
                    }
                    return Ok(inventory);
                }
                Export(VolumeName { name }) => {
                    validate(name)?;
                    if exports.contains_key(name) {
                        return Err(Status::already_exists("already exported"));
                    }
                    let (_, id) = find(fs, name).map_err(status)?;
                    subvolume::is_ro(fs, id.subvol)
                        .map_err(|e| Status::failed_precondition(e.to_string()))?;
                    exports.insert(
                        name.clone(),
                        start_export(scope, fs, dir, name, &notify).map_err(status)?,
                    );
                }
                Unexport(VolumeName { name }) => {
                    validate(name)?;
                    let export = exports
                        .get(name)
                        .ok_or_else(|| Status::not_found("not exported"))?;
                    *export
                        .closing
                        .try_lock()
                        .map_err(|_| Status::failed_precondition("client connected"))? = true;
                    let export = exports.remove(name).unwrap();
                    drop(export.stop);
                    export
                        .worker
                        .join()
                        .expect("storage thread panicked")
                        .map_err(status)?;
                }
                Snapshot(CopyVolume { source, name }) | Clone(CopyVolume { source, name }) => {
                    validate(source)?;
                    validate(name)?;
                    let _guard = exports.get(source).map(|e| e.write_gate.lock().unwrap());
                    fs.journal_flush().map_err(|e| status(e.into()))?;
                    mutate(fs, op).map_err(status)?;
                }
                Rollback(CopyVolume { source, name }) => {
                    validate(source)?;
                    validate(name)?;
                    if exports.contains_key(name) {
                        return Err(Status::failed_precondition("unexport the volume first"));
                    }
                    mutate(fs, op).map_err(status)?;
                }
                Create(Resize { name, .. })
                | Grow(Resize { name, .. })
                | Delete(VolumeName { name }) => {
                    validate(name)?;
                    if let Create(r) | Grow(r) = &op {
                        bytes(r.size_mib).map_err(|e| Status::invalid_argument(e.to_string()))?;
                    }
                    if !matches!(op, Create(_)) && exports.contains_key(name) {
                        return Err(Status::failed_precondition("unexport the volume first"));
                    }
                    if let Grow(r) = &op {
                        let (_, id) = find(fs, name).map_err(status)?;
                        subvolume::is_ro(fs, id.subvol)
                            .map_err(|e| Status::failed_precondition(e.to_string()))?;
                        if r.size_mib << 20
                            <= inode::find_by_inum(fs, id)
                                .map_err(|e| status(e.into()))?
                                .bi_size
                        {
                            return Err(Status::invalid_argument("capacity must increase"));
                        }
                    }
                    mutate(fs, op).map_err(status)?;
                }
            }
            Ok(Inventory::default())
        });
        let mut workers = Vec::new();
        for export in exports.into_values() {
            drop(export.stop);
            workers.push(export.worker);
        }
        for worker in workers {
            worker.join().expect("storage thread panicked")?;
        }
        Ok(result?)
    })
}

fn mutate(fs: &Fs, action: Operation) -> Result<()> {
    match action {
        Operation::Create(Resize { name, size_mib }) => {
            let size = bytes(size_mib)?;
            let dir = create(fs, ROOT, &key(&name)?, None, false)?;
            let result = (|| -> Result<()> {
                let data = create(fs, dir, DATA, None, false)?;
                Volume::open(fs, data)?.grow(size)?;
                Ok(())
            })();
            if let Err(error) = result {
                delete(fs, &name, dir)?;
                return Err(error);
            }
        }
        Operation::Grow(Resize { name, size_mib }) => {
            let (_, data) = find(fs, &name)?;
            Volume::open(fs, data)?.grow(bytes(size_mib)?)?;
        }
        Operation::Snapshot(CopyVolume {
            ref source,
            ref name,
        })
        | Operation::Clone(CopyVolume {
            ref source,
            ref name,
        }) => {
            let (dir, _) = find(fs, source)?;
            create(
                fs,
                ROOT,
                &key(name)?,
                Some(dir),
                matches!(action, Operation::Snapshot(_)),
            )?;
        }
        Operation::Rollback(CopyVolume { source, name }) => {
            let (snapshot, _) = find(fs, &source)?;
            let (target, _) = find(fs, &name)?;
            if !readonly(fs, snapshot)? || readonly(fs, target)? {
                return Err(Status::failed_precondition(
                    "rollback requires a read-only snapshot and a writable target",
                )
                .into());
            }
            rollback(fs, snapshot, target, &key(&name)?)?;
        }
        Operation::Delete(VolumeName { name }) => delete(fs, &name, find(fs, &name)?.0)?,
        _ => anyhow::bail!("expected a volume mutation"),
    }
    fs.journal_flush()?;
    Ok(())
}

fn operation(action: Action) -> Result<Operation> {
    Ok(match action {
        Action::List => Operation::List,
        Action::Create { name, size_mib } => Operation::Create(Resize { name, size_mib }),
        Action::Grow { name, size_mib } => Operation::Grow(Resize { name, size_mib }),
        Action::Delete { name } => Operation::Delete(VolumeName { name }),
        Action::Snapshot { source, name } => Operation::Snapshot(CopyVolume { source, name }),
        Action::Clone { source, name } => Operation::Clone(CopyVolume { source, name }),
        Action::Rollback { snapshot, target } => Operation::Rollback(CopyVolume {
            source: snapshot,
            name: target,
        }),
        Action::Export { name } => Operation::Export(VolumeName { name }),
        Action::Unexport { name } => Operation::Unexport(VolumeName { name }),
        _ => anyhow::bail!("init and serve require --pool"),
    })
}

fn run(fs: &Fs, action: Action) -> Result<()> {
    ensure!(
        fs.block_bytes() == 4096 && !fs.opts().journal_flush_disabled.get(),
        "expected 4 KiB blocks and journal flushes"
    );
    match action {
        Action::Serve { dir, names } => serve(fs, &dir, &names),
        Action::List => Ok(print_list(list(fs)?)),
        action => mutate(fs, operation(action)?),
    }
}

fn main() -> Result<()> {
    let args = Cli::parse();
    if let Some(path) = args.control {
        if let Some(inventory) = qtr_control::call(&path, operation(args.command)?)? {
            print_list(inventory);
        }
        return Ok(());
    }
    let pool = args.pool;
    ensure!(
        !matches!(
            args.command,
            Action::Export { .. } | Action::Unexport { .. }
        ),
        "export and unexport require --control"
    );
    if let Action::Init {
        size_mib, replicas, ..
    } = args.command
    {
        return init(&pool, size_mib, replicas);
    }
    let mut locks = Vec::new();
    let mut paths = Vec::new();
    for member in pool {
        let lock = File::options()
            .read(true)
            .write(true)
            .open(&member)
            .with_context(|| format!("open {}", member.display()))?;
        let meta = lock.metadata()?;
        ensure!(
            meta.is_file() || meta.file_type().is_block_device(),
            "expected pool image or device"
        );
        lock.try_lock()
            .with_context(|| format!("pool in use: {}", member.display()))?;
        // Open the inode we locked even if the original path is replaced.
        paths.push(CString::new(format!("/proc/self/fd/{}", lock.as_raw_fd()))?);
        locks.push(lock);
    }
    bcachefs_kernel::os::shrinker::linux_shrinkers_init();
    let fs = OpenFs::open(
        paths.iter().map(|path| path.as_c_str()),
        &mut OptsGiven::default(),
        None,
    )?;
    let result = run(&fs, args.command);
    fs.exit()?;
    result
}
