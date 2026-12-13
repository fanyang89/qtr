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
use std::{
    collections::BTreeSet,
    ffi::{CString, OsStr},
    fs::{self, File},
    io::Write,
    os::fd::AsRawFd,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::Command,
};
use volume::Volume;

#[derive(Parser)]
#[command(about = "Experimental offline pool management and local NBD exports")]
struct Cli {
    /// Dedicated bcachefs device or pool image.
    #[arg(long)]
    pool: PathBuf,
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
    Delete {
        name: String,
    },
    /// Export each writable volume on DIR/NAME.sock until SIGTERM or SIGINT.
    Serve {
        #[arg(long)]
        dir: PathBuf,
        #[arg(required = true)]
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

fn init(path: &Path, size_mib: Option<u64>) -> Result<()> {
    let formatter = std::env::current_exe()?.with_file_name("bcachefs");
    ensure!(formatter.is_file(), "missing sibling bcachefs formatter");
    if let Some(size) = size_mib {
        let len = bytes(size)?;
        File::create_new(path)?.set_len(len)?;
    } else {
        ensure!(
            path.metadata()?.file_type().is_block_device(),
            "expected a block device"
        );
    }
    // Never force an overwrite. Only the explicit init operation runs mkfs.
    let status = Command::new(formatter)
        .args(["format", "--block_size=4k"])
        .arg(path.canonicalize()?)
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

fn list(fs: &Fs) -> Result<()> {
    let mut listing = Listing::default();
    let mut hash = str_hash::hash_info_init(fs, &inode::find_by_inum(fs, ROOT)?)?;
    dirent::readdir(fs, ROOT, &mut hash, &mut listing)?;
    println!("pool {}", uuid::Uuid::from_bytes(fs.sb.user_uuid().b));
    println!("NAME\tBYTES\tMODE\tSUBVOL");
    for name in listing.names {
        let (_, data) = find(fs, &name)?;
        let mode = match subvolume::is_ro(fs, data.subvol) {
            Ok(()) => "rw",
            Err(e) if e.matches(Errno::EROFS) => "ro",
            Err(e) => return Err(e.into()),
        };
        println!(
            "{name}\t{}\t{mode}\t{}",
            inode::find_by_inum(fs, data)?.bi_size,
            data.subvol
        );
    }
    Ok(())
}

struct Socket(PathBuf);
impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn serve(fs: &Fs, dir: &Path, names: &[String]) -> Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    let (stop, notify) = UnixStream::pair()?;
    for signal in [libc::SIGINT, libc::SIGTERM] {
        signal_hook::low_level::pipe::register(signal, notify.try_clone()?)?;
    }
    let mut exports = Vec::new();
    for name in names {
        let (_, id) = find(fs, name)?;
        let volume = Volume::open(fs, id)?;
        let path = dir.join(format!("{name}.sock"));
        let listener =
            UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
        let socket = Socket(path);
        fs::set_permissions(&socket.0, fs::Permissions::from_mode(0o660))?;
        exports.push((listener, socket, volume));
    }
    std::thread::scope(|scope| -> Result<()> {
        let mut workers = Vec::new();
        for (listener, socket, mut volume) in exports {
            let stop = &stop;
            let notify = &notify;
            workers.push(scope.spawn(move || -> Result<()> {
                bcachefs_kernel::os::sched::linux_thread_init();
                let result = (|| -> Result<()> {
                    let mut events = [
                        PollFd::new(stop, PollFlags::IN),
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
            }));
        }
        println!("ready: {} volumes", workers.len());
        for worker in workers {
            worker.join().expect("storage thread panicked")?;
        }
        Ok(())
    })
}

fn run(fs: &Fs, action: Action) -> Result<()> {
    ensure!(
        fs.block_bytes() == 4096 && !fs.opts().journal_flush_disabled.get(),
        "expected 4 KiB blocks and journal flushes"
    );
    match action {
        Action::Init { .. } => unreachable!(),
        Action::List => return list(fs),
        Action::Create { name, size_mib } => {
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
        Action::Grow { name, size_mib } => {
            let (_, data) = find(fs, &name)?;
            Volume::open(fs, data)?.grow(bytes(size_mib)?)?;
        }
        Action::Snapshot {
            ref source,
            ref name,
        }
        | Action::Clone {
            ref source,
            ref name,
        } => {
            let (dir, _) = find(fs, source)?;
            create(
                fs,
                ROOT,
                &key(name)?,
                Some(dir),
                matches!(action, Action::Snapshot { .. }),
            )?;
        }
        Action::Delete { name } => delete(fs, &name, find(fs, &name)?.0)?,
        Action::Serve { dir, names } => serve(fs, &dir, &names)?,
    }
    fs.journal_flush()?;
    Ok(())
}

fn main() -> Result<()> {
    let args = Cli::parse();
    if let Action::Init { size_mib, .. } = args.command {
        return init(&args.pool, size_mib);
    }
    let lock = File::options().read(true).write(true).open(&args.pool)?;
    ensure!(
        lock.metadata()?.is_file() || lock.metadata()?.file_type().is_block_device(),
        "expected pool image or device"
    );
    lock.try_lock().context("pool in use")?;
    // Open the inode we locked even if the original path is replaced.
    let path = CString::new(format!("/proc/self/fd/{}", lock.as_raw_fd()))?;
    bcachefs_kernel::os::shrinker::linux_shrinkers_init();
    let fs = OpenFs::open(
        [path.as_c_str()].into_iter(),
        &mut OptsGiven::default(),
        None,
    )?;
    let result = run(&fs, args.command);
    fs.exit()?;
    result
}
