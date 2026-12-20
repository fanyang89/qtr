use std::{net::SocketAddr, path::PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Debug, Parser)]
#[command(author, version, about = "QEMU/libvirt VM manager")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(hide = true)]
    BlockWorker {
        name: String,
        #[arg(value_enum)]
        mode: crate::fault::block::Mode,
    },
    #[command(about = "Create virtual disk images")]
    Disk(DiskArgs),

    #[command(about = "Configure host prerequisites")]
    Host(HostArgs),

    #[command(about = "Manage storage pools, volumes, snapshots and external backends")]
    Storage(StorageArgs),

    #[command(about = "Manage libvirt virtual networks")]
    Net(NetArgs),

    #[command(about = "Manage regular QEMU virtual machines")]
    Vm(VmArgs),

    #[command(about = "Manage server-tracked experiment runs")]
    Run(RunArgs),

    #[command(about = "Inject, observe, and heal host-side faults on managed runs")]
    Fault(FaultArgs),

    /// Test or bisect a Linux guest kernel under virtme-ng.
    Kernel {
        #[command(subcommand)]
        command: KernelCommand,
    },

    /// Manage bundled agent skills.
    Skill {
        #[command(subcommand)]
        command: SkillCommand,
    },

    #[command(about = "Serve the qtr Web UI and API")]
    Web(WebArgs),
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[arg(
        long,
        env = "QTR_API_URL",
        default_value = "http://127.0.0.1:8080",
        global = true
    )]
    pub api_url: String,

    #[arg(long, env = "QTR_API_TOKEN", hide_env_values = true, global = true)]
    pub token: Option<String>,

    #[arg(long, env = "QTR_API_TOKEN_FILE", global = true)]
    pub token_file: Option<PathBuf>,

    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: RunCommand,
}

#[derive(Debug, Subcommand)]
pub enum RunCommand {
    /// Create or fetch an active managed run
    Create { id: String },
    /// List managed runs
    List,
    /// Show details, resources, and faults for one run
    Show { id: String },
    /// Show the event timeline for one run
    Events { id: String },
    /// Export a managed run's infrastructure evidence under OUTPUT/ID
    Collect {
        id: String,
        #[arg(long, default_value = "evidence")]
        output: std::path::PathBuf,
    },
    /// Heal active faults and destroy all owned resources for a run
    Cleanup { id: String },
}

#[derive(Debug, Args)]
pub struct FaultArgs {
    #[arg(
        long,
        env = "QTR_API_URL",
        default_value = "http://127.0.0.1:8080",
        global = true
    )]
    pub api_url: String,

    #[arg(long, env = "QTR_API_TOKEN", hide_env_values = true, global = true)]
    pub token: Option<String>,

    #[arg(long, env = "QTR_API_TOKEN_FILE", global = true)]
    pub token_file: Option<PathBuf>,

    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: FaultCommand,
}

#[derive(Debug, Subcommand)]
pub enum FaultCommand {
    /// Inject a host-side fault on an opted-in managed raw disk
    Block {
        #[arg(value_enum)]
        mode: crate::fault::block::Mode,
        #[arg(long)]
        run: String,
        #[arg(long)]
        vm: String,
        #[arg(long)]
        image: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        delay_ms: Option<u32>,
    },
    /// List faults recorded for a run
    List {
        #[arg(long)]
        run: String,
    },
    /// Observe whether a fault is active on the host and read its counters
    Observe {
        #[arg(long)]
        run: String,
        fault_id: String,
    },
    /// Heal a single fault
    Heal {
        #[arg(long)]
        run: String,
        fault_id: String,
    },
    /// Heal all unhealed faults in a run (reverse creation order)
    HealAll {
        #[arg(long)]
        run: String,
    },
    /// Inject host-side network faults
    Net {
        #[command(subcommand)]
        command: FaultNetCommand,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum FaultPartitionDirectionArg {
    OneWay,
    Both,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum FaultNetworkProtocolArg {
    Tcp,
    Udp,
    Icmp,
}

#[derive(Debug, Subcommand)]
pub enum FaultNetCommand {
    /// Disconnect a VM virtual NIC link via libvirt (zero extra privileges)
    LinkDown {
        #[arg(long)]
        run: String,
        #[arg(long)]
        vm: String,
        #[arg(long)]
        interface: Option<String>,
        #[arg(long)]
        id: Option<String>,
    },
    /// Isolate traffic between disjoint VM groups on the same bridge using nftables
    Partition {
        #[arg(long)]
        run: String,
        #[arg(long, required = true)]
        from: Vec<String>,
        #[arg(long, required = true)]
        to: Vec<String>,
        #[arg(long, value_enum, default_value_t = FaultPartitionDirectionArg::Both)]
        direction: FaultPartitionDirectionArg,
        #[arg(long)]
        interface: Option<String>,
        #[arg(long, value_enum)]
        protocol: Option<FaultNetworkProtocolArg>,
        #[arg(long = "port")]
        ports: Vec<u16>,
        #[arg(long)]
        id: Option<String>,
    },
    /// Apply tc netem shaping on a VM's host TAP device (host egress = guest inbound)
    Netem {
        #[arg(long)]
        run: String,
        #[arg(long)]
        vm: String,
        #[arg(long)]
        interface: Option<String>,
        #[arg(long)]
        delay_ms: Option<u32>,
        #[arg(long)]
        jitter_ms: Option<u32>,
        #[arg(long)]
        loss_percent: Option<f64>,
        #[arg(long)]
        corrupt_percent: Option<f64>,
        #[arg(long)]
        duplicate_percent: Option<f64>,
        #[arg(long)]
        reorder_percent: Option<f64>,
        #[arg(long)]
        rate_kbit: Option<u64>,
        #[arg(long)]
        id: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillCommand {
    /// Install qtr-lab for one or more agents, or all supported agents.
    #[command(arg_required_else_help = true)]
    Install {
        /// Target agents (opencode, claude, codex, or all).
        #[arg(required = true, value_enum)]
        agents: Vec<SkillAgent>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SkillAgent {
    Opencode,
    #[value(alias = "claude-code")]
    Claude,
    Codex,
    All,
}

#[derive(Debug, Subcommand)]
pub enum KernelCommand {
    /// Continue an interrupted bisection using its frozen inputs.
    Resume {
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a revision and run a guest shell test.
    Test {
        #[arg(long)]
        rev: String,
        #[command(flatten)]
        args: KernelArgs,
    },
    /// Find the first revision that reproduces a guest regression.
    Bisect {
        #[arg(long)]
        good: String,
        #[arg(long)]
        bad: String,
        #[command(flatten)]
        args: KernelArgs,
    },
}

#[derive(Debug, Args)]
pub struct KernelArgs {
    /// Local Linux Git checkout.
    #[arg(long)]
    pub repo: PathBuf,
    /// Baseline .config (defaults to a minimal virtme-ng guest config).
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Guest shell script: exit 0 for good, 42 for bad, 125 to skip.
    #[arg(long)]
    pub test: PathBuf,
    /// New directory outside the kernel checkout for builds and logs.
    #[arg(long)]
    pub out: PathBuf,
    /// Shared ccache directory for GCC kernel builds.
    #[arg(long)]
    pub ccache_dir: Option<PathBuf>,
    /// Parallel make jobs (defaults to available CPUs).
    #[arg(short, long)]
    pub jobs: Option<std::num::NonZeroUsize>,
    /// Timeout in seconds per guest, including boot.
    #[arg(long, default_value = "120")]
    pub timeout: std::num::NonZeroU64,
    /// Require all literal kernel console fragments during the test to vote bad (repeatable).
    #[arg(long, value_name = "TEXT")]
    pub console_match: Vec<String>,
}

#[derive(Debug, Args)]
pub struct WebArgs {
    /// HTTP listen address.
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub listen: SocketAddr,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Directory containing the built Web UI assets.
    #[arg(long, default_value = "web/dist")]
    pub web_dir: PathBuf,

    /// Bearer token required by the management API.
    #[arg(
        long,
        env = "QTR_API_TOKEN",
        hide_env_values = true,
        required_unless_present = "api_token_file",
        conflicts_with = "api_token_file"
    )]
    pub api_token: Option<String>,

    /// File containing the bearer token required by the management API.
    #[arg(
        long,
        value_name = "FILE",
        required_unless_present = "api_token",
        conflicts_with = "api_token"
    )]
    pub api_token_file: Option<PathBuf>,

    /// Directory containing server state and VM manifests.
    #[arg(long, default_value = ".qtr/server")]
    pub state_dir: PathBuf,

    /// Directory containing managed VM disk images.
    #[arg(long, default_value = ".tmp/disks")]
    pub image_root: PathBuf,

    /// Directory containing installation media.
    #[arg(long, default_value = ".tmp/iso")]
    pub media_root: PathBuf,

    /// Directory containing installation and serial logs.
    #[arg(long, default_value = ".tmp/logs")]
    pub log_root: PathBuf,

    /// Maximum size of one disk image upload in bytes.
    #[arg(long, default_value_t = 68_719_476_736)]
    pub max_image_upload_bytes: u64,

    /// Maximum size of one ISO upload in bytes.
    #[arg(long, default_value_t = 34_359_738_368)]
    pub max_iso_upload_bytes: u64,
}

#[derive(Debug, Args)]
pub struct DiskArgs {
    #[command(subcommand)]
    pub command: DiskCommand,
}

#[derive(Debug, Subcommand)]
pub enum DiskCommand {
    #[command(about = "Print disk image information")]
    Info(DiskInfoArgs),

    #[command(about = "Create a new raw or qcow2 disk")]
    Create(DiskCreateArgs),

    #[command(about = "Create a qcow2 overlay from a backing file")]
    Overlay(DiskOverlayArgs),

    #[command(about = "Clone an offline raw disk using filesystem copy-on-write")]
    Reflink {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        path: PathBuf,
    },
}

#[derive(Debug, Args)]
pub struct DiskInfoArgs {
    /// Disk image path.
    #[arg(long)]
    pub path: PathBuf,
}

#[derive(Debug, Args)]
pub struct DiskCreateArgs {
    /// Output disk path.
    #[arg(long)]
    pub path: PathBuf,

    /// New disk format.
    #[arg(long, value_enum)]
    pub format: DiskFormat,

    /// New disk size, for example 100G.
    #[arg(long)]
    pub size: String,
}

#[derive(Debug, Args)]
pub struct DiskOverlayArgs {
    /// Output qcow2 overlay path.
    #[arg(long)]
    pub path: PathBuf,

    /// Backing image read by the overlay.
    #[arg(long)]
    pub backing_file: PathBuf,

    /// Backing image format.
    #[arg(long, value_enum, default_value_t = DiskFormat::Qcow2)]
    pub backing_format: DiskFormat,
}

#[derive(
    Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum, utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum DiskFormat {
    Raw,
    Qcow2,
}

#[derive(Debug, Args)]
pub struct HostArgs {
    #[command(subcommand)]
    pub command: HostCommand,
}

#[derive(Debug, Subcommand)]
pub enum HostCommand {
    #[command(about = "Allow a user to manage qemu:///system without a polkit agent")]
    SetupLibvirtAccess(SetupLibvirtAccessArgs),

    #[command(about = "Grant QEMU filesystem access for a VM YAML definition")]
    FixVmPerms(FixVmPermsArgs),

    #[command(
        about = "Install a systemd drop-in granting CAP_NET_ADMIN for host-side network faults"
    )]
    SetupFaultNet(SetupFaultNetArgs),
}

#[derive(Debug, Args)]
pub struct SetupFaultNetArgs {
    /// Systemd drop-in path to write.
    #[arg(
        long,
        default_value = "/etc/systemd/system/qtr.service.d/fault-net.conf"
    )]
    pub drop_in_path: PathBuf,

    /// Print actions without changing the host.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct FixVmPermsArgs {
    /// YAML VM definition file.
    #[arg(short, long, value_name = "FILE")]
    pub file: PathBuf,

    /// QEMU process user to grant filesystem ACLs to.
    #[arg(long, default_value = "qemu")]
    pub qemu_user: String,

    /// Print actions without changing the host.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct SetupLibvirtAccessArgs {
    /// User to grant libvirt management access to. Defaults to SUDO_USER.
    #[arg(long)]
    pub user: Option<String>,

    /// Group allowed by the generated polkit rule.
    #[arg(long, default_value = "libvirt")]
    pub group: String,

    /// Polkit rule path to write.
    #[arg(long, default_value = "/etc/polkit-1/rules.d/80-qtr-libvirt.rules")]
    pub rule_path: PathBuf,

    /// QEMU process user to grant filesystem ACLs to.
    #[arg(long, default_value = "qemu")]
    pub qemu_user: String,

    /// Directory QEMU may read and write. Can be passed more than once.
    #[arg(long)]
    pub qemu_rw_dir: Vec<PathBuf>,

    /// Directory QEMU may read. Can be passed more than once.
    #[arg(long)]
    pub qemu_ro_dir: Vec<PathBuf>,

    /// Print actions without changing the host.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct StorageArgs {
    /// State file for external storage backends.
    #[arg(long, default_value = ".qtr/storage.yaml")]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: StorageCommand,
}

#[derive(Debug, Subcommand)]
pub enum StorageCommand {
    /// Manage storage pools.
    #[command(subcommand)]
    Pool(PoolCommand),

    /// Manage volumes in a pool.
    #[command(subcommand)]
    Volume(VolumeCommand),

    /// Manage volume snapshots.
    #[command(subcommand)]
    Snapshot(SnapshotCommand),

    #[command(about = "Print host storage prerequisites")]
    Status,

    #[command(about = "Register a storage backend")]
    Add(StorageAddArgs),

    #[command(about = "List registered storage backends")]
    List,

    #[command(about = "Scan a storage backend for volumes")]
    Scan(StorageBackendArgs),

    #[command(about = "List volumes from a storage backend")]
    Volumes(StorageBackendArgs),

    #[command(about = "Connect a storage volume to the host")]
    Connect(StorageVolumeArgs),

    #[command(about = "Disconnect a storage volume from the host")]
    Disconnect(StorageVolumeArgs),
}

#[derive(Debug, Subcommand)]
pub enum PoolCommand {
    /// Format dedicated devices or create new pool images.
    Create {
        name: String,
        #[arg(required = true, value_name = "DEVICE")]
        devices: Vec<PathBuf>,
        /// Data and metadata copies. Required for multiple members.
        #[arg(long)]
        replicas: Option<u32>,
        /// Create each backing file at this size (M/G/T or MiB/GiB/TiB).
        #[arg(long = "size", value_name = "SIZE", value_parser = parse_size_mib)]
        size_mib: Option<u64>,
    },
    /// Register an existing pool.
    Register {
        name: String,
        #[arg(required = true, value_name = "DEVICE")]
        devices: Vec<PathBuf>,
    },
    /// List registered pools.
    List,
    /// Stop a pool worker.
    Stop { name: String },
}

#[derive(Debug, Subcommand)]
pub enum VolumeCommand {
    /// Create a volume in a pool.
    Create {
        #[arg(value_name = "POOL/VOLUME")]
        volume: String,
        /// Volume size (M/G/T or MiB/GiB/TiB).
        #[arg(long = "size", value_name = "SIZE", value_parser = parse_size_mib)]
        size_mib: u64,
        /// Initialize the volume from a local raw or qcow2 image.
        #[arg(long, value_name = "PATH")]
        from: Option<PathBuf>,
    },
    /// List volumes in a pool.
    List { pool: String },
}

#[derive(Debug, Subcommand)]
pub enum SnapshotCommand {
    /// Create a volume snapshot.
    Create(SnapshotArgs),
    /// List snapshots of a volume.
    List {
        #[arg(value_name = "POOL/VOLUME")]
        volume: String,
    },
    /// Restore a volume to a snapshot.
    Rollback(SnapshotArgs),
}

#[derive(Debug, Args)]
pub struct SnapshotArgs {
    #[arg(value_name = "POOL/VOLUME")]
    pub volume: String,
    pub snapshot: String,
}

fn parse_size_mib(value: &str) -> Result<u64, &'static str> {
    let unit = value.trim_start_matches(|c: char| c.is_ascii_digit());
    let multiplier = match unit {
        "M" | "MiB" => 1,
        "G" | "GiB" => 1024,
        "T" | "TiB" => 1024 * 1024,
        _ => return Err("expected a positive integer followed by M, G, T, MiB, GiB or TiB"),
    };
    let amount = value[..value.len() - unit.len()]
        .parse::<std::num::NonZeroU64>()
        .map_err(|_| "expected a positive integer in range")?;
    amount
        .get()
        .checked_mul(multiplier)
        .filter(|&mib| mib <= (i64::MAX as u64 >> 20))
        .ok_or("size exceeds storage capacity limit")
}

#[derive(Debug, Args)]
pub struct StorageAddArgs {
    #[command(subcommand)]
    pub command: StorageAddCommand,
}

#[derive(Debug, Subcommand)]
pub enum StorageAddCommand {
    #[command(about = "Register an iSCSI storage backend")]
    Iscsi(StorageAddIscsiArgs),
}

#[derive(Debug, Args)]
pub struct StorageAddIscsiArgs {
    /// Backend name shown by qtr.
    #[arg(long)]
    pub name: String,

    /// Storage service address.
    #[arg(long)]
    pub address: String,

    /// Storage service port.
    #[arg(long, default_value_t = 3260)]
    pub port: u16,
}

#[derive(Debug, Args)]
pub struct StorageBackendArgs {
    /// Backend name.
    pub name: String,
}

#[derive(Debug, Args)]
pub struct StorageVolumeArgs {
    /// Volume reference, for example backend/volume.
    pub volume: String,
}

#[derive(Debug, Args)]
pub struct NetArgs {
    #[command(subcommand)]
    pub command: NetCommand,
}

#[derive(Debug, Subcommand)]
pub enum NetCommand {
    #[command(about = "Define a NAT network")]
    Create(NetCreateArgs),

    #[command(about = "Start a defined network")]
    Start(NetNameArgs),

    #[command(about = "Stop an active network")]
    Stop(NetNameArgs),

    #[command(about = "Remove an inactive network definition")]
    Undefine(NetNameArgs),

    #[command(about = "Print network state")]
    Info(NetNameArgs),
}

#[derive(Debug, Args)]
pub struct NetCreateArgs {
    /// Libvirt network name.
    #[arg(long)]
    pub name: String,

    /// Optional host bridge name. Omit to let libvirt allocate one.
    #[arg(long)]
    pub bridge: Option<String>,

    /// Gateway address on the virtual network.
    #[arg(long, default_value = "192.168.100.1")]
    pub address: String,

    /// IPv4 netmask for the virtual network.
    #[arg(long, default_value = "255.255.255.0")]
    pub netmask: String,

    /// First DHCP address handed to guests.
    #[arg(long, default_value = "192.168.100.2")]
    pub dhcp_start: String,

    /// Last DHCP address handed to guests.
    #[arg(long, default_value = "192.168.100.254")]
    pub dhcp_end: String,

    /// Start the network after defining it.
    #[arg(long)]
    pub start: bool,

    /// Start the network automatically when libvirt starts.
    #[arg(long)]
    pub autostart: bool,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct NetNameArgs {
    /// Libvirt network name.
    pub name: String,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct VmArgs {
    #[command(subcommand)]
    pub command: VmCommand,
}

#[derive(Debug, Subcommand)]
pub enum VmCommand {
    #[command(about = "Install an operating system into a new VM")]
    Install(VmInstallArgs),

    #[command(about = "Print VM capabilities reported by libvirt")]
    Capabilities(VmCapabilitiesArgs),

    #[command(about = "Write a starter VM YAML definition")]
    Init(VmInitArgs),

    #[command(about = "Apply a VM definition from a YAML file")]
    Apply(VmApplyArgs),

    #[command(about = "Dump a defined VM as a YAML file")]
    Dump(VmDumpArgs),

    #[command(about = "List defined VMs")]
    List(VmListArgs),

    #[command(about = "Start a defined VM")]
    Start(VmStartArgs),

    #[command(about = "Stop a running VM")]
    Stop(VmStopArgs),

    #[command(about = "Request a reboot of a running VM")]
    Reboot(VmNameArgs),

    #[command(about = "Immediately reset a running VM")]
    Reset(VmNameArgs),

    #[command(about = "Suspend a running VM")]
    Suspend(VmNameArgs),

    #[command(about = "Resume a suspended VM")]
    Resume(VmNameArgs),

    #[command(about = "Query or change VM autostart")]
    Autostart(VmAutostartArgs),

    #[command(about = "Save a running VM using libvirt managed save")]
    Save(VmNameArgs),

    #[command(about = "Restore a VM from libvirt managed save")]
    Restore(VmNameArgs),

    #[command(about = "Query or remove a managed save image")]
    SavedState(VmSavedStateArgs),

    #[command(about = "Expand a VM disk without allowing shrink")]
    DiskResize(VmDiskResizeArgs),

    #[command(about = "Remove an inactive VM definition")]
    Rm(VmRemoveArgs),

    #[command(about = "Print the VNC endpoint for a running VM")]
    Vnc(VmNameArgs),

    #[command(about = "Run a shell command through QEMU Guest Agent")]
    Exec(VmExecArgs),

    #[command(about = "Copy one file between host and guest")]
    Cp(VmCpArgs),
}

#[derive(Debug, Args)]
pub struct VmInstallArgs {
    #[command(subcommand)]
    pub command: VmInstallCommand,
}

#[derive(Debug, Subcommand)]
pub enum VmInstallCommand {
    #[command(about = "Install Fedora Server from a local DVD ISO")]
    Fedora(VmInstallFedoraArgs),
}

#[derive(Debug, Args)]
pub struct VmInstallFedoraArgs {
    /// New libvirt domain name.
    #[arg(long)]
    pub name: String,
    /// Fedora Server DVD x86_64 ISO.
    #[arg(long, value_name = "FILE")]
    pub iso: PathBuf,
    /// New root disk path (.raw for raw, otherwise qcow2). Must not exist.
    #[arg(long, value_name = "FILE")]
    pub disk: PathBuf,
    /// New root disk capacity.
    #[arg(long, default_value = "40GiB")]
    pub disk_size: String,
    /// Final qtr VM YAML path. The path must not exist.
    #[arg(short, long, value_name = "FILE")]
    pub output: PathBuf,
    /// Serial console log path. Defaults beside the output manifest.
    #[arg(long, value_name = "FILE")]
    pub serial_log: Option<PathBuf>,
    /// virt-install log path. Defaults beside the output manifest.
    #[arg(long, value_name = "FILE")]
    pub install_log: Option<PathBuf>,
    /// OpenSSH public key installed for the qtr user.
    #[arg(long, value_name = "FILE")]
    pub ssh_key: PathBuf,
    /// Guest memory size in MiB.
    #[arg(long, default_value_t = 4096)]
    pub memory_mib: u64,
    /// Number of guest vCPUs.
    #[arg(long, default_value_t = 2)]
    pub vcpus: u32,
    /// Libvirt network attached to the VM.
    #[arg(long, default_value = "default")]
    pub network: String,
    /// Installed system hostname. Defaults to the VM name.
    #[arg(long)]
    pub hostname: Option<String>,
    /// Fedora repository mirror configured in the installed guest.
    #[arg(long, value_enum, default_value_t = FedoraMirror::Official)]
    pub mirror: FedoraMirror,
    /// Maximum seconds for the unattended installation.
    #[arg(long, default_value_t = 7200)]
    pub timeout_secs: u64,
    /// Maximum seconds to wait for post-install Guest Agent verification.
    #[arg(long, default_value_t = 300)]
    pub verify_timeout_secs: u64,
    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
    /// Print the installation plan without creating resources.
    #[arg(long)]
    pub dry_run: bool,
    /// Keep the domain, disk and private work directory after failure.
    #[arg(long)]
    pub keep_failed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum FedoraMirror {
    Official,
    Tuna,
}

#[derive(Debug, Args)]
pub struct VmCapabilitiesArgs {
    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Guest architecture to query. Omit to use the libvirt default.
    #[arg(long)]
    pub arch: Option<String>,

    /// QEMU machine type to query. Omit to use the libvirt default.
    #[arg(long)]
    pub machine: Option<String>,

    /// Libvirt virtualization type.
    #[arg(long, default_value = "kvm")]
    pub virtualization: String,

    /// Print machine-readable JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct VmInitArgs {
    /// Libvirt domain name used in the template.
    #[arg(long, default_value = "install-os")]
    pub name: String,

    /// Output YAML file. Omit to write to stdout.
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Disk path used in the template. May be passed multiple times.
    #[arg(long, value_name = "PATH")]
    pub disk: Vec<PathBuf>,

    /// Installation ISO path used in the template.
    #[arg(long, default_value = "/path/to/installer.iso")]
    pub cdrom: PathBuf,

    /// Generate a hard-disk-only template without an installer ISO.
    #[arg(long)]
    pub no_cdrom: bool,

    /// Guest memory size in GiB.
    #[arg(long, default_value_t = 4)]
    pub memory_gib: u64,

    /// Number of guest vCPUs.
    #[arg(long, default_value_t = 2)]
    pub vcpus: u32,

    /// QEMU machine type. Omit to use the libvirt default.
    #[arg(long)]
    pub machine: Option<String>,

    /// Libvirt network attached to the VM.
    #[arg(long, default_value = "default")]
    pub network: String,

    /// Address VNC listens on.
    #[arg(long, default_value = "127.0.0.1")]
    pub vnc_listen: String,
}

#[derive(Debug, Args)]
pub struct VmApplyArgs {
    /// YAML VM definition file.
    #[arg(short, long, value_name = "FILE")]
    pub file: PathBuf,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Start the VM after applying the definition.
    #[arg(long)]
    pub start: bool,

    /// Wait until the started VM shuts down.
    #[arg(long)]
    pub wait_shutdown: bool,

    /// Undefine the VM after --wait-shutdown completes.
    #[arg(long)]
    pub rm_after_shutdown: bool,

    /// Maximum seconds to wait for guest shutdown (default: wait forever).
    #[arg(long, value_name = "SECS")]
    pub shutdown_timeout_secs: Option<u64>,

    /// Print the libvirt domain XML diff without applying it.
    #[arg(long)]
    pub dry_run: bool,

    /// When to color dry-run diffs.
    #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
    pub color: ColorMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Args)]
pub struct VmDumpArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Output YAML file. Omit to write to stdout.
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Print raw inactive libvirt domain XML instead of YAML.
    #[arg(long)]
    pub xml: bool,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct VmListArgs {
    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct VmNameArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct VmAutostartArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Enable autostart.
    #[arg(long, conflicts_with = "disable")]
    pub enable: bool,

    /// Disable autostart.
    #[arg(long, conflicts_with = "enable")]
    pub disable: bool,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct VmSavedStateArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Remove the managed save image.
    #[arg(long)]
    pub remove: bool,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct VmDiskResizeArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Stable qtr disk ID or target device such as vda.
    pub disk: String,

    /// New absolute capacity, for example 64GiB or 68719476736.
    pub size: String,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,
}

#[derive(Debug, Args)]
pub struct VmStartArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Wait until the guest shuts down.
    #[arg(long)]
    pub wait_shutdown: bool,

    /// Undefine the VM after --wait-shutdown completes.
    #[arg(long)]
    pub rm_after_shutdown: bool,

    /// Maximum seconds to wait for guest shutdown (default: wait forever).
    #[arg(long, value_name = "SECS")]
    pub shutdown_timeout_secs: Option<u64>,
}

#[derive(Debug, Args)]
pub struct VmStopArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Force stop the VM instead of graceful shutdown.
    #[arg(long)]
    pub force: bool,

    /// Wait until the guest becomes inactive.
    #[arg(long)]
    pub wait: bool,

    /// Maximum seconds to wait for guest shutdown (default: wait forever).
    #[arg(long, value_name = "SECS")]
    pub shutdown_timeout_secs: Option<u64>,
}

#[derive(Debug, Args)]
pub struct VmRemoveArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Force stop the VM before removing its definition.
    #[arg(long)]
    pub force_stop: bool,
}

#[derive(Debug, Args)]
pub struct VmExecArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Seconds to wait for QEMU Guest Agent and command completion.
    #[arg(long, default_value_t = 120)]
    pub timeout_secs: u64,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Local script file uploaded and executed inside the guest.
    #[arg(long, value_name = "FILE")]
    pub script: Option<PathBuf>,

    /// Write execution result as JSON instead of streaming stdout/stderr.
    #[arg(long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Command executed inside the guest; each argument is passed verbatim (use sh -c for shell features).
    #[arg(last = true)]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
pub struct VmCpArgs {
    /// Libvirt domain name.
    pub name: String,

    /// Source path. Prefix guest paths with guest:.
    pub source: String,

    /// Destination path. Prefix guest paths with guest:.
    pub dest: String,

    /// Seconds to wait for QEMU Guest Agent.
    #[arg(long, default_value_t = 120)]
    pub timeout_secs: u64,

    /// Libvirt connection URI.
    #[arg(long, default_value = "qemu:///system")]
    pub connect_uri: String,

    /// Create the destination parent directory before copying.
    #[arg(long)]
    pub parents: bool,
}

#[derive(
    Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum, utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum GraphicsMode {
    None,
    Vnc,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage(args: &str) -> Result<StorageCommand, clap::Error> {
        let cli = Cli::try_parse_from(
            ["qtr", "storage"]
                .into_iter()
                .chain(args.split_whitespace()),
        )?;
        let Command::Storage(args) = cli.command else {
            unreachable!()
        };
        Ok(args.command)
    }

    #[test]
    fn parses_pool_and_volume_sizes_in_mib() {
        assert!(matches!(
            storage("pool create lab disk.img --size 1G").unwrap(),
            StorageCommand::Pool(PoolCommand::Create { name, devices, size_mib: Some(1024), .. })
                if name == "lab" && devices == [std::path::Path::new("disk.img")]
        ));
        assert!(matches!(
            storage("pool create lab /dev/sdb").unwrap(),
            StorageCommand::Pool(PoolCommand::Create { size_mib: None, .. })
        ));
        for (size, expected) in [
            ("1M", 1),
            ("2MiB", 2),
            ("20G", 20480),
            ("3GiB", 3072),
            ("1T", 1048576),
            ("2TiB", 2097152),
        ] {
            assert!(matches!(
                storage(&format!("volume create lab/db --size {size}")).unwrap(),
                StorageCommand::Volume(VolumeCommand::Create { volume, size_mib, from: None })
                    if volume == "lab/db" && size_mib == expected
            ));
        }
    }

    #[test]
    fn parses_volume_image_and_requires_size() {
        for image in ["boot.raw", "images/boot.qcow2"] {
            let args = format!("volume create lab/os --from {image}");
            assert!(storage(&args).is_err());
            assert!(matches!(
                storage(&format!("{args} --size 20G")).unwrap(),
                StorageCommand::Volume(VolumeCommand::Create { size_mib: 20480, from: Some(path), .. })
                    if path == std::path::Path::new(image)
            ));
        }
    }

    #[test]
    fn rejects_invalid_storage_sizes() {
        assert!(storage("pool register lab disk.img --size 1G").is_err());
        assert!(storage("volume create lab/db").is_err());
        for size in [
            "0M",
            "-1G",
            "1.5T",
            "1",
            "1GB",
            "18446744073709551616M",
            "17592186044416T",
        ] {
            assert!(
                storage(&format!("volume create lab/db --size {size}")).is_err(),
                "{size}"
            );
        }
    }

    #[test]
    fn parses_managed_storage_alongside_iscsi() {
        for args in [
            "pool register lab disk.img",
            "pool list",
            "pool stop lab",
            "volume list lab",
            "snapshot create lab/db clean",
            "snapshot list lab/db",
            "snapshot rollback lab/db clean",
            "add iscsi --name san --address 10.0.0.1",
            "volumes san",
        ] {
            storage(args).unwrap();
        }
        assert!(storage("snapshot rollback lab/db").is_err());
    }
}
