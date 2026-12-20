//! Only the block graph operations required by managed faults.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use virt::domain::Domain;

#[derive(Deserialize)]
pub struct Device {
    pub qdev: Option<String>,
    pub inserted: Option<Node>,
}

#[derive(Deserialize)]
pub struct Node {
    #[serde(rename = "node-name")]
    pub name: String,
    pub drv: String,
    pub file: String,
    pub ro: bool,
    #[serde(default)]
    pub children: Vec<Child>,
}

#[derive(Deserialize)]
pub struct Child {
    pub child: String,
    #[serde(rename = "node-name")]
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Slice {
    pub name: String,
    pub size: u64,
    pub base: String,
}

fn raw(name: &str, file: &str, size: u64) -> Value {
    json!({"driver":"raw","node-name":name,"offset":0,"size":size,"file":file,"read-only":false})
}

#[derive(Serialize)]
pub struct Rule {
    pub event: &'static str,
    pub iotype: &'static str,
    pub errno: u8,
    #[serde(rename = "delay-ns", skip_serializing_if = "Option::is_none")]
    pub delay: Option<u64>,
}

fn decode<T: DeserializeOwned>(s: &str) -> Result<T> {
    let mut v: Value = serde_json::from_str(s)?;
    if let Some(e) = v.get("error") {
        bail!("QMP: {e}");
    }
    Ok(serde_json::from_value(
        v.get_mut("return").context("missing QMP result")?.take(),
    )?)
}

pub struct Monitor(pub Domain);

impl Monitor {
    /// Verify the running QEMU still holds the pinned inode, even if the
    /// original pathname was moved away and restored after guest startup.
    pub fn verify_open_file(&self, path: &std::path::Path, dev: u64, ino: u64) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        #[derive(Deserialize)]
        struct Cpu {
            #[serde(rename = "thread-id")]
            tid: u32,
        }
        let cpus: Vec<Cpu> = self.call("query-cpus-fast", json!({}))?;
        let tid = cpus.first().context("missing vCPU")?.tid;
        let mut matched = false;
        for fd in std::fs::read_dir(format!("/proc/{tid}/fd"))
            .context("cannot verify live QEMU file descriptors")?
        {
            let fd = fd?.path();
            if std::fs::read_link(&fd).is_ok_and(|p| p == path) {
                let m = std::fs::metadata(fd)?;
                ensure!((m.dev(), m.ino()) == (dev, ino), "QEMU holds another inode");
                matched = true;
            }
        }
        ensure!(matched, "QEMU does not hold the managed clone");
        Ok(())
    }
    fn call<T: DeserializeOwned>(&self, command: &str, arguments: Value) -> Result<T> {
        let request = json!({"execute":command,"arguments":arguments});
        decode(&self.0.qemu_monitor_command(&request.to_string(), 0)?)
            .with_context(|| format!("QMP {command} failed"))
    }
    pub fn nodes(&self) -> Result<Vec<Node>> {
        self.call("query-named-block-nodes", json!({}))
    }
    pub fn disk(&self, alias: &str) -> Result<Node> {
        let devices: Vec<Device> = self.call("query-block", json!({}))?;
        let path = format!("/machine/peripheral/{alias}/virtio-backend");
        let mut found = devices
            .into_iter()
            .filter(|d| d.qdev.as_deref() == Some(&path));
        let disk = found
            .next()
            .and_then(|d| d.inserted)
            .context("missing virtio-blk disk")?;
        ensure!(
            found.next().is_none()
                && disk.drv == "raw"
                && !disk.ro
                && disk.children.len() == 1
                && disk.children[0].child == "file",
            "expected a unique writable raw slice with QMP children"
        );
        Ok(disk)
    }
    pub fn debug(&self, name: &str, base: &str, rules: &[Rule]) -> Result<()> {
        self.call::<Value>(
            "blockdev-add",
            json!({"driver":"blkdebug","node-name":name,"image":base,"inject-error":rules}),
        )?;
        Ok(())
    }
    // The guard owns its inline raw node. Swap its child with the guest
    // slice in one permission transaction so the file never loses its writer.
    pub fn guard(&self, name: &str, size: u64) -> Result<()> {
        self.call::<Value>(
            "blockdev-add",
            json!({
                "driver":"blkdebug","node-name":format!("{name}-g"),
                "image":raw(&format!("{name}-h"), name, size),
                "take-child-perms":["write","consistent-read"],
                "unshare-child-perms":["write","resize"]
            }),
        )?;
        Ok(())
    }
    pub fn switch(&self, slice: &Slice, child: &str, guard: Option<(&str, &str)>) -> Result<()> {
        let mut options = vec![raw(&slice.name, child, slice.size)];
        if let Some((name, other)) = guard {
            options.push(raw(&format!("{name}-h"), other, slice.size));
        }
        self.call::<Value>("blockdev-reopen", json!({"options":options}))?;
        Ok(())
    }
    pub fn nbd(&self, name: &str) -> Result<()> {
        self.call::<Value>("blockdev-add", json!({"driver":"nbd","node-name":name,"server":{"type":"unix","path":name,"abstract":true,"tight":true}}))?;
        Ok(())
    }
    pub fn remove(&self, name: &str) -> Result<()> {
        self.call::<Value>("blockdev-del", json!({"node-name":name}))?;
        Ok(())
    }
}

#[test]
fn rejects_qmp_errors() {
    assert!(decode::<Value>(r#"{"error":{"desc":"unsupported"}}"#).is_err());
    assert!(decode::<Value>("{}").is_err());
    assert!(decode::<Vec<Node>>(r#"{"return":[]}"#).unwrap().is_empty());
}
