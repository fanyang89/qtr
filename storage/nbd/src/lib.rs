//! One Unix socket per volume. Keep all callbacks on the owning thread.
use std::{
    io::{self, Read, Seek, Write},
    os::unix::net::UnixStream,
};

// nbd 0.3.1 advertises this name in its NBD_OPT_LIST response.
const EXPORT: &str = "rustnbd";

pub fn session(mut stream: UnixStream, volume: &mut (impl Read + Write + Seek)) -> io::Result<()> {
    let size = volume.seek(io::SeekFrom::End(0))?;
    nbd::server::handshake(&mut stream, |name| {
        if name != EXPORT {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(nbd::Export {
            size,
            send_flush: true,
            data: (),
            ..Default::default()
        })
    })?;
    nbd::server::transmission(stream, volume)
}
