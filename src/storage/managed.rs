use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

use super::worker::{Worker, with_worker};

pub(super) fn check_name(name: &str) -> Result<()> {
    ensure!(
        (1..=32).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "expected 1–32 ASCII letters, digits, '-' or '_': {name:?}"
    );
    Ok(())
}

fn root(var: &str, default: &str) -> PathBuf {
    env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| default.into())
}

pub(super) fn pool_dir(name: &str) -> PathBuf {
    root("QTR_STORAGE_DIR", "/var/lib/qtr/pools").join(name)
}

pub(super) fn socket_dir(name: &str) -> PathBuf {
    root("QTR_STORAGE_RUN_DIR", "/run/qtr").join(name)
}

struct Volume<'a> {
    pool: &'a str,
    name: &'a str,
}

impl<'a> Volume<'a> {
    fn parse(value: &'a str) -> Result<Self> {
        let (pool, name) = value.split_once('/').context("expected POOL/VOLUME")?;
        check_name(pool)?;
        check_name(name)?;
        ensure!(
            pool_dir(pool).is_absolute() && socket_dir(pool).is_absolute(),
            "storage directories must be absolute"
        );
        Ok(Self { pool, name })
    }

    fn key(&self) -> String {
        format!("v_{}", self.name)
    }

    // Length framing keeps a_b/c distinct from a/b_c in the worker's flat namespace.
    fn prefix(&self) -> String {
        format!("s_{}_{}_", self.name.len(), self.name)
    }

    fn point(&self, name: &str) -> Result<String> {
        check_name(name)?;
        let key = self.prefix() + name;
        ensure!(
            key.len() <= 63,
            "combined volume and snapshot name too long"
        );
        Ok(key)
    }

    fn socket(&self) -> PathBuf {
        socket_dir(self.pool).join(format!("{}.sock", self.key()))
    }
}

pub(crate) fn volume_path(value: &str) -> Result<PathBuf> {
    let path = Volume::parse(value)?.socket();
    ensure!(path.as_os_str().len() < 108, "volume socket path too long");
    Ok(path)
}

pub(crate) fn volume_name(path: &Path) -> Option<String> {
    let pool = path.parent()?.file_name()?.to_str()?;
    let name = path
        .file_name()?
        .to_str()?
        .strip_prefix("v_")?
        .strip_suffix(".sock")?;
    let value = format!("{pool}/{name}");
    (volume_path(&value).ok()? == path).then_some(value)
}

struct Entry<'a> {
    key: &'a str,
    bytes: u64,
    readonly: bool,
    exported: bool,
}

fn inventory(text: &str) -> Result<impl Iterator<Item = Result<Entry<'_>>>> {
    let (_, rows) = text
        .split_once("NAME\tBYTES\tMODE\tSUBVOL\tEXPORTED\n")
        .context("invalid worker inventory")?;
    Ok(rows.lines().map(|line| {
        let fields: Vec<_> = line.split('\t').collect();
        ensure!(
            fields.len() == 5 && matches!(fields[2], "ro" | "rw"),
            "invalid worker inventory: {line}"
        );
        Ok(Entry {
            key: fields[0],
            bytes: fields[1].parse()?,
            readonly: fields[2] == "ro",
            exported: fields[4].parse()?,
        })
    }))
}

fn exported(worker: &Worker, key: &str) -> Result<bool> {
    for entry in inventory(&worker.initial_inventory)? {
        let entry = entry?;
        if entry.key == key {
            ensure!(!entry.readonly, "expected a writable volume");
            return Ok(entry.exported);
        }
    }
    anyhow::bail!("volume {key} not found")
}

pub(crate) fn attach(path: &Path) -> Result<bool> {
    let Some(value) = volume_name(path) else {
        return Ok(false);
    };
    let volume = Volume::parse(&value)?;
    with_worker(volume.pool, |worker| {
        let key = volume.key();
        let new = !exported(worker, &key)?;
        if new {
            worker.call(&["export", &key])?;
        }
        Ok(new)
    })
}

pub(crate) fn detach(path: &Path) -> Result<()> {
    let Some(value) = volume_name(path) else {
        return Ok(());
    };
    let volume = Volume::parse(&value)?;
    if !path.exists() {
        return Ok(());
    }
    with_worker(volume.pool, |worker| {
        let key = volume.key();
        if exported(worker, &key)? {
            worker.call(&["unexport", &key])?;
        }
        Ok(())
    })
}

pub(super) fn create_volume(value: &str, mib: u64, source: Option<&Path>) -> Result<()> {
    let volume = Volume::parse(value)?;
    let key = volume.key();
    let socket = volume_path(value)?;
    if let Some(source) = source {
        ensure!(source.is_file(), "expected a local image file");
        let output = Command::new("qemu-img")
            .args(["info", "--output=json"])
            .arg(source.canonicalize()?)
            .output()?;
        ensure!(
            output.status.success(),
            "cannot inspect image: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        ensure!(
            matches!(info["format"].as_str(), Some("raw" | "qcow2")),
            "expected raw or qcow2"
        );
        ensure!(
            info["virtual-size"]
                .as_u64()
                .context("missing virtual size")?
                <= mib << 20,
            "image exceeds volume capacity"
        );
    }
    with_worker(volume.pool, |worker| {
        worker.call(&["create", &key, "--size-mib", &mib.to_string()])?;
        if let Some(source) = source {
            let import = || -> Result<()> {
                worker.call(&["export", &key])?;
                let status = Command::new("qemu-img")
                    .args(["convert", "-n", "--target-is-zero", "-O", "raw"])
                    .arg(source.canonicalize()?)
                    .arg(format!("nbd+unix:///rustnbd?socket={}", socket.display()))
                    .status();
                worker.call(&["unexport", &key])?;
                ensure!(status?.success(), "image import failed");
                Ok(())
            };
            if let Err(error) = import() {
                worker
                    .call(&["delete", &key])
                    .with_context(|| format!("{error:#}; failed to clean up {value}"))?;
                return Err(error);
            }
        }
        Ok(())
    })
}

pub(super) fn list_volumes(pool: &str) -> Result<()> {
    with_worker(pool, |worker| {
        println!("VOLUME\tBYTES\tEXPORTED");
        for entry in inventory(&worker.initial_inventory)? {
            let entry = entry?;
            if let Some(name) = entry.key.strip_prefix("v_")
                && !entry.readonly
            {
                println!("{pool}/{name}\t{}\t{}", entry.bytes, entry.exported);
            }
        }
        Ok(())
    })
}

pub(super) fn snapshot(value: &str, name: &str) -> Result<()> {
    let volume = Volume::parse(value)?;
    let point = volume.point(name)?;
    with_worker(volume.pool, |worker| {
        worker.call(&["snapshot", &volume.key(), &point])?;
        Ok(())
    })
}

pub(super) fn list_snapshots(value: &str) -> Result<()> {
    let volume = Volume::parse(value)?;
    let prefix = volume.prefix();
    with_worker(volume.pool, |worker| {
        println!("SNAPSHOT\tBYTES");
        for entry in inventory(&worker.initial_inventory)? {
            let entry = entry?;
            if let Some(name) = entry.key.strip_prefix(&prefix)
                && entry.readonly
            {
                println!("{name}\t{}", entry.bytes);
            }
        }
        Ok(())
    })
}

pub(super) fn rollback(value: &str, name: &str) -> Result<()> {
    let volume = Volume::parse(value)?;
    let point = volume.point(name)?;
    with_worker(volume.pool, |worker| {
        let key = volume.key();
        // The worker rejects unexport while a guest still has an NBD session.
        if exported(worker, &key)? {
            worker
                .call(&["unexport", &key])
                .context("stop the VM before rollback")?;
        }
        worker.call(&["rollback", &point, &key])?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_paths_are_reversible_and_confined() {
        let path = volume_path("optane0/root").unwrap();
        assert_eq!(volume_name(&path).as_deref(), Some("optane0/root"));
        assert!(volume_name(Path::new("/tmp/optane0/v_root.sock")).is_none());
        for invalid in ["../root", "a/b/c", "/root", "a/..", "a/", "a/../b"] {
            assert!(volume_path(invalid).is_err());
        }
    }

    #[test]
    fn snapshot_names_are_scoped_to_the_volume() {
        let a = Volume::parse("pool/a").unwrap();
        let ab = Volume::parse("pool/a_b").unwrap();
        assert!(!ab.point("c").unwrap().starts_with(&a.prefix()));
        assert_ne!(a.point("b_c").unwrap(), ab.point("c").unwrap());
    }
}
