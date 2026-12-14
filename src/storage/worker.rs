use std::{
    env,
    fs::{self, File, Permissions, TryLockError},
    io,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt, chown},
        net::UnixStream,
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use nix::unistd::Group;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{check_name, pool_dir, socket_dir};

#[derive(Deserialize, Serialize)]
struct Pool {
    #[serde(alias = "device", deserialize_with = "members")]
    devices: Vec<PathBuf>,
    uuid: Uuid,
}

fn members<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<PathBuf>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Members {
        Legacy(PathBuf),
        Many(Vec<PathBuf>),
    }
    match Members::deserialize(d)? {
        Members::Legacy(path) => Ok(vec![path]),
        Members::Many(paths) if paths.is_empty() => Err(serde::de::Error::custom("empty pool")),
        Members::Many(paths) => Ok(paths),
    }
}

fn binary() -> Result<PathBuf> {
    if let Some(bin) = env::var_os("QTR_STORAGE_BIN") {
        return Ok(bin.into());
    }
    let exe = env::current_exe()?;
    let sibling = exe.with_file_name("qtr-storage");
    let build = exe
        .parent()
        .unwrap()
        .with_file_name("qtr-storage")
        .join("qtr-storage");
    for bin in [sibling, build] {
        if bin.is_file() {
            return Ok(bin);
        }
    }
    Ok("qtr-storage".into())
}

fn pool_args(devices: &[PathBuf]) -> impl Iterator<Item = &std::ffi::OsStr> {
    devices
        .iter()
        .flat_map(|path| [std::ffi::OsStr::new("--pool"), path.as_os_str()])
}

fn run(
    target: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
    args: &[&str],
) -> Result<String> {
    let output = Command::new("timeout")
        .args(["-k", "5", "120"])
        .arg(binary()?)
        .args(target)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "qtr-storage {args:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn pool_uuid(list: &str) -> Result<Uuid> {
    Ok(list
        .lines()
        .find_map(|line| line.strip_prefix("pool "))
        .context("missing pool UUID")?
        .parse()?)
}

fn acquire(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn wait(what: &str, mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    let start = Instant::now();
    while !ready()? {
        ensure!(start.elapsed() < Duration::from_secs(60), "timeout: {what}");
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn lock(name: &str) -> Result<File> {
    check_name(name)?;
    let dir = pool_dir(name);
    ensure!(
        dir.is_absolute() && socket_dir(name).is_absolute(),
        "storage directories must be absolute"
    );
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let file = File::open(dir)?;
    wait("pool management lock", || acquire(&file))?;
    Ok(file)
}

fn new_pool(name: &str) -> Result<File> {
    let guard = lock(name)?;
    ensure!(
        !pool_dir(name).join("pool.json").try_exists()?,
        "pool already registered"
    );
    Ok(guard)
}

pub(super) fn create(
    name: &str,
    devices: &[PathBuf],
    size_mib: Option<u64>,
    replicas: Option<u32>,
) -> Result<()> {
    let _lock = new_pool(name)?;
    let size = size_mib.map(|n| n.to_string());
    let replicas = replicas.map(|n| n.to_string());
    let mut args = vec!["init"];
    if let Some(size) = &size {
        args.extend(["--size-mib", size]);
    } else {
        args.push("--device");
    }
    if let Some(count) = &replicas {
        args.extend(["--replicas", count]);
    }
    run(pool_args(devices), &args)?;
    save(name, devices)
}

pub(super) fn register(name: &str, devices: &[PathBuf]) -> Result<()> {
    let _lock = new_pool(name)?;
    save(name, devices)
}

fn save(name: &str, devices: &[PathBuf]) -> Result<()> {
    let devices = devices
        .iter()
        .map(std::path::absolute)
        .collect::<io::Result<Vec<_>>>()?;
    let uuid = pool_uuid(&run(pool_args(&devices), &["list"])?)?;
    let dir = pool_dir(name);
    let tmp = dir.join("pool.tmp");
    let file = File::create(&tmp)?;
    serde_json::to_writer(&file, &Pool { devices, uuid })?;
    file.sync_all()?;
    fs::rename(tmp, dir.join("pool.json"))?;
    File::open(dir)?.sync_all()?;
    println!("pool {name} {uuid}");
    Ok(())
}

fn load(name: &str) -> Result<Pool> {
    let file = File::open(pool_dir(name).join("pool.json"))
        .with_context(|| format!("open registered pool {name}"))?;
    Ok(serde_json::from_reader(file)?)
}

pub(super) fn list() -> Result<()> {
    println!("NAME\tUUID\tDEVICE");
    let root = pool_dir("");
    if !root.try_exists()? {
        return Ok(());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join("pool.json").try_exists()? {
            names.push(entry.file_name());
        }
    }
    names.sort();
    for name in names {
        let name = name.to_str().context("invalid pool name")?;
        let pool = load(name)?;
        let paths = pool
            .devices
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>();
        println!("{name}\t{}\t{}", pool.uuid, paths.join(","));
    }
    Ok(())
}

pub(super) struct Worker {
    dir: PathBuf,
    lease: File,
    pub(super) initial_inventory: String,
}

impl Worker {
    fn open(name: &str) -> Result<Self> {
        let dir = socket_dir(name);
        let parent = dir.parent().context("invalid socket directory")?;
        fs::create_dir_all(parent)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        ensure!(dir.symlink_metadata()?.is_dir(), "invalid worker directory");
        let mode = if let Some(group) = env::var_os("QTR_STORAGE_GROUP") {
            let group = group.to_str().context("invalid QTR_STORAGE_GROUP")?;
            let gid = match group.parse::<u32>() {
                Ok(id) => id,
                Err(_) => Group::from_name(group)?
                    .context("unknown QTR_STORAGE_GROUP")?
                    .gid
                    .as_raw(),
            };
            chown(&dir, None, Some(gid))?;
            // NBD sockets inherit this group; control.grpc remains owner-only.
            0o2710
        } else {
            0o700
        };
        fs::set_permissions(&dir, Permissions::from_mode(mode))?;
        let lease = File::options()
            .create(true)
            .append(true)
            .open(dir.join("worker.lock"))?;
        Ok(Self {
            dir,
            lease,
            initial_inventory: String::new(),
        })
    }

    fn control(&self) -> PathBuf {
        self.dir.join("control.grpc")
    }

    pub(super) fn call(&self, args: &[&str]) -> Result<String> {
        run(
            [
                std::ffi::OsStr::new("--control"),
                self.control().as_os_str(),
            ],
            args,
        )
    }

    fn start(&mut self, name: &str, pool: &Pool) -> Result<Pid> {
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_socket()
                && (path == self.control() || path.extension().is_some_and(|s| s == "sock"))
            {
                ensure!(
                    matches!(UnixStream::connect(&path), Err(e) if e.kind() == io::ErrorKind::ConnectionRefused),
                    "socket in use: {}",
                    path.display()
                );
                fs::remove_file(path)?;
            }
        }
        let log = File::options()
            .create(true)
            .append(true)
            .open(pool_dir(name).join("worker.log"))?;
        // Transfer the flock via stdin so a new manager can detect a worker
        // even if the launching process dies before the control socket binds.
        let lease = File::open(self.dir.join("worker.lock"))?;
        let mut child = Command::new(binary()?)
            .args(pool_args(&pool.devices))
            .args(["serve", "--dir"])
            .arg(&self.dir)
            .stdin(std::mem::replace(&mut self.lease, lease))
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()?;
        let pid = Pid::from_child(&child);
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(pid)
    }

    fn inventory(&self, name: &str) -> Result<String> {
        let control = self.control();
        wait("worker startup", || {
            ensure!(
                !acquire(&self.lease)?,
                "worker exited; see {}",
                pool_dir(name).join("worker.log").display()
            );
            match control.symlink_metadata() {
                Ok(m) => Ok(m.file_type().is_socket() && m.mode() & 0o777 == 0o600),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            }
        })?;
        self.call(&["list"])
    }

    fn peer_pid(&self) -> Result<Pid> {
        let socket = UnixStream::connect(self.control())?;
        Ok(rustix::net::sockopt::socket_peercred(socket)?.pid)
    }

    fn terminate(&self, pid: Pid) -> Result<()> {
        // Pin the process before checking that it inherited this pool's lease.
        let fd = pidfd_open(pid, PidfdFlags::empty())?;
        let stdin = fs::metadata(format!("/proc/{}/fd/0", pid.as_raw_nonzero()))?;
        let lease = self.lease.metadata()?;
        ensure!(
            stdin.dev() == lease.dev() && stdin.ino() == lease.ino(),
            "stale worker PID"
        );
        pidfd_send_signal(fd, Signal::TERM)?;
        wait("worker shutdown", || acquire(&self.lease))
    }
}

pub(super) fn with_worker<T>(name: &str, f: impl FnOnce(&Worker) -> Result<T>) -> Result<T> {
    let _lock = lock(name)?;
    let pool = load(name)?;
    let mut worker = Worker::open(name)?;
    let started = acquire(&worker.lease)?
        .then(|| worker.start(name, &pool))
        .transpose()?;
    let result = worker.inventory(name).and_then(|inventory| {
        ensure!(
            pool_uuid(&inventory)? == pool.uuid,
            "pool UUID mismatch for {name}"
        );
        worker.initial_inventory = inventory;
        Ok(())
    });
    if let Err(error) = result {
        if let Some(pid) = started
            && !acquire(&worker.lease)?
        {
            worker.terminate(pid)?;
        }
        return Err(error);
    }
    f(&worker)
}

pub(super) fn stop(name: &str) -> Result<()> {
    let _lock = lock(name)?;
    let pool = load(name)?;
    let worker = Worker::open(name)?;
    if acquire(&worker.lease)? {
        return Ok(());
    }
    let inventory = worker.inventory(name)?;
    ensure!(
        pool_uuid(&inventory)? == pool.uuid,
        "pool UUID mismatch for {name}"
    );
    let (_, rows) = inventory
        .split_once("NAME\tBYTES\tMODE\tSUBVOL\tEXPORTED\n")
        .context("invalid inventory")?;
    ensure!(
        rows.lines().all(|row| row.ends_with("\tfalse")),
        "volumes still exported; stop their VMs with qtr vm stop --wait first"
    );
    worker.terminate(worker.peer_pid()?)
}
