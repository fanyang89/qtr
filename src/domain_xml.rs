use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::config::{DiskFormat, GraphicsMode};

pub struct VmLaunchDomainSpec<'a> {
    pub name: &'a str,
    pub machine: Option<&'a str>,
    pub memory: VmLaunchMemorySpec,
    pub vcpus: u32,
    pub cpu: Option<VmLaunchCpuSpec<'a>>,
    pub io_threads: Option<VmLaunchIoThreadsSpec>,
    pub vcpu_tune: Option<VmLaunchVcpuTuneSpec<'a>>,
    pub numa_tune: Option<VmLaunchNumaTuneSpec<'a>>,
    pub disks: &'a [VmLaunchDiskSpec<'a>],
    pub cdroms: &'a [VmLaunchCdromSpec<'a>],
    pub serial_log: Option<&'a Path>,
    pub boot_devices: &'a [BootDevice],
    pub interfaces: &'a [VmLaunchInterfaceSpec<'a>],
    pub graphics: GraphicsSpec<'a>,
}

#[derive(Clone, Copy, Debug)]
pub struct VmLaunchInterfaceSpec<'a> {
    pub id: Option<&'a str>,
    pub interface_type: &'a str,
    pub source_attribute: &'a str,
    pub source: &'a str,
    pub source_mode: Option<&'a str>,
    pub model: &'a str,
    pub mac: Option<&'a str>,
    pub vlan: Option<u16>,
    pub mtu: Option<u32>,
    pub link: Option<&'a str>,
}

#[derive(Clone, Copy, Debug)]
pub struct VmLaunchCdromSpec<'a> {
    pub id: &'a str,
    pub media: Option<&'a Path>,
    pub target: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchMemorySpec {
    pub size_mib: u64,
    pub max_mib: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchCpuFeatureSpec<'a> {
    pub name: &'a str,
    pub policy: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VmLaunchCpuSpec<'a> {
    pub mode: &'a str,
    pub model: Option<&'a str>,
    pub vendor_id: Option<&'a str>,
    pub topology: Option<VmLaunchCpuTopology>,
    pub features: Option<Vec<VmLaunchCpuFeatureSpec<'a>>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchCpuTopology {
    pub sockets: u32,
    pub cores: u32,
    pub threads: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VmLaunchVcpuTuneSpec<'a> {
    pub vcpu_pins: Vec<VmLaunchCpuPinSpec<'a>>,
    pub emulator_pin: Option<&'a str>,
    pub io_thread_pins: Vec<VmLaunchIoThreadPinSpec<'a>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchCpuPinSpec<'a> {
    pub id: u32,
    pub cpuset: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchIoThreadPinSpec<'a> {
    pub id: u32,
    pub cpuset: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VmLaunchNumaTuneSpec<'a> {
    pub memory: Option<VmLaunchNumaMemorySpec<'a>>,
    pub mem_nodes: Vec<VmLaunchNumaMemNodeSpec<'a>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchNumaMemorySpec<'a> {
    pub mode: Option<&'a str>,
    pub placement: Option<&'a str>,
    pub nodeset: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchNumaMemNodeSpec<'a> {
    pub cell_id: u32,
    pub mode: &'a str,
    pub nodeset: &'a str,
}

pub struct VmLaunchDiskSpec<'a> {
    pub id: Option<&'a str>,
    pub path: PathBuf,
    pub format: DiskFormat,
    pub source: VmLaunchDiskSource,
    pub target: String,
    pub bus: String,
    pub cache: Option<&'a str>,
    pub io: Option<&'a str>,
    pub discard: Option<&'a str>,
    pub detect_zeroes: Option<&'a str>,
    pub readonly: Option<bool>,
    pub serial: Option<&'a str>,
    pub io_tune: Option<VmLaunchDiskIoTuneSpec>,
    pub io_threads: Option<VmLaunchIoThreadsSpec>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchDiskIoTuneSpec {
    pub total_bytes_per_sec: Option<u64>,
    pub read_bytes_per_sec: Option<u64>,
    pub write_bytes_per_sec: Option<u64>,
    pub total_iops: Option<u64>,
    pub read_iops: Option<u64>,
    pub write_iops: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmLaunchIoThreadsSpec {
    pub count: u16,
    pub queues: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmLaunchDiskSource {
    File,
    Block,
    Nbd,
    VhostUser,
}

pub(crate) const VHOST_USER_MEMORY_XML: &str = "  <memoryBacking>
    <hugepages/>
    <source type='memfd'/>
    <access mode='shared'/>
  </memoryBacking>\n";

pub const NBD_EXPORT: &str = "rustnbd";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootDevice {
    Hd,
    Cdrom,
}

impl BootDevice {
    fn as_xml(self) -> &'static str {
        match self {
            Self::Hd => "hd",
            Self::Cdrom => "cdrom",
        }
    }
}

pub struct GraphicsSpec<'a> {
    pub mode: GraphicsMode,
    pub vnc_listen: &'a str,
    pub vnc_port: Option<u16>,
}

pub fn parse_boot_devices(value: &str) -> Result<Vec<BootDevice>> {
    let mut devices = Vec::new();

    for item in value.split(',') {
        let item = item.trim();
        match item {
            "hd" => devices.push(BootDevice::Hd),
            "cdrom" => devices.push(BootDevice::Cdrom),
            "" => bail!("boot device must not be empty"),
            _ => bail!("unsupported boot device {item:?}; expected hd or cdrom"),
        }
    }

    if devices.is_empty() {
        bail!("boot order must contain at least one device");
    }

    Ok(devices)
}

pub fn build_vm_launch_domain_xml(spec: VmLaunchDomainSpec<'_>) -> String {
    let boot_xml = spec
        .boot_devices
        .iter()
        .map(|device| format!("    <boot dev='{}'/>\n", device.as_xml()))
        .collect::<String>();
    let disks_xml = spec.disks.iter().map(build_disk_xml).collect::<String>();
    let backing = if spec
        .disks
        .iter()
        .any(|d| d.source == VmLaunchDiskSource::VhostUser)
    {
        VHOST_USER_MEMORY_XML
    } else {
        ""
    };
    let io_threads_xml = spec
        .io_threads
        .map(build_domain_iothreads_xml)
        .unwrap_or_default();
    let scsi_controller_xml = build_scsi_controller_xml(spec.disks);
    let cdroms_xml = spec.cdroms.iter().map(build_cdrom_xml).collect::<String>();
    let console_xml = build_console_xml(spec.serial_log);
    let graphics_xml = build_graphics_xml(spec.graphics);
    let interfaces_xml = spec
        .interfaces
        .iter()
        .map(build_interface_xml)
        .collect::<String>();
    let machine = spec
        .machine
        .map(|machine| format!(" machine='{}'", escape_xml(machine)))
        .unwrap_or_default();
    let max_memory_mib = spec.memory.max_mib.unwrap_or(spec.memory.size_mib);
    let cpu_xml = spec.cpu.map(build_cpu_xml).unwrap_or_default();
    let vcpu_tune_xml = spec.vcpu_tune.map(build_vcpu_tune_xml).unwrap_or_default();
    let numa_tune_xml = spec.numa_tune.map(build_numa_tune_xml).unwrap_or_default();

    format!(
        r#"<domain type='kvm'>
  <name>{name}</name>
  <memory unit='MiB'>{max_memory_mib}</memory>
  <currentMemory unit='MiB'>{memory_mib}</currentMemory>
{backing}  <vcpu placement='static'>{vcpus}</vcpu>
{io_threads_xml}{vcpu_tune_xml}{numa_tune_xml}  <os>
    <type arch='x86_64'{machine}>hvm</type>
{boot_xml}  </os>
  <features>
    <acpi/>
    <apic/>
  </features>
{cpu_xml}  <devices>
{disks_xml}{scsi_controller_xml}{cdroms_xml}{interfaces_xml}    <channel type='unix'>
      <target type='virtio' name='org.qemu.guest_agent.0'/>
    </channel>
{console_xml}{graphics_xml}  </devices>
</domain>
"#,
        name = escape_xml(spec.name),
        max_memory_mib = max_memory_mib,
        memory_mib = spec.memory.size_mib,
        vcpus = spec.vcpus,
        machine = machine,
        cpu_xml = cpu_xml,
        io_threads_xml = io_threads_xml,
        vcpu_tune_xml = vcpu_tune_xml,
        numa_tune_xml = numa_tune_xml,
        boot_xml = boot_xml,
        disks_xml = disks_xml,
        scsi_controller_xml = scsi_controller_xml,
        interfaces_xml = interfaces_xml,
        cdroms_xml = cdroms_xml,
        console_xml = console_xml,
        graphics_xml = graphics_xml,
    )
}

pub fn build_vcpu_tune_xml(spec: VmLaunchVcpuTuneSpec<'_>) -> String {
    if spec.vcpu_pins.is_empty() && spec.emulator_pin.is_none() && spec.io_thread_pins.is_empty() {
        return String::new();
    }

    let mut xml = String::from("  <cputune>\n");
    for pin in spec.vcpu_pins {
        xml.push_str(&format!(
            "    <vcpupin vcpu='{}' cpuset='{}'/>\n",
            pin.id,
            escape_xml(pin.cpuset)
        ));
    }
    if let Some(cpuset) = spec.emulator_pin {
        xml.push_str(&format!(
            "    <emulatorpin cpuset='{}'/>\n",
            escape_xml(cpuset)
        ));
    }
    for pin in spec.io_thread_pins {
        xml.push_str(&format!(
            "    <iothreadpin iothread='{}' cpuset='{}'/>\n",
            pin.id,
            escape_xml(pin.cpuset)
        ));
    }
    xml.push_str("  </cputune>\n");
    xml
}

pub fn build_numa_tune_xml(spec: VmLaunchNumaTuneSpec<'_>) -> String {
    if spec.memory.is_none() && spec.mem_nodes.is_empty() {
        return String::new();
    }

    let mut xml = String::from("  <numatune>\n");
    if let Some(memory) = spec.memory {
        xml.push_str("    <memory");
        push_optional_xml_attribute(&mut xml, "mode", memory.mode);
        push_optional_xml_attribute(&mut xml, "placement", memory.placement);
        push_optional_xml_attribute(&mut xml, "nodeset", memory.nodeset);
        xml.push_str("/>\n");
    }
    for node in spec.mem_nodes {
        xml.push_str(&format!(
            "    <memnode cellid='{}' mode='{}' nodeset='{}'/>\n",
            node.cell_id,
            escape_xml(node.mode),
            escape_xml(node.nodeset)
        ));
    }
    xml.push_str("  </numatune>\n");
    xml
}

fn push_optional_xml_attribute(output: &mut String, name: &str, value: Option<&str>) {
    if let Some(value) = value {
        output.push_str(&format!(" {name}='{}'", escape_xml(value)));
    }
}

pub fn build_interface_xml(spec: &VmLaunchInterfaceSpec<'_>) -> String {
    let mac = spec
        .mac
        .map(|mac| format!("      <mac address='{}'/>\n", escape_xml(mac)))
        .unwrap_or_default();
    let alias = spec
        .id
        .map(|id| format!("      <alias name='ua-qtr-nic-{}'/>\n", escape_xml(id)))
        .unwrap_or_default();
    let vlan = spec
        .vlan
        .map(|vlan| format!("      <vlan>\n        <tag id='{vlan}'/>\n      </vlan>\n"))
        .unwrap_or_default();
    let mtu = spec
        .mtu
        .map(|mtu| format!("      <mtu size='{mtu}'/>\n"))
        .unwrap_or_default();
    let link = spec
        .link
        .map(|link| format!("      <link state='{}'/>\n", escape_xml(link)))
        .unwrap_or_default();
    let source_mode = spec
        .source_mode
        .map(|mode| format!(" mode='{}'", escape_xml(mode)))
        .unwrap_or_default();
    format!(
        "    <interface type='{interface_type}'>\n{mac}      <source {source_attribute}='{source}'{source_mode}/>\n{vlan}      <model type='{model}'/>\n{link}{mtu}{alias}    </interface>\n",
        interface_type = escape_xml(spec.interface_type),
        source_attribute = escape_xml(spec.source_attribute),
        source = escape_xml(spec.source),
        model = escape_xml(spec.model),
    )
}

pub fn build_cpu_xml(spec: VmLaunchCpuSpec<'_>) -> String {
    let attributes = match spec.mode {
        "host-passthrough" => " mode='host-passthrough' check='none' migratable='off'".to_string(),
        "host-model" => " mode='host-model'".to_string(),
        "custom" => " mode='custom' match='exact'".to_string(),
        mode => format!(" mode='{}'", escape_xml(mode)),
    };
    let model = spec
        .model
        .map(|model| {
            let vendor_id = spec
                .vendor_id
                .map(|vendor_id| format!(" vendor_id='{}'", escape_xml(vendor_id)))
                .unwrap_or_default();
            format!(
                "    <model fallback='forbid'{vendor_id}>{}</model>\n",
                escape_xml(model),
            )
        })
        .unwrap_or_default();
    let topology = spec
        .topology
        .map(|topology| {
            format!(
                "    <topology sockets='{}' cores='{}' threads='{}'/>\n",
                topology.sockets, topology.cores, topology.threads
            )
        })
        .unwrap_or_default();
    let features = spec
        .features
        .iter()
        .flatten()
        .map(|feature| {
            format!(
                "    <feature policy='{}' name='{}'/>\n",
                escape_xml(feature.policy),
                escape_xml(feature.name)
            )
        })
        .collect::<String>();

    if model.is_empty() && topology.is_empty() && features.is_empty() {
        format!("  <cpu{attributes}/>\n")
    } else {
        format!("  <cpu{attributes}>\n{model}{topology}{features}  </cpu>\n")
    }
}

fn build_domain_iothreads_xml(spec: VmLaunchIoThreadsSpec) -> String {
    format!("  <iothreads>{}</iothreads>\n", spec.count)
}

pub fn build_virtio_scsi_controller_xml(spec: Option<VmLaunchIoThreadsSpec>) -> String {
    match spec {
        Some(spec) => format!(
            r#"    <controller type='scsi' index='0' model='virtio-scsi'>
      <driver queues='{queues}'>
{mapping}      </driver>
    </controller>
"#,
            queues = spec.queues,
            mapping = build_iothreads_mapping_xml(spec, "        "),
        ),
        None => "    <controller type='scsi' index='0' model='virtio-scsi'/>\n".to_string(),
    }
}

fn build_scsi_controller_xml(disks: &[VmLaunchDiskSpec<'_>]) -> String {
    let Some(_) = disks.iter().find(|disk| disk.bus == "scsi") else {
        return String::new();
    };
    let io_threads = disks
        .iter()
        .find(|disk| disk.bus == "scsi" && disk.io == Some("threads"))
        .and_then(|disk| disk.io_threads);

    build_virtio_scsi_controller_xml(io_threads)
}

pub fn build_disk_xml(disk: &VmLaunchDiskSpec<'_>) -> String {
    let path = escape_xml(&disk.path.display().to_string());
    let (disk_type, source) = match disk.source {
        VmLaunchDiskSource::File => ("file", format!("<source file='{path}'/>")),
        VmLaunchDiskSource::Block => ("block", format!("<source dev='{path}'/>")),
        VmLaunchDiskSource::VhostUser => {
            ("vhostuser", format!("<source type='unix' path='{path}'/>"))
        }
        VmLaunchDiskSource::Nbd => (
            "network",
            format!(
                "<source protocol='nbd' name='{NBD_EXPORT}'><host transport='unix' socket='{path}'/></source>"
            ),
        ),
    };
    let cache = disk
        .cache
        .map(|cache| format!(" cache='{cache}'"))
        .unwrap_or_default();
    let io = disk.io.map(|io| format!(" io='{io}'")).unwrap_or_default();
    let discard = disk
        .discard
        .map(|discard| format!(" discard='{discard}'"))
        .unwrap_or_default();
    let detect_zeroes = disk
        .detect_zeroes
        .map(|detect_zeroes| format!(" detect_zeroes='{detect_zeroes}'"))
        .unwrap_or_default();
    let queues = disk
        .io_threads
        .map(|io_threads| format!(" queues='{}'", io_threads.queues))
        .unwrap_or_default();
    let driver = match disk.io_threads {
        Some(io_threads) => format!(
            r#"      <driver name='qemu' type='{format}'{cache}{io}{discard}{detect_zeroes}{queues}>
{mapping}      </driver>
"#,
            format = disk.format.as_qemu_arg(),
            cache = cache,
            io = io,
            discard = discard,
            detect_zeroes = detect_zeroes,
            queues = queues,
            mapping = build_iothreads_mapping_xml(io_threads, "        "),
        ),
        None => format!(
            "      <driver name='qemu' type='{format}'{cache}{io}{discard}{detect_zeroes}{queues}/>\n",
            format = disk.format.as_qemu_arg(),
            cache = cache,
            io = io,
            discard = discard,
            detect_zeroes = detect_zeroes,
            queues = queues,
        ),
    };
    let alias = disk
        .id
        .map(|id| format!("      <alias name='ua-qtr-disk-{}'/>\n", escape_xml(id)))
        .unwrap_or_default();
    let readonly = if disk.readonly == Some(true) {
        "      <readonly/>\n"
    } else {
        ""
    };
    let serial = disk
        .serial
        .map(|serial| format!("      <serial>{}</serial>\n", escape_xml(serial)))
        .unwrap_or_default();
    let io_tune = disk.io_tune.map(build_disk_iotune_xml).unwrap_or_default();

    format!(
        r#"    <disk type='{disk_type}' device='disk'>
{driver}      {source}
      <target dev='{target}' bus='{bus}'/>
{io_tune}{readonly}{serial}{alias}    </disk>
"#,
        disk_type = disk_type,
        driver = driver,
        target = escape_xml(&disk.target),
        bus = escape_xml(&disk.bus),
        io_tune = io_tune,
        readonly = readonly,
        serial = serial,
        alias = alias,
    )
}

fn build_disk_iotune_xml(spec: VmLaunchDiskIoTuneSpec) -> String {
    let mut xml = "      <iotune>\n".to_string();
    for (name, value) in [
        ("total_bytes_sec", spec.total_bytes_per_sec),
        ("read_bytes_sec", spec.read_bytes_per_sec),
        ("write_bytes_sec", spec.write_bytes_per_sec),
        ("total_iops_sec", spec.total_iops),
        ("read_iops_sec", spec.read_iops),
        ("write_iops_sec", spec.write_iops),
    ] {
        if let Some(value) = value {
            xml.push_str(&format!("        <{name}>{value}</{name}>\n"));
        }
    }
    xml.push_str("      </iotune>\n");
    xml
}

fn build_iothreads_mapping_xml(spec: VmLaunchIoThreadsSpec, indent: &str) -> String {
    let mut xml = format!("{indent}<iothreads>\n");
    for id in 1..=spec.count {
        xml.push_str(&format!("{indent}  <iothread id='{id}'>\n"));
        for queue in (id - 1..spec.queues).step_by(usize::from(spec.count)) {
            xml.push_str(&format!("{indent}    <queue id='{queue}'/>\n"));
        }
        xml.push_str(&format!("{indent}  </iothread>\n"));
    }
    xml.push_str(&format!("{indent}</iothreads>\n"));
    xml
}

pub fn virtio_blk_disk_target(index: usize) -> String {
    format!("vd{}", disk_suffix(index))
}

pub fn virtio_scsi_disk_target(index: usize) -> String {
    format!("sd{}", disk_suffix(index))
}

fn disk_suffix(mut index: usize) -> String {
    let mut suffix = Vec::new();
    loop {
        suffix.push(char::from(
            b'a' + u8::try_from(index % 26).expect("modulo fits u8"),
        ));
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }

    suffix.reverse();
    suffix.into_iter().collect::<String>()
}

pub const CDROM_TARGET: &str = "sda";

pub fn build_cdrom_xml(cdrom: &VmLaunchCdromSpec<'_>) -> String {
    let source = cdrom
        .media
        .map(|path| {
            format!(
                "      <source file='{}'/>\n",
                escape_xml(&path.display().to_string())
            )
        })
        .unwrap_or_default();
    format!(
        r#"    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
{source}      <target dev='{target}' bus='sata'/>
      <readonly/>
      <alias name='ua-qtr-cdrom-{id}'/>
    </disk>
"#,
        source = source,
        target = escape_xml(cdrom.target),
        id = escape_xml(cdrom.id),
    )
}

fn build_console_xml(serial_log: Option<&Path>) -> String {
    match serial_log {
        Some(path) => format!(
            r#"    <console type='file'>
      <source path='{path}'/>
      <target type='serial' port='0'/>
    </console>
"#,
            path = escape_xml(&path.display().to_string()),
        ),
        None => r#"    <console type='pty'>
      <target type='serial' port='0'/>
    </console>
"#
        .to_string(),
    }
}

fn build_graphics_xml(spec: GraphicsSpec<'_>) -> String {
    match spec.mode {
        GraphicsMode::None => String::new(),
        GraphicsMode::Vnc => {
            let port = spec
                .vnc_port
                .map(|port| port.to_string())
                .unwrap_or_else(|| "-1".to_string());
            let autoport = if spec.vnc_port.is_some() { "no" } else { "yes" };

            format!(
                r#"    <graphics type='vnc' port='{port}' autoport='{autoport}'>
      <listen type='address' address='{listen}'/>
    </graphics>
    <controller type='usb' model='qemu-xhci'/>
    <input type='tablet' bus='usb'/>
"#,
                port = port,
                autoport = autoport,
                listen = escape_xml(spec.vnc_listen),
            )
        }
    }
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk_spec(target: &str, bus: &str) -> VmLaunchDiskSpec<'static> {
        VmLaunchDiskSpec {
            id: None,
            path: PathBuf::from("/var/lib/libvirt/images/sys.qcow2"),
            format: DiskFormat::Qcow2,
            source: VmLaunchDiskSource::File,
            target: target.to_string(),
            bus: bus.to_string(),
            cache: None,
            io: None,
            discard: None,
            detect_zeroes: None,
            readonly: None,
            serial: None,
            io_tune: None,
            io_threads: None,
        }
    }

    #[test]
    fn disk_suffix_follows_libvirt_device_naming() {
        let cases = [
            (0, "vda"),
            (1, "vdb"),
            (25, "vdz"),
            (26, "vdaa"),
            (27, "vdab"),
            (51, "vdaz"),
            (52, "vdba"),
            (702, "vdaaa"), // 26 + 26*26 wraps to a third letter
        ];
        for (index, expected) in cases {
            assert_eq!(virtio_blk_disk_target(index), expected, "index {index}");
        }
        assert_eq!(virtio_scsi_disk_target(0), "sda");
        assert_eq!(virtio_scsi_disk_target(26), "sdaa");
    }

    #[test]
    fn parses_boot_devices() {
        assert_eq!(parse_boot_devices("hd").unwrap(), vec![BootDevice::Hd]);
        assert_eq!(
            parse_boot_devices("cdrom,hd").unwrap(),
            vec![BootDevice::Cdrom, BootDevice::Hd]
        );
        assert_eq!(
            parse_boot_devices(" hd , cdrom ").unwrap(),
            vec![BootDevice::Hd, BootDevice::Cdrom]
        );
    }

    #[test]
    fn rejects_invalid_boot_devices() {
        for value in ["", "hd,", ",hd", "hd,,cdrom", "foo", "HD"] {
            assert!(parse_boot_devices(value).is_err(), "value {value:?}");
        }
    }

    #[test]
    fn escapes_all_xml_special_characters() {
        assert_eq!(
            escape_xml("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
        assert_eq!(escape_xml("plain"), "plain");
    }

    #[test]
    fn maps_queues_to_iothreads_round_robin() {
        let xml = build_iothreads_mapping_xml(
            VmLaunchIoThreadsSpec {
                count: 2,
                queues: 4,
            },
            "",
        );
        assert_eq!(
            xml,
            "<iothreads>\n  <iothread id='1'>\n    <queue id='0'/>\n    <queue id='2'/>\n  </iothread>\n  <iothread id='2'>\n    <queue id='1'/>\n    <queue id='3'/>\n  </iothread>\n</iothreads>\n"
        );
    }

    #[test]
    fn maps_fewer_queues_than_iothreads() {
        let xml = build_iothreads_mapping_xml(
            VmLaunchIoThreadsSpec {
                count: 4,
                queues: 2,
            },
            "",
        );
        assert!(xml.contains("<iothread id='1'>\n    <queue id='0'/>\n  </iothread>"));
        assert!(xml.contains("<iothread id='2'>\n    <queue id='1'/>\n  </iothread>"));
        assert!(xml.contains("<iothread id='3'>\n  </iothread>"));
        assert!(xml.contains("<iothread id='4'>\n  </iothread>"));
    }

    #[test]
    fn builds_disk_xml_for_file_and_block_sources() {
        let mut file = disk_spec("vda", "virtio");
        file.id = Some("root");
        let file_xml = build_disk_xml(&file);
        assert!(file_xml.contains("<disk type='file' device='disk'>"));
        assert!(file_xml.contains("<source file='/var/lib/libvirt/images/sys.qcow2'/>"));
        assert!(file_xml.contains("<target dev='vda' bus='virtio'/>"));
        assert!(file_xml.contains("<alias name='ua-qtr-disk-root'/>"));

        let mut block = disk_spec("sda", "scsi");
        block.source = VmLaunchDiskSource::Block;
        block.path = PathBuf::from("/dev/disk/by-id/test");
        let block_xml = build_disk_xml(&block);
        assert!(block_xml.contains("<disk type='block' device='disk'>"));
        assert!(block_xml.contains("<source dev='/dev/disk/by-id/test'/>"));
    }

    #[test]
    fn builds_advanced_disk_options() {
        let mut disk = disk_spec("vda", "virtio");
        disk.discard = Some("unmap");
        disk.detect_zeroes = Some("unmap");
        disk.readonly = Some(true);
        disk.serial = Some("root&disk");
        disk.io_tune = Some(VmLaunchDiskIoTuneSpec {
            total_bytes_per_sec: Some(10_000_000),
            read_bytes_per_sec: None,
            write_bytes_per_sec: None,
            total_iops: None,
            read_iops: Some(400),
            write_iops: Some(100),
        });

        let xml = build_disk_xml(&disk);

        assert!(xml.contains("discard='unmap' detect_zeroes='unmap'"));
        assert!(xml.contains("<readonly/>"));
        assert!(xml.contains("<serial>root&amp;disk</serial>"));
        assert!(xml.contains("<total_bytes_sec>10000000</total_bytes_sec>"));
        assert!(xml.contains("<read_iops_sec>400</read_iops_sec>"));
        assert!(xml.contains("<write_iops_sec>100</write_iops_sec>"));
    }

    #[test]
    fn builds_network_and_bridge_interfaces() {
        let network = build_interface_xml(&VmLaunchInterfaceSpec {
            id: Some("primary"),
            interface_type: "network",
            source_attribute: "network",
            source: "default",
            source_mode: None,
            model: "virtio",
            mac: Some("52:54:00:12:34:56"),
            vlan: None,
            mtu: None,
            link: None,
        });
        let bridge = build_interface_xml(&VmLaunchInterfaceSpec {
            id: Some("storage"),
            interface_type: "bridge",
            source_attribute: "bridge",
            source: "br-storage",
            source_mode: None,
            model: "e1000e",
            mac: None,
            vlan: Some(100),
            mtu: Some(9000),
            link: Some("down"),
        });
        let direct = build_interface_xml(&VmLaunchInterfaceSpec {
            id: Some("uplink"),
            interface_type: "direct",
            source_attribute: "dev",
            source: "eno1",
            source_mode: Some("bridge"),
            model: "virtio",
            mac: None,
            vlan: None,
            mtu: None,
            link: None,
        });

        assert!(network.contains("<mac address='52:54:00:12:34:56'/>"));
        assert!(network.contains("<source network='default'/>"));
        assert!(network.contains("<alias name='ua-qtr-nic-primary'/>"));
        assert!(bridge.contains("<interface type='bridge'>"));
        assert!(bridge.contains("<source bridge='br-storage'/>"));
        assert!(bridge.contains("<model type='e1000e'/>"));
        assert!(bridge.contains("<tag id='100'/>"));
        assert!(bridge.contains("<mtu size='9000'/>"));
        assert!(bridge.contains("<link state='down'/>"));
        assert!(direct.contains("<interface type='direct'>"));
        assert!(direct.contains("<source dev='eno1' mode='bridge'/>"));
    }

    #[test]
    fn disk_xml_escapes_paths() {
        let mut disk = disk_spec("vda", "virtio");
        disk.path = PathBuf::from("/tmp/a&b.qcow2");
        let xml = build_disk_xml(&disk);
        assert!(xml.contains("<source file='/tmp/a&amp;b.qcow2'/>"));
    }

    #[test]
    fn domain_xml_only_adds_scsi_controller_for_scsi_disks() {
        let boot_devices = [BootDevice::Hd];
        let virtio_disks = [disk_spec("vda", "virtio")];
        let xml = build_vm_launch_domain_xml(VmLaunchDomainSpec {
            name: "test",
            machine: None,
            memory: VmLaunchMemorySpec {
                size_mib: 1024,
                max_mib: None,
            },
            vcpus: 1,
            cpu: None,
            io_threads: None,
            vcpu_tune: None,
            numa_tune: None,
            disks: &virtio_disks,
            cdroms: &[],
            serial_log: None,
            boot_devices: &boot_devices,
            interfaces: &[],
            graphics: GraphicsSpec {
                mode: GraphicsMode::None,
                vnc_listen: "127.0.0.1",
                vnc_port: None,
            },
        });
        assert!(!xml.contains("virtio-scsi"));

        let scsi_disks = [disk_spec("sda", "scsi")];
        let xml = build_vm_launch_domain_xml(VmLaunchDomainSpec {
            name: "test",
            machine: None,
            memory: VmLaunchMemorySpec {
                size_mib: 1024,
                max_mib: None,
            },
            vcpus: 1,
            cpu: None,
            io_threads: None,
            vcpu_tune: None,
            numa_tune: None,
            disks: &scsi_disks,
            cdroms: &[],
            serial_log: None,
            boot_devices: &boot_devices,
            interfaces: &[],
            graphics: GraphicsSpec {
                mode: GraphicsMode::None,
                vnc_listen: "127.0.0.1",
                vnc_port: None,
            },
        });
        assert!(xml.contains("<controller type='scsi' index='0' model='virtio-scsi'/>"));
    }

    #[test]
    fn builds_loaded_and_empty_cdrom_trays() {
        let loaded = build_cdrom_xml(&VmLaunchCdromSpec {
            id: "installer",
            media: Some(Path::new("/isos/os&tools.iso")),
            target: "sda",
        });
        let empty = build_cdrom_xml(&VmLaunchCdromSpec {
            id: "tools",
            media: None,
            target: "sdb",
        });

        assert!(loaded.contains("<source file='/isos/os&amp;tools.iso'/>"));
        assert!(loaded.contains("<target dev='sda' bus='sata'/>"));
        assert!(loaded.contains("<alias name='ua-qtr-cdrom-installer'/>"));
        assert!(!empty.contains("<source"));
        assert!(empty.contains("<target dev='sdb' bus='sata'/>"));
        assert!(empty.contains("<readonly/>"));
        assert!(empty.contains("<alias name='ua-qtr-cdrom-tools'/>"));
    }

    #[test]
    fn builds_machine_cpu_topology_and_memory_range() {
        let boot_devices = [BootDevice::Hd];
        let disks = [disk_spec("vda", "virtio")];
        let xml = build_vm_launch_domain_xml(VmLaunchDomainSpec {
            name: "test",
            machine: Some("pc-q35-10.0"),
            memory: VmLaunchMemorySpec {
                size_mib: 4096,
                max_mib: Some(8192),
            },
            vcpus: 8,
            cpu: Some(VmLaunchCpuSpec {
                mode: "custom",
                model: Some("EPYC-Milan"),
                vendor_id: Some("AuthenticAMD"),
                topology: Some(VmLaunchCpuTopology {
                    sockets: 2,
                    cores: 2,
                    threads: 2,
                }),
                features: None,
            }),
            io_threads: None,
            vcpu_tune: None,
            numa_tune: None,
            disks: &disks,
            cdroms: &[],
            serial_log: None,
            boot_devices: &boot_devices,
            interfaces: &[],
            graphics: GraphicsSpec {
                mode: GraphicsMode::None,
                vnc_listen: "127.0.0.1",
                vnc_port: None,
            },
        });

        assert!(xml.contains("<memory unit='MiB'>8192</memory>"));
        assert!(xml.contains("<currentMemory unit='MiB'>4096</currentMemory>"));
        assert!(xml.contains("<vcpu placement='static'>8</vcpu>"));
        assert!(xml.contains("<type arch='x86_64' machine='pc-q35-10.0'>hvm</type>"));
        assert!(xml.contains("<cpu mode='custom' match='exact'>"));
        assert!(
            xml.contains("<model fallback='forbid' vendor_id='AuthenticAMD'>EPYC-Milan</model>")
        );
        assert!(xml.contains("<topology sockets='2' cores='2' threads='2'/>"));
    }

    #[test]
    fn builds_and_escapes_cpu_features() {
        let xml = build_cpu_xml(VmLaunchCpuSpec {
            mode: "host-model",
            model: None,
            vendor_id: None,
            topology: None,
            features: Some(vec![
                VmLaunchCpuFeatureSpec {
                    name: "a&b<c>'\"",
                    policy: "require",
                },
                VmLaunchCpuFeatureSpec {
                    name: "vmx",
                    policy: "forbid",
                },
            ]),
        });

        assert!(xml.contains("<feature policy='require' name='a&amp;b&lt;c&gt;&apos;&quot;'/>"));
        assert!(xml.contains("<feature policy='forbid' name='vmx'/>"));
    }

    #[test]
    fn builds_cpu_and_numa_tuning() {
        let cpu = build_vcpu_tune_xml(VmLaunchVcpuTuneSpec {
            vcpu_pins: vec![
                VmLaunchCpuPinSpec {
                    id: 0,
                    cpuset: "2-3",
                },
                VmLaunchCpuPinSpec {
                    id: 1,
                    cpuset: "4-5",
                },
            ],
            emulator_pin: Some("0-1"),
            io_thread_pins: vec![VmLaunchIoThreadPinSpec { id: 1, cpuset: "6" }],
        });
        let numa = build_numa_tune_xml(VmLaunchNumaTuneSpec {
            memory: Some(VmLaunchNumaMemorySpec {
                mode: Some("strict"),
                placement: Some("static"),
                nodeset: Some("0-1"),
            }),
            mem_nodes: vec![VmLaunchNumaMemNodeSpec {
                cell_id: 0,
                mode: "preferred",
                nodeset: "1",
            }],
        });

        assert!(cpu.contains("<vcpupin vcpu='0' cpuset='2-3'/>"));
        assert!(cpu.contains("<emulatorpin cpuset='0-1'/>"));
        assert!(cpu.contains("<iothreadpin iothread='1' cpuset='6'/>"));
        assert!(numa.contains("<memory mode='strict' placement='static' nodeset='0-1'/>"));
        assert!(numa.contains("<memnode cellid='0' mode='preferred' nodeset='1'/>"));
    }

    #[test]
    fn graphics_xml_sets_autoport_only_without_explicit_port() {
        let spec = GraphicsSpec {
            mode: GraphicsMode::Vnc,
            vnc_listen: "127.0.0.1",
            vnc_port: None,
        };
        let xml = build_graphics_xml(spec);
        assert!(xml.contains("port='-1' autoport='yes'"));

        let spec = GraphicsSpec {
            mode: GraphicsMode::Vnc,
            vnc_listen: "127.0.0.1",
            vnc_port: Some(5901),
        };
        let xml = build_graphics_xml(spec);
        assert!(xml.contains("port='5901' autoport='no'"));

        let spec = GraphicsSpec {
            mode: GraphicsMode::None,
            vnc_listen: "127.0.0.1",
            vnc_port: None,
        };
        assert!(build_graphics_xml(spec).is_empty());
    }
}
