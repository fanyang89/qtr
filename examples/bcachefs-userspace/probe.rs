// Experimental userspace worker, compiled inside bcachefs-tools v1.40.1.
#[path = "../wrappers/io.rs"]
mod io;

use bcachefs_kernel::{
    btree::iter::CommitFlags,
    fs::OpenFs,
    opts::OptsGiven,
    os::bio::io_buf,
    posix::{dev::dev_t, dirent, inode, mode::umode_t, namei, str_hash},
    snapshots::{format::Subvolume, subvolume::SubvolInum},
    util::alloc::Flags,
};
use std::ffi::OsStr;

fn main() {
    let action = std::env::args().nth(1).unwrap();
    assert!(matches!(action.as_str(), "write" | "read" | "crash"));
    assert!(std::fs::symlink_metadata("probe.img").unwrap().is_file());
    bcachefs_kernel::os::shrinker::linux_shrinkers_init();
    let fs = OpenFs::open([c"probe.img"].into_iter(), &mut OptsGiven::default(), None).unwrap();
    assert!(!fs.opts().journal_flush_disabled.get());
    let root = SubvolInum::ROOT;
    let name = OsStr::new("volume.raw");
    if action != "read" {
        let mut parent = Default::default();
        let mut file = Default::default();
        let mut subvol = Subvolume::default();
        inode::init_early(&fs, &mut file);
        fs.trans_commit_do(None, CommitFlags::empty(), |t| {
            namei::create_trans(
                t,
                root,
                &mut parent,
                &mut file,
                &mut subvol,
                Some(name),
                0,
                0,
                umode_t(0o100600),
                dev_t::NONE,
                None,
                None,
                SubvolInum::default(),
                namei::CreateFlags::empty(),
            )
        })
        .unwrap();
    }
    let dir = inode::find_by_inum(&fs, root).unwrap();
    let hash = str_hash::hash_info_init(&fs, &dir).unwrap();
    let id = dirent::lookup(&fs, root, &hash, name).unwrap();
    const BLOCK: usize = 4096;
    const { assert!(BLOCK <= io::MAX_IO_SIZE) };
    let mut buf = io_buf(BLOCK, Flags::empty()).unwrap();
    if action != "read" {
        for (offset, value) in [(0, 0x41), (8192, 0x42)] {
            buf.fill(value);
            let res = io::write(&fs, id.inum, offset, id.subvol, 1, &buf, offset + 4096).unwrap();
            println!("write offset={offset} sectors_delta={}", res.sectors_delta);
        }
        // Emulate a guest sector write using an aligned read-modify-write.
        let file = inode::find_by_inum(&fs, id).unwrap();
        io::read(&fs, id, 0, &file, &mut buf).unwrap();
        buf[512..1024].fill(0x43);
        io::write(&fs, id.inum, 0, id.subvol, 1, &buf, 12288).unwrap();
        fs.journal_flush().unwrap();
        println!("journal_flush OK");
        if action == "crash" {
            // SAFETY: Intentionally skip OpenFs::drop and process cleanup.
            unsafe { libc::_exit(77) }
        }
    }
    let file = inode::find_by_inum(&fs, id).unwrap();
    assert_eq!(file.bi_size, 12288);
    for (offset, value) in [(0, 0x41), (4096, 0), (8192, 0x42)] {
        buf.fill(0xff);
        io::read(&fs, id, offset, &file, &mut buf).unwrap();
        let mut expected = [value; BLOCK];
        if offset == 0 {
            expected[512..1024].fill(0x43);
        }
        assert!(buf.iter().eq(expected.iter()), "data mismatch at {offset}");
    }
    println!(
        "{action}: inode={} size={} data, hole, 512-byte overwrite OK",
        id.inum, file.bi_size
    );
    fs.exit().unwrap();
    println!("clean shutdown OK");
}
