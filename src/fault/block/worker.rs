//! Single-connection oldstyle NBD for a local, disposable raw clone.
//! The child inherits the verified file and lives until QEMU disconnects.
use super::Mode;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::FileExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

fn addr(name: &str) -> Result<SocketAddr> {
    Ok(SocketAddr::from_abstract_name(name)?)
}
fn local(s: &UnixStream) -> Result<()> {
    ensure!(
        rustix::net::sockopt::socket_peercred(s)?.uid == rustix::process::geteuid(),
        "unexpected peer"
    );
    Ok(())
}
pub(super) fn launch(file: File, name: &str, mode: Mode) -> Result<()> {
    use clap::ValueEnum;
    let mut child = Command::new(std::env::current_exe()?)
        .env_clear()
        .args([
            "block-worker",
            name,
            mode.to_possible_value().unwrap().get_name(),
        ])
        .stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    thread::spawn(move || child.wait());
    let mut line = String::new();
    reader.read_line(&mut line)?;
    ensure!(line.trim() == "ready", "block worker startup failed");
    Ok(())
}
pub(super) fn control(name: &str, cmd: u8) -> Result<Value> {
    let mut s = UnixStream::connect_addr(&addr(&format!("{name}-ctl"))?)?;
    local(&s)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.write_all(&[cmd])?;
    let result: Value = serde_json::from_reader(s)?;
    ensure!(result["ok"] == true, "block worker: {result}");
    Ok(result)
}

const SECTOR: usize = 512;
struct Disk {
    file: File,
    mode: Mode,
    dirty: BTreeMap<u64, [u8; SECTOR]>,
    flushes: u64,
    lost: Option<usize>,
    uncertain: bool,
    flush_error: bool,
    healed: bool,
}
impl Disk {
    fn commit(&mut self) -> Result<()> {
        // A short write or failed sync may already have changed the clone.
        // Only a full replay and successful sync establish a new boundary.
        self.uncertain = true;
        for (&pos, data) in &self.dirty {
            self.file.write_all_at(data, pos)?;
        }
        self.file.sync_data()?;
        self.uncertain = false;
        self.dirty.clear();
        Ok(())
    }
    fn command(&mut self, cmd: u8) -> Result<Value> {
        match cmd {
            b'a' if !self.healed && matches!(self.mode, Mode::FlushError) => {
                self.flush_error = true;
            }
            b'h' => {
                self.commit()?;
                self.healed = true;
            }
            b'x' if !self.healed && matches!(self.mode, Mode::VolatileCache) => {
                ensure!(
                    !self.uncertain,
                    "persistence is uncertain after a failed flush; heal or complete a successful flush first"
                );
                self.lost.get_or_insert(self.dirty.len());
                self.dirty.clear();
            }
            b'?' => {}
            _ => bail!("invalid cache transition"),
        }
        Ok(
            json!({"ok":true,"dirtySectors":self.dirty.len(),"lostSectors":self.lost,"flushRequests":self.flushes,"healed":self.healed,"persistenceUncertain":self.uncertain,"flushErrorActive":self.flush_error && !self.healed}),
        )
    }
    fn io(&mut self, op: u16, pos: u64, data: &mut [u8]) -> Result<()> {
        ensure!(self.healed || self.lost.is_none(), "disk powered off");
        match op {
            0 => {
                self.file.read_exact_at(data, pos)?;
                for (i, chunk) in data.as_chunks_mut::<SECTOR>().0.iter_mut().enumerate() {
                    if let Some(saved) = self.dirty.get(&(pos + (i * SECTOR) as u64)) {
                        chunk.copy_from_slice(saved);
                    }
                }
            }
            1 if !self.healed && matches!(self.mode, Mode::VolatileCache) => {
                let end = pos + data.len() as u64;
                let overwritten = self.dirty.range(pos..end).count();
                ensure!(
                    self.dirty.len() - overwritten + data.len() / SECTOR <= 131072,
                    "volatile cache full"
                );
                for (i, chunk) in data.as_chunks::<SECTOR>().0.iter().enumerate() {
                    self.dirty.insert(pos + (i * SECTOR) as u64, *chunk);
                }
            }
            1 => self.file.write_all_at(data, pos)?,
            3 => {
                self.flushes += 1;
                ensure!(self.healed || !self.flush_error, "injected flush error");
                self.commit()?;
            }
            _ => bail!("unsupported operation"),
        }
        Ok(())
    }
}
fn serve(mut s: UnixStream, disk: &Mutex<Disk>, size: u64) -> Result<()> {
    // HAS_FLAGS | SEND_FLUSH; no FUA, discard or write zeroes advertised.
    s.write_all(b"NBDMAGIC")?;
    s.write_all(&0x420281861253_u64.to_be_bytes())?;
    s.write_all(&size.to_be_bytes())?;
    s.write_all(&5_u32.to_be_bytes())?;
    s.write_all(&[0; 124])?;
    loop {
        let mut h = [0; 28];
        s.read_exact(&mut h)?;
        ensure!(h[..6] == [0x25, 0x60, 0x95, 0x13, 0, 0], "bad NBD request");
        let op = u16::from_be_bytes(h[6..8].try_into()?);
        if op == 2 {
            return Ok(());
        }
        let pos = u64::from_be_bytes(h[16..24].try_into()?);
        let len = u32::from_be_bytes(h[24..].try_into()?) as usize;
        ensure!(
            len <= 32 << 20
                && len.is_multiple_of(SECTOR)
                && pos.is_multiple_of(SECTOR as u64)
                && pos <= size
                && len as u64 <= size - pos,
            "bad NBD range"
        );
        let mut data = vec![0; len];
        if op == 1 {
            s.read_exact(&mut data)?;
        }
        let ok = disk.lock().unwrap().io(op, pos, &mut data).is_ok();
        s.write_all(&0x67446698_u32.to_be_bytes())?;
        s.write_all(&(if ok { 0_u32 } else { 5 }).to_be_bytes())?;
        s.write_all(&h[8..16])?;
        if ok && op == 0 {
            s.write_all(&data)?;
        }
    }
}
pub fn run(name: &str, mode: Mode) -> Result<()> {
    ensure!(
        matches!(mode, Mode::FlushError | Mode::VolatileCache),
        "unsupported worker mode"
    );
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/proc/self/fd/0")?;
    let size = file.metadata()?.len();
    let disk = Arc::new(Mutex::new(Disk {
        file,
        mode,
        dirty: BTreeMap::new(),
        lost: None,
        uncertain: false,
        flush_error: false,
        flushes: 0,
        healed: false,
    }));
    let listener = UnixListener::bind_addr(&addr(name)?)?;
    let ctl = UnixListener::bind_addr(&addr(&format!("{name}-ctl"))?)?;
    let state = disk.clone();
    thread::spawn(move || {
        for mut client in ctl.incoming().flatten() {
            let mut cmd = [0];
            if local(&client).is_err()
                || client
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .is_err()
                || client.read_exact(&mut cmd).is_err()
            {
                continue;
            }
            let reply = state
                .lock()
                .unwrap()
                .command(cmd[0])
                .unwrap_or_else(|e| json!({"error":e.to_string()}));
            let _ = serde_json::to_writer(client, &reply);
        }
    });
    println!("ready");
    listener.set_nonblocking(true)?;
    for _ in 0..500 {
        if let Ok((stream, _)) = listener.accept()
            && local(&stream).is_ok()
        {
            stream.set_nonblocking(false)?;
            return serve(stream, &disk, size);
        }
        thread::sleep(Duration::from_millis(20));
    }
    bail!("QEMU never attached")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn disk(mode: Mode) -> Disk {
        let file = File::from(
            rustix::fs::memfd_create("qtr-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
        );
        file.set_len(4096).unwrap();
        Disk {
            file,
            mode,
            dirty: BTreeMap::new(),
            flushes: 0,
            lost: None,
            uncertain: false,
            flush_error: false,
            healed: false,
        }
    }
    #[test]
    fn partial_flush_blocks_power_loss_until_replayed() {
        let mut d = disk(Mode::VolatileCache);
        d.io(1, 0, &mut [1; 1024]).unwrap();
        d.io(3, 0, &mut []).unwrap();
        d.io(1, 0, &mut [2; 1024]).unwrap();
        // Force a late write to fail after real sectors were written.
        d.dirty.insert(u64::MAX, [3; 512]);
        assert!(d.io(3, 0, &mut []).is_err());
        assert!(d.command(b'x').is_err());
        let state = d.command(b'?').unwrap();
        assert_eq!(state["persistenceUncertain"], true);
        assert_eq!(state["dirtySectors"], 3);
        assert!(state["lostSectors"].is_null());
        d.dirty.remove(&u64::MAX);
        d.io(3, 0, &mut []).unwrap();
        assert_eq!(d.command(b'x').unwrap()["lostSectors"], 0);
    }
    #[test]
    fn flush_cut_and_heal() {
        let mut d = disk(Mode::VolatileCache);
        d.io(1, 0, &mut [1; 1024]).unwrap();
        d.io(3, 0, &mut []).unwrap();
        d.io(1, 512, &mut [2; 1024]).unwrap();
        let mut buf = [0; 1536];
        d.io(0, 0, &mut buf).unwrap();
        assert_eq!(buf[512..], [2; 1024]);
        for _ in 0..2 {
            assert_eq!(d.command(b'x').unwrap()["lostSectors"], 2);
        }
        assert!(d.io(3, 0, &mut []).is_err());
        d.command(b'h').unwrap();
        d.io(0, 0, &mut buf).unwrap();
        assert_eq!(buf[..1024], [1; 1024]);
        assert_eq!(buf[1024..], [0; 512]);
    }
    #[test]
    fn normal_heal_preserves_dirty_writes() {
        let mut d = disk(Mode::VolatileCache);
        d.io(1, 0, &mut [9; 512]).unwrap();
        d.command(b'h').unwrap();
        let mut buf = [0; 512];
        d.file.read_exact_at(&mut buf, 0).unwrap();
        assert_eq!(buf, [9; 512]);
        assert!(d.command(b'x').is_err());
    }
    #[test]
    fn flush_error_can_be_cleared_out_of_band() {
        let mut d = disk(Mode::FlushError);
        d.io(3, 0, &mut []).unwrap();
        d.command(b'a').unwrap();
        assert!(d.command(b'x').is_err());
        for _ in 0..2 {
            assert!(d.io(3, 0, &mut []).is_err());
        }
        d.command(b'h').unwrap();
        d.io(3, 0, &mut []).unwrap();
    }
}
