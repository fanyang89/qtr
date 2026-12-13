use crate::io as engine;
use bcachefs_kernel::{
    fs::Fs, os::bio::io_buf, posix::inode, snapshots::subvolume::SubvolInum, util::alloc::Flags,
};
use std::io::{self, Read, Seek, SeekFrom, Write};

const BLOCK: usize = 4096;

// Each volume is served by one registered thread. Serial access keeps
// partial-block read-modify-writes from interleaving.
pub struct Volume<'a> {
    fs: &'a Fs,
    id: SubvolInum,
    pos: u64,
    size: u64,
    replicas: u32,
    pub write_gate: std::sync::Arc<std::sync::Mutex<()>>,
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

impl<'a> Volume<'a> {
    pub fn open(fs: &'a Fs, id: SubvolInum) -> io::Result<Self> {
        if fs.block_bytes() != BLOCK as u64 {
            return Err(io_error("expected 4 KiB bcachefs blocks"));
        }
        bcachefs_kernel::snapshots::subvolume::is_ro(fs, id.subvol).map_err(io_error)?;
        let file = inode::find_by_inum(fs, id).map_err(io_error)?;
        if !file.bi_size.is_multiple_of(BLOCK as u64) {
            return Err(io_error("expected a block-aligned volume"));
        }
        let replicas = bcachefs_kernel::posix::inode_opts::get_inode(fs, &file).data_replicas;
        Ok(Self {
            write_gate: Default::default(),
            fs,
            id,
            pos: 0,
            size: file.bi_size,
            replicas: u32::from(replicas).max(1),
        })
    }

    pub fn grow(&mut self, size: u64) -> io::Result<()> {
        if size <= self.size || !size.is_multiple_of(BLOCK as u64) || size > i64::MAX as u64 {
            return Err(io_error("new capacity must be larger and 4 KiB aligned"));
        }
        let mut zero = io_buf(BLOCK, Flags::empty()).map_err(io_error)?;
        zero.fill(0);
        engine::write(
            self.fs,
            self.id.inum,
            size - BLOCK as u64,
            self.id.subvol,
            self.replicas,
            &zero,
            size,
        )
        .map_err(io_error)?;
        self.size = size;
        self.flush()
    }

    fn range(&self, len: usize) -> io::Result<(u64, usize, usize)> {
        if len as u64 > self.size - self.pos {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let start = self.pos / BLOCK as u64 * BLOCK as u64;
        let skip = (self.pos - start) as usize;
        let aligned = (skip + len).next_multiple_of(BLOCK);
        if aligned > engine::MAX_IO_SIZE {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok((start, skip, aligned))
    }

    fn read_aligned(&self, start: u64, buf: &mut [u8]) -> io::Result<()> {
        let inode = inode::find_by_inum(self.fs, self.id).map_err(io_error)?;
        engine::read(self.fs, self.id, start, &inode, buf).map_err(io_error)
    }
}

impl Seek for Volume<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let pos = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.size.checked_add_signed(delta),
        };
        self.pos = pos
            .filter(|&p| p <= self.size)
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

impl Read for Volume<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.pos == self.size {
            return Ok(0);
        }
        let (start, skip, aligned) = self.range(out.len())?;
        let mut buf = io_buf(aligned, Flags::empty()).map_err(io_error)?;
        self.read_aligned(start, &mut buf)?;
        out.copy_from_slice(&buf[skip..skip + out.len()]);
        self.pos += out.len() as u64;
        Ok(out.len())
    }
}

impl Write for Volume<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let _guard = self.write_gate.lock().map_err(io_error)?;
        if data.is_empty() {
            return Ok(0);
        }
        let (start, skip, aligned) = self.range(data.len())?;
        let mut buf = io_buf(aligned, Flags::empty()).map_err(io_error)?;
        if aligned != data.len() {
            self.read_aligned(start, &mut buf)?;
        }
        buf[skip..skip + data.len()].copy_from_slice(data);
        engine::write(
            self.fs,
            self.id.inum,
            start,
            self.id.subvol,
            self.replicas,
            &buf,
            self.size,
        )
        .map_err(io_error)?;
        self.pos += data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.fs.journal_flush().map_err(io_error)
    }
}
