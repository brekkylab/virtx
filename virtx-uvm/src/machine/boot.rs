//! The machine from inside the process that becomes it: what [`enter`](super::enter) builds.
//!
//! # The devices, and what each is for
//!
//! ```text
//! virtio-fs  /dev/root      the boot root, holding the init, the agent and the directories
//!                           the agent mounts over -- left for the overlay before any
//!                           command runs
//! virtio-blk /dev/vda       the root filesystem's disk, read-only -- the overlay's lower
//! virtio-blk /dev/vdb       the upper disk -- the overlay's upper layer
//! virtio-con hvc0           the guest's console, into libkrun's log, which goes to ctrlout
//!            virtx-ctrl     the control channel to the agent, passed on to and from the host
//!            virtx-io       the I/O channel to the agent, the host's own pipes
//! virtio-gpu                Vulkan, on a machine that asked for it and a build that has it
//! virtio-net eth0           the guest's network, on a machine with one, with published ports
//!                           or with its client's -- see `net`
//! virtio-fs  abin           virtx's own programs, read-only, at /abin -- when it was given some
//! virtio-fs  alib           what they run and load, read-only, at /alib -- when there is any
//! virtio-fs  mnt0, mnt1     one per share of a volume kept on this host, mounted by tag once
//!                           the overlay is the root
//! ```
//!
//! **Attach order is what fixes the two disk names**, and the guest is told which is which
//! by name: the lower goes on first and is `/dev/vda`, the upper layer second and
//! `/dev/vdb`. The constants below and the order [`boot`] adds them in are one statement made
//! in two places, which is why they are next to each other.
//!
//! # Volumes
//!
//! A [`MachineVolume`](super::MachineVolume) of a volume kept on this host is one share for the
//! volume's own files, and one more for each source in it, at its path under the volume's. They go
//! on after both disks, since a share takes no name from the order, and the agent mounts each by
//! its tag once the overlay is the root -- in the order given, so a store's lands over the
//! directory the volume's own share holds for it. A store is served from this process,
//! read-only.
//!
//! An anonymous one is no device: the agent mounts a directory of the upper disk, outside the
//! overlay, in its place in that order ([`wire::Mount::Disk`]). What is under it is on the
//! disk's ext4 itself, where an overlay can be mounted, which the overlay that is the root
//! refuses to be under.
//!
//! # The boot root
//!
//! The virtio-fs root is [`FsDevice::new_null`] -- a filesystem with nothing in it but what
//! the overlay puts there: the init binary, its config, the agent, and the empty directories
//! the agent mounts the two disks over. libkrun's init stays on it as PID 1, which is where it
//! tells the host how the machine ended; everything else leaves it for the overlay.
//!
//! # The agent
//!
//! What the init runs is not a command but `virtx-uvm-guest`, the agent, built into this
//! binary (see `build.rs`). The first thing it reads on its port is a
//! [`MachineInfo`](wire::MachineInfo), which this process writes there: it builds the root
//! that names -- the upper disk overlaid on the lower, the shares mounted, the network set up
//! -- steps into it, and runs the commands the host sends.
//!
//! # `/abin` and `/alib`
//!
//! [`MachineConfig::abin`], the programs a sandbox was made with, and the `alib/` directory beside
//! this executable, as `cargo xtask install` and a release put it there, each shared read-only
//! and mounted at [`ABIN_DIR`] and [`ALIB_DIR`]. `/abin` goes in front of the guest's `PATH`;
//! `/alib` is the libraries a GPU sandbox's programs load. A machine with no `abin`, or a host
//! with no `alib/`, boots without it rather than refusing to.
//! Both are mounted before the volumes. The guest refuses a volume over an existing mount.
//!
//! # The host
//!
//! Everything this process tells the host goes on `ctrlout`, a frame at a time ([`send`]):
//! libkrun's log -- the guest's console among it -- and whatever the agent says on the
//! [`PORT_NAME`] port, `Ready` with where the ports are published filled in. What the host
//! sends on `ctrlin` goes on to the agent, and `ctrlin` closing shuts the guest down and ends the
//! process. `ioin` and `ioout` are the [`IO_PORT_NAME`] port's own ends, which nothing here reads
//! or writes.

use std::convert::Infallible;
use std::fs::File;
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use krun::{
    BalloonDevice, BlockDevice, ConsoleDevice, DeviceManager as _, DiskFormat,
    FreePageReportingMode, FsDevice, FsOverlay, MmioDeviceManager, Payload, RngDevice, VmmBuilder,
};
use oci_spec::image::Config;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[cfg(feature = "gpu")]
use super::gpu;
use super::wire::{self, CtrlReq, CtrlResp, IO_PORT_NAME, PORT_NAME};
use super::wire::{GuestNetwork, MOUNT_TAG};
use super::{Error, MachineConfig, Result, STOP_TIMEOUT, SYNC_TIMEOUT, net, snapshot};
use crate::volume::{Remote, Served};

/// The tag the guest kernel mounts as `/`, which libkrun's default kernel cmdline names
/// with `rootfstype=virtiofs`.
const ROOT_TAG: &str = "/dev/root";

/// Where the two disks land in the guest, in the order [`boot`] attaches them.
const LOWER_DEVICE: &str = "/dev/vda";
const UPPER_DEVICE: &str = "/dev/vdb";

/// What each is, which the guest is told rather than left to probe.
const LOWER_FSTYPE: &str = "erofs";
const UPPER_FSTYPE: &str = "ext4";

/// The directories the init and the agent need on the boot root before they can mount
/// anything, since a filesystem with nothing in it has nowhere to mount over.
const ROOT_DIRS: [&str; 6] = ["dev", "proc", "sys", "newroot", "lower", "upper"];

/// What an anonymous volume is named by where a volume is, having no name of its own.
const ANONYMOUS: &str = "(anonymous)";

/// How long the guest may cache a volume's file's attributes: libkrun's default.
const VOLUME_ATTR_TIMEOUT_MS: u32 = 5000;

/// `S_IFDIR | 0755`, as [`FsOverlay::add_dir`] wants a mode.
const DIR_MODE: u32 = 0o040_755;

/// What a `PATH`-less image gets, which is what docker gives one.
const DEFAULT_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The agent, as `build.rs` built it for the guest.
const AGENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/virtx-uvm-guest"));

/// The agent's name on the boot root.
const AGENT_NAME: &str = "virtx-uvm-guest";

/// Where virtx's own programs are mounted in the guest, and the tag they are attached under.
const ABIN_DIR: &str = "/abin";
const ABIN_TAG: &str = "abin";
/// The same for what those programs run and load, and the directory beside this executable it
/// is shared from.
const ALIB_DIR: &str = "/alib";
const ALIB_TAG: &str = "alib";
const ALIB_HOST: &str = "alib";

/// The log target libkrun gives what the guest's console prints.
pub(super) const CONSOLE_TARGET: &str = "init_or_kernel";

/// What a machine's process is spawned with, as one argument: the machine, and its ends of
/// the control channel and the I/O channel.
#[derive(Serialize, Deserialize)]
pub(super) struct BootArgs {
    pub config: MachineConfig,
    #[serde(default)]
    pub reopening: bool,
    /// What names this host and the program it runs in its snapshots ([`snapshot::host`]).
    #[serde(default)]
    pub snapshot_host: Option<String>,
    pub ctrlin: u64,
    pub ctrlout: u64,
    pub ioin: u64,
    pub ioout: u64,
}

/// Whether a machine's memory, its RAM and its GPU's window, is backed with host pages before it
/// boots rather than as the guest first touches them: `VIRTX_PREFAULT_MEMORY=1`, off otherwise.
///
/// Only WHP heeds it. There each first touch is a fault the hypervisor resolves on its own,
/// and nested -- a Windows instance in a cloud, as a spot CI runner is -- one costs about 130µs:
/// the guest's struct pages alone, initialised before it reaches init, are 2s of a 3.8s
/// boot, where faulting all 4 GiB in at once is 1.2s, and the machine tests there take 59s
/// rather than 182. On a desktop the faults are cheap and the cost is all the other way:
/// every machine holds its whole RAM and GPU window on the host from the start, used or
/// not. So it is for a runner whose Windows is itself a virtual machine to turn on, and
/// nothing else.
fn prefault_memory() -> bool {
    std::env::var_os("VIRTX_PREFAULT_MEMORY").is_some_and(|v| v == "1")
}

/// How often the agent is [pinged](CtrlReq::Ping) once it is up.
const PING_EVERY: Duration = Duration::from_secs(5);

/// How often the machine checks the guest's silence or shutdown deadline.
pub(super) const CHECK_EVERY: Duration = Duration::from_secs(1);

/// How long past its second the silence check may wake before this process is taken to have
/// been paused meanwhile ([`Machine::pause`](super::Machine::pause)) rather than slow. It cannot
/// tell a pause from a stall of the process as long, as on a host loaded enough to leave it
/// unscheduled: a stall is forgiven as a pause is, the silence started anew.
const PAUSED_PAST: Duration = Duration::from_secs(3);

/// How long the agent may say nothing, pings unanswered, before its guest is taken to have
/// stopped and the machine is ended: `VIRTX_GUEST_SILENCE`, in seconds, `0` for never, or a
/// minute, and no less than two pings apart. A guest that halts, as `halt -f` does or a
/// power-off without ACPI, leaves its vCPUs idle and its process running, and nothing else ends
/// it. A busy guest answers within moments; a minute is as long as the host waits on a guest's
/// files ([`IO_TIMEOUT`](super::IO_TIMEOUT)).
fn guest_silence() -> Duration {
    match std::env::var("VIRTX_GUEST_SILENCE").map(|seconds| seconds.parse::<u64>()) {
        // No time elapsed is past it.
        Ok(Ok(0)) => Duration::MAX,
        Ok(Ok(seconds)) => Duration::from_secs(seconds).max(2 * PING_EVERY),
        _ => Duration::from_secs(60),
    }
}

/// Exit codes the host can read even when nothing is reading `ctrlout`.
pub(super) const SYNC_FAILED: i32 = 124;
pub(super) const REBOOT_FAILED: i32 = 125;

/// The deadline the machine watches. During shutdown the agent is inside sync or
/// reboot and cannot answer pings. A copy's Sync may still be in flight.
enum Guest {
    Running(Option<Instant>),
    Syncing(Instant),
    Rebooting(Instant),
}

impl Guest {
    fn heard(&mut self, message: &CtrlResp, now: Instant) {
        match self {
            Self::Running(last) => *last = Some(now),
            Self::Syncing(_) if matches!(message, CtrlResp::ShutdownSynced) => {
                *self = Self::Rebooting(now);
            }
            _ => {}
        }
    }

    fn expired(&self, now: Instant, silence: Duration) -> Option<i32> {
        match self {
            Self::Running(Some(last)) if now.duration_since(*last) > silence => Some(1),
            Self::Syncing(start) if now.duration_since(*start) >= SYNC_TIMEOUT => Some(SYNC_FAILED),
            Self::Rebooting(start) if now.duration_since(*start) >= STOP_TIMEOUT => {
                Some(REBOOT_FAILED)
            }
            _ => None,
        }
    }
}

/// `ctrlout`, once this process [holds](hold) it.
static CTRLOUT: OnceLock<Mutex<File>> = OnceLock::new();

/// Build `machine`, running the agent, and become it: load the guest kernel, lay the init over
/// an empty root, attach the devices, pass `ctrlin` on to the agent and the agent on to
/// `ctrlout`, give it `io`, `ioin` and `ioout`, as its I/O port, and run.
///
/// **This does not return.** The VMM exits this process with the guest's own status, so what
/// comes back is a machine that could not be built or started.
///
/// On macOS the calling binary needs the `com.apple.security.hypervisor` entitlement.
pub(super) fn boot(
    machine: MachineConfig,
    snapshot_host: Option<String>,
    reopening: bool,
    ctrlin: File,
    io: (File, File),
) -> Result<Infallible> {
    // Hold this in the child through shutdown, even if the server is gone.
    let _disk = if machine.sandbox_disk.is_some() {
        let disk = crate::lock::machine(&machine.upper)
            .map_err(|e| Error::io("locking the upper disk", e))?;
        // A child scheduled after its server died must not start using the disk.
        send(&CtrlResp::Pong).map_err(|e| Error::io("contacting the server", e))?;
        Some(disk)
    } else {
        None
    };
    let abin = machine.abin.clone();
    #[cfg(windows)]
    if let Some(dir) = &abin {
        executable(dir, true);
    }
    let alib = beside(ALIB_HOST);
    let env = env(&machine.config, abin.is_some());
    let mut info = wire::MachineInfo {
        lower_device: LOWER_DEVICE.to_owned(),
        lower_fstype: LOWER_FSTYPE.to_owned(),
        upper_device: UPPER_DEVICE.to_owned(),
        upper_fstype: UPPER_FSTYPE.to_owned(),
        mounts: Vec::new(),
        reopening,
        legacy_mount_paths: machine.legacy_mount_paths && reopening,
        network: (machine.spec.network
            || !machine.ports.is_empty()
            || machine.client_ports.is_some())
        .then(|| GuestNetwork::new(machine.spec.network)),
        workdir: workdir(&machine.config),
        seed: host_seed(),
        // Read as the info is sent.
        now: None,
    };

    // The virtio-fs devices the guest is shown, which the agent mounts by their tags in this
    // order: each volume's files and the stores under them, with each volume held, and each
    // anonymous volume in its place among them. Refused where one could not be shown where it
    // was asked.
    let mut shares = Vec::new();
    for (dir, at, tag) in [(&abin, ABIN_DIR, ABIN_TAG), (&alib, ALIB_DIR, ALIB_TAG)] {
        let Some(dir) = dir else { continue };
        info.mounts.push(wire::Mount::Share {
            volume: None,
            tag: tag.to_owned(),
            at: at.to_owned(),
        });
        shares.push(
            FsDevice::new_read_only(tag, dir)
                .map_err(|e| Error::vmm(format!("sharing {at}"), e))?,
        );
    }
    let mut holds = Vec::with_capacity(machine.volumes.len());
    for (i, asked) in machine.volumes.iter().enumerate() {
        let volume = match &asked.path {
            Some(path) => Some(crate::Volume::open(path)?),
            None => None,
        };
        let refused = |why| {
            let name = volume.as_ref().map_or(ANONYMOUS, |volume| volume.name());
            Err(Error::MountPoint {
                volume: name.to_owned(),
                at: asked.at.clone(),
                why,
            })
        };
        // The guest is given the spelling checked, not the one asked.
        let at = match crate::mount_point(&asked.at) {
            Ok(at) => at,
            Err(why) => return refused(why),
        };
        if machine.volumes[..i]
            .iter()
            .any(|other| crate::mount_point(&other.at).is_ok_and(|other| other == at))
        {
            return refused("another volume is mounted there");
        }
        let Some(volume) = volume else {
            if asked.read_only {
                return refused("an anonymous volume is not read-only");
            }
            info.mounts.push(wire::Mount::Disk {
                volume: i,
                dir: format!("{:x}", Sha256::digest(&at)),
                at,
            });
            continue;
        };

        holds.push(volume.hold()?);
        #[cfg(windows)]
        volume.carry_over_attributes()?;
        let tag = format!("{MOUNT_TAG}{}", shares.len());
        let files = volume.files();
        let shared = format!("volume {} at {at}", volume.name());
        info.mounts.push(wire::Mount::Share {
            volume: Some(i),
            tag: tag.clone(),
            at: at.clone(),
        });
        // Read-only at the device, which is the whole of what `read_only` promises.
        let mut share = match asked.read_only {
            true => FsDevice::new_read_only(&tag, &files),
            false => FsDevice::new(&tag, &files),
        }
        .map_err(|e| Error::vmm(format!("sharing {shared}"), e))?;
        // A PUT through the volume replaces the file by rename outside the guest.
        // Look the name up on every open. On Linux this also lets the host drop
        // the descriptor as soon as the guest is done with the file.
        share
            .set_cache_timeouts(0, VOLUME_ATTR_TIMEOUT_MS)
            .map_err(|e| Error::vmm(format!("sharing {shared}"), e))?;
        shares.push(share);
        for mount in volume.sources() {
            let served =
                Served::new(Arc::new(Remote::new(&mount.source)?)).map_err(|e| Error::Io {
                    context: format!("serving the mount at {} in {}", mount.path, volume.name()),
                    source: e,
                })?;
            let tag = format!("{MOUNT_TAG}{}", shares.len());
            info.mounts.push(wire::Mount::Share {
                volume: Some(i),
                tag: tag.clone(),
                at: mount.mount_at(&at),
            });
            shares.push(
                FsDevice::new_external(&tag, Arc::new(served))
                    .map_err(|e| Error::vmm(format!("serving {tag}"), e))?,
            );
        }
    }

    // What PID 1 does once the guest is up: run the agent from the boot root, in the image's
    // environment, and end the machine when it does. The init binary and this config are
    // injected into the root through the overlay below, and `apply` is what appends
    // `init=/init.krun` to the kernel cmdline.
    let mut init = krun_init::Config::builder();
    init.arg(&format!("/{AGENT_NAME}"))
        .env_vars(&env.iter().map(String::as_str).collect::<Vec<_>>());

    // Leaked, because the root borrows it for as long as the machine runs, which is the rest
    // of the process.
    let init: &'static krun_init::Config = Box::leak(Box::new(init.build()));

    let published = published(&machine.ports)?;
    let addresses: Vec<_> = published
        .iter()
        .map(|(port, listener)| Ok((*port, listener.local_addr()?)))
        .collect::<io::Result<_>>()
        .map_err(|e| Error::io("reading where the published ports are", e))?;

    // The guest kernel, which libkrun `dlopen`s rather than links.
    let mut payload =
        Payload::load_krunfw().map_err(|e| Error::vmm("loading the guest kernel", e))?;
    // No bounce buffer. A guest whose RAM reaches past 4 GiB -- the default 4 GiB does, over
    // the MMIO hole -- sets aside 64 MiB for swiotlb and zeroes it while it boots, and no
    // device here bounces through it: none offers `VIRTIO_F_ACCESS_PLATFORM`, so virtio
    // reaches guest memory directly, and nothing is passed through. Each page the guest first
    // touches is a fault its hypervisor resolves: 13 ms of a boot under nested KVM, and under
    // WHP, nested, 2.1s of 6.4.
    payload.append_cmdline("swiotlb=noforce");

    let mut overlay = FsOverlay::new();
    for dir in ROOT_DIRS {
        overlay
            .add_dir(dir.as_bytes(), DIR_MODE)
            .map_err(|e| Error::vmm(format!("making /{dir} on the boot root"), e))?;
    }
    overlay
        .add_file(AGENT_NAME.as_bytes(), AGENT, 0o755, false)
        .map_err(|e| Error::vmm("putting the agent on the boot root", e))?;
    init.apply(&mut overlay, &mut payload)
        .map_err(Error::Init)?;
    // Under nested virtualization -- a cloud instance -- each check the guest kernel makes of
    // its clock, and each PCI slot it probes, is a trip to the outer hypervisor: some 70 ms of
    // a boot there. Its clock is its hypervisor's, which libkrun has it prefer by not saying the
    // TSC is invariant, so a check of the TSC guards nothing; and a machine without a GPU has
    // no PCI device, its devices being virtio-mmio's. x86_64's own: elsewhere the kernel would
    // not know them, and would pass them to the init as its environment.
    #[cfg(target_arch = "x86_64")]
    {
        payload.append_cmdline("tsc=reliable no_timer_check");
        if !machine.spec.gpu {
            payload.append_cmdline("pci=off");
        }
    }
    // A vCPU with nothing to do polls for up to 25 us before it halts, where its last halt was no
    // longer than that: two processes that wait on each other, as a pipe's two ends do, then go
    // on without the halt and the interrupt between vCPUs that each turn takes of the hypervisor.
    // The driver is KVM's guests' alone, and loads by itself only where the host says a vCPU has
    // a CPU to itself. No longer than 25 us, since the host's CPU is polled away from the
    // machines beside this one.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    payload.append_cmdline(
        "cpuidle_haltpoll.force=1 haltpoll.guest_halt_poll_ns=25000 \
         haltpoll.guest_halt_poll_grow_start=10000",
    );

    let mut boot_root =
        FsDevice::new_null(ROOT_TAG).map_err(|e| Error::vmm("making the boot root", e))?;
    boot_root.set_overlay(overlay);

    // The guest's console goes to libkrun's log, and the agent's port to two pipes: one the
    // host's messages are written into for the agent to read, one it writes into for this
    // process to pass on. The I/O port goes to the host's own two. Their port ends leaked,
    // because the console borrows them for the rest of the process.
    let (to_guest, for_guest) = io::pipe().map_err(|e| Error::io("making the agent's input", e))?;
    let (mut from_guest, of_guest) =
        io::pipe().map_err(|e| Error::io("making the agent's output", e))?;
    let to_guest: &'static io::PipeReader = Box::leak(Box::new(to_guest));
    let of_guest: &'static io::PipeWriter = Box::leak(Box::new(of_guest));
    let (ioin, ioout): (&'static File, &'static File) =
        (Box::leak(Box::new(io.0)), Box::leak(Box::new(io.1)));
    #[cfg(unix)]
    let (to_guest, of_guest, ioin, ioout) = {
        use std::os::fd::AsFd;
        (
            to_guest.as_fd(),
            of_guest.as_fd(),
            ioin.as_fd(),
            ioout.as_fd(),
        )
    };
    #[cfg(windows)]
    let (to_guest, of_guest, ioin, ioout) = {
        use std::os::windows::io::AsHandle;
        (
            to_guest.as_handle(),
            of_guest.as_handle(),
            ioin.as_handle(),
            ioout.as_handle(),
        )
    };
    let mut console = ConsoleDevice::builder();
    console
        .add_default_console(None, None, None)
        .map_err(|e| Error::vmm("making the guest console", e))?;
    console
        .add_inout_port(PORT_NAME, Some(to_guest), Some(of_guest), None)
        .map_err(|e| Error::vmm("wiring the agent's port", e))?;
    console
        .add_inout_port(IO_PORT_NAME, Some(ioin), Some(ioout), None)
        .map_err(|e| Error::vmm("wiring the agent's I/O port", e))?;

    // Read-only at the device and not merely in the guest's mount flags: what is behind
    // it is the layer files, shared with every other root filesystem over them.
    let mut lower = BlockDevice::new("vda", &machine.rootfs, DiskFormat::Vmdk)
        .map_err(|e| Error::vmm("attaching the root's image", e))?;
    lower.set_read_only(true);

    // A sandbox's disk as the embedder's disks open it ([`crate::disks`]): read and written
    // through what they make of it, if anything, rather than as the file is.
    let opened = match &machine.sandbox_disk {
        Some(disk) => crate::disks::disks()
            .open(&machine.upper, disk.source.as_deref())
            .map_err(|e| Error::io("opening the upper disk", e))?,
        None => None,
    };
    let upper_device = match &opened {
        Some(disk) => {
            BlockDevice::with_storage("vdb", &machine.upper, DiskFormat::Raw, disk.storage())
        }
        None => BlockDevice::new("vdb", &machine.upper, DiskFormat::Raw),
    }
    .map_err(|e| Error::vmm("attaching the upper disk", e))?;
    // Told its machine has booted, as its agent says it is ready.
    let booting = opened.clone();
    if let Some(disk) = opened {
        std::thread::spawn(move || disk.background());
    }

    let mut devices = MmioDeviceManager::new();
    devices.add(boot_root);
    devices.add(
        console
            .build()
            .map_err(|e| Error::vmm("building the guest console", e))?,
    );
    devices.add(RngDevice::new().map_err(|e| Error::vmm("attaching an entropy source", e))?);
    let mut balloon = BalloonDevice::new().map_err(|e| Error::vmm("attaching a balloon", e))?;
    // macOS gives back reported pages only by replacing them; elsewhere this does nothing.
    balloon.set_free_page_reporting_mode(FreePageReportingMode::Replace);
    devices.add(balloon);

    #[cfg(feature = "gpu")]
    if machine.spec.gpu {
        devices.add(gpu::device(machine.spec.gpu_memory_mib)?);
    }

    if crate::outward::undecided(
        machine.spec.network,
        machine.spec.outward.as_ref(),
        crate::outward::outward().is_some(),
    ) {
        return Err(Error::io(
            "deciding the machine's flows",
            io::Error::other(
                "it was given something for an Outward, and none is set in its process",
            ),
        ));
    }
    // The whole of what having neither is: no device -- see `net`.
    if info.network.is_some() {
        devices.add(net::device(
            machine.spec.network,
            machine.spec.outward.clone().unwrap_or_default(),
            machine.spec.egress_policy.clone(),
            published,
            machine.client_ports.clone(),
        )?);
    }

    // In this order, and the order is the whole of what names them -- see the module
    // doc.
    devices.add(lower);
    devices.add(upper_device);

    for share in shares {
        devices.add(share);
    }

    let mut vmm = VmmBuilder::new();
    vmm.vcpus(machine.spec.vcpus)
        .map_err(|e| Error::vmm(format!("{} vCPUs", machine.spec.vcpus), e))?
        .ram_mib(machine.spec.ram_mib)
        .map_err(|e| Error::vmm(format!("{} MiB of memory", machine.spec.ram_mib), e))?;
    // A guest that powers off ends the machine: on x86_64 through the sleep register ACPI
    // names, without which it halts and is ended only once it has been silent; aarch64 through
    // PSCI. The Windows guest kernel has no ACPI.
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    vmm.acpi(true)
        .map_err(|e| Error::vmm("describing the machine in ACPI", e))?;
    // A machine snapshotted as its agent waits, or restored from such a snapshot: one snapshot
    // per shape beside the sandboxes' disks, which the first machine of it takes as it boots on
    // and every later one is restored from, but for a shape whose restores do not come up.
    // `VIRTX_SNAPSHOT_SAVE` and `VIRTX_SNAPSHOT_RESTORE` name one directory to take or to
    // restore from instead.
    let (mut save, mut restore) = (
        std::env::var_os("VIRTX_SNAPSHOT_SAVE").map(std::path::PathBuf::from),
        std::env::var_os("VIRTX_SNAPSHOT_RESTORE").map(std::path::PathBuf::from),
    );
    // The shape's own snapshot, where this machine takes it or is restored from it.
    let mut shared = None;
    if save.is_none()
        && restore.is_none()
        && let Some(dir) = snapshot::shape(&machine, &info, &env, snapshot_host.as_deref())
    {
        (save, restore) = snapshot::use_of(&dir);
        if save.is_some() || restore.is_some() {
            shared = Some(dir);
        }
    }
    let save_and_boot = shared.is_some() && save.is_some();
    let restored = shared.clone().filter(|_| restore.is_some());
    // Read only where a snapshot is taken, on x86_64 Linux.
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = save_and_boot;
    vmm.payload(payload)
        .devices(devices)
        .prefault_memory(prefault_memory());
    if machine.spec.network {
        vmm.on_exit(told_on_stop);
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(dir) = &restore {
        if restored.is_some() {
            snapshot::restoring(dir);
            log::warn!(target: super::machine::RESTORING_TARGET, "{}", dir.display());
        }
        vmm.restore(dir);
    }
    let vmm = vmm
        .build()
        .map_err(|e| Error::vmm("building the machine", e))?;
    let handle = vmm
        .handle()
        .map_err(|e| Error::vmm("a handle on the machine", e))?;

    // The root for the agent to build, then the host's messages on to it, and the agent's back -- `Ready` with where the ports
    // are published, which only this side knows. A host that has closed `ctrlin`, or written
    // something unreadable into it, is gone and will hear nothing more: the guest is shut down
    // just as it is on an explicit shutdown. An agent that has
    // stopped, or said something unreadable, takes no more commands, and the machine ends so
    // the host sees it has.
    //
    // Once the agent is up it is pinged, and a guest it has said nothing from for
    // `guest_silence` -- halted, or too stuck to answer -- is ended, as one that powered off; a
    // restored one from its restore, its agent up already, so a restore that never answers ends
    // and the machine is booted in full instead. The check writes nothing: a guest that reads
    // nothing can leave a write waiting.
    let mut ctrlin = ctrlin;
    let for_guest = Arc::new(Mutex::new(for_guest));
    let guest = Arc::new(Mutex::new(Guest::Running(
        restore.is_some().then(Instant::now),
    )));
    // The info goes to a restored agent at once, which waits already, and to any other once it
    // says it waits: the clock in it is the host's as the agent takes it.
    std::thread::spawn({
        let for_guest = Arc::clone(&for_guest);
        let guest = Arc::clone(&guest);
        let restoring = restore.is_some();
        let info = info.clone();
        move || {
            if restoring {
                let _ = wire::send(&mut *for_guest.lock().unwrap(), &now(info));
            }
            while let Ok(Some(message)) = wire::recv::<CtrlReq>(&mut ctrlin) {
                if matches!(message, CtrlReq::Shutdown) {
                    break;
                }
                let _ = wire::send(&mut *for_guest.lock().unwrap(), &message);
            }
            *guest.lock().unwrap() = Guest::Syncing(Instant::now());
            let _ = wire::send(&mut *for_guest.lock().unwrap(), &CtrlReq::Shutdown);
        }
    });
    std::thread::spawn({
        let guest = Arc::clone(&guest);
        let for_info = Arc::clone(&for_guest);
        let info_after = info.clone();
        let rootfs = machine.rootfs.clone();
        let snapshots = machine.snapshots.clone();
        // Measured from the guest's coming up, its vCPUs' threads there to be found, and once;
        // what the agent says of the guest's memory kept here for it.
        let mut sampling = machine
            .samples
            .map(|window| (window, Arc::clone(&for_guest)));
        let said = Arc::new(Mutex::new(crate::usage::Said::new(
            u64::from(machine.spec.ram_mib) << 20,
        )));
        move || {
            // Read only where a snapshot is taken, on x86_64 Linux.
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            let _ = (&rootfs, &restored, &snapshots, &snapshot_host);
            while let Ok(Some(message)) = wire::recv::<CtrlResp>(&mut from_guest) {
                if let CtrlResp::Waiting = message {
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    let mut taken = false;
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    if let Some(dir) = &save {
                        let started = Instant::now();
                        if !save_and_boot {
                            match handle.snapshot(dir) {
                                Ok(()) => log::warn!("snapshot written in {:?}", started.elapsed()),
                                Err(e) => log::error!("snapshot: {e}"),
                            }
                            std::process::exit(0);
                        }
                        let aside = snapshot::taking(dir);
                        match handle.snapshot(&aside) {
                            Ok(()) => {
                                use std::os::unix::ffi::OsStrExt;
                                let named = std::fs::write(
                                    aside.join("rootfs"),
                                    rootfs.as_os_str().as_bytes(),
                                );
                                if named.is_err() || std::fs::rename(&aside, dir).is_err() {
                                    let _ = std::fs::remove_dir_all(&aside);
                                }
                                let _ = std::fs::remove_file(dir.join(snapshot::TAKEN_BY));
                                taken = true;
                            }
                            Err(e) => {
                                log::error!("snapshot: {e}");
                                let _ = std::fs::remove_dir_all(&aside);
                            }
                        }
                        let _ = handle.resume();
                    }
                    let _ = &handle;
                    let _ = wire::send(&mut *for_info.lock().unwrap(), &now(info_after.clone()));
                    // Out of the way of what the agent says next: a snapshot taken is what the
                    // home's snapshots grow by.
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    if taken && let Some(snapshots) = snapshots.clone() {
                        let host = snapshot_host.clone();
                        std::thread::spawn(move || snapshot::sweep(&snapshots, host.as_deref()));
                    }
                    continue;
                }
                // The guest's memory is said from a thread of the agent's own, which shows
                // nothing of whether the agent answers.
                if !matches!(message, CtrlResp::Memory { .. }) {
                    guest.lock().unwrap().heard(&message, Instant::now());
                }
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if let Some(dir) = &restored {
                    snapshot::observe_restore(dir, &message);
                }
                let _ = match message {
                    CtrlResp::Ready(_) => {
                        if let Some(disk) = &booting {
                            disk.booted();
                        }
                        if let Some((window, for_samples)) = sampling.take() {
                            let ask = move || {
                                let _ =
                                    wire::send(&mut *for_samples.lock().unwrap(), &CtrlReq::Memory);
                            };
                            let said = Arc::clone(&said);
                            crate::usage::start(
                                Duration::from_millis(window),
                                ask,
                                said,
                                |sample| {
                                    let _ = send(&CtrlResp::Sampled(sample));
                                },
                            );
                        }
                        send(&CtrlResp::Ready(addresses.clone()))
                    }
                    CtrlResp::ShutdownSynced | CtrlResp::Pong => Ok(()),
                    CtrlResp::Memory { total, used } => {
                        said.lock().unwrap().said(Instant::now(), total, used);
                        Ok(())
                    }
                    // This process's to say: the guest's goes no further.
                    CtrlResp::Sampled(_) => Ok(()),
                    message => send(&message),
                };
            }
            std::process::exit(1);
        }
    });
    std::thread::spawn({
        let guest = Arc::clone(&guest);
        move || {
            loop {
                std::thread::sleep(PING_EVERY);
                if matches!(*guest.lock().unwrap(), Guest::Running(Some(_))) {
                    let _ = wire::send(&mut *for_guest.lock().unwrap(), &CtrlReq::Ping);
                }
            }
        }
    });
    // A machine paused whole -- this process stopped, as the host does while it copies its
    // disk -- is not a silent guest: this thread stopped with it, and wakes well past its second,
    // which starts the silence anew.
    let silence = guest_silence();
    std::thread::spawn(move || {
        let mut checked = Instant::now();
        loop {
            std::thread::sleep(CHECK_EVERY);
            let now = Instant::now();
            let mut guest = guest.lock().unwrap();
            if now.duration_since(checked) > PAUSED_PAST
                && let Guest::Running(Some(last)) = &mut *guest
            {
                *last = now;
            }
            if let Some(code) = guest.expired(now, silence) {
                if matches!(*guest, Guest::Running(_)) {
                    log::error!("the guest has answered nothing for {silence:?}: it is ended");
                }
                std::process::exit(code);
            }
            checked = now;
        }
    });

    // Held for as long as the machine runs -- which is the rest of the process, whose end is
    // what lets them go.
    let _held = holds;
    match vmm.run_and_exit() {
        Ok(never) => match never {},
        Err(e) => Err(Error::vmm("starting the machine", e)),
    }
}

/// `info` with the host's wall clock now.
fn now(mut info: wire::MachineInfo) -> wire::MachineInfo {
    info.now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|since| (since.as_secs() as i64, since.subsec_nanos()));
    info
}

/// 64 bytes of the host's randomness, or none where it has none to read.
fn host_seed() -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut seed = vec![0; 64];
        if File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut seed))
            .is_ok()
        {
            return seed;
        }
    }
    Vec::new()
}

/// Take the ends the host left this process: from here on everything it says goes to
/// `ctrlout`, libkrun's log among it. Answers `ctrlin`, for [`boot`] to pass on to the agent.
///
/// # Safety
///
/// `ctrlin` and `ctrlout` are ends the host left open for this process, which nothing else in it
/// holds.
pub(super) unsafe fn hold(ctrlin: u64, ctrlout: u64) -> File {
    // SAFETY: the caller's.
    let (ctrlin, ctrlout) = unsafe { (from_raw(ctrlin), from_raw(ctrlout)) };
    let _ = CTRLOUT.set(Mutex::new(ctrlout));
    if log::set_logger(&Logger).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    ctrlin
}

/// How many of what the embedder's code told may wait to be written to the host.
const TOLD_WAITING: usize = 1024;
/// How long a machine stopping waits for what it was told to be written to the host.
const TOLD_ON_STOP: Duration = Duration::from_millis(500);

/// How many of what the embedder's code told are queued and not yet written to the host.
static TOLD_UNSENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Tell the host what the embedder's code in this process told it, from a thread of its own, so
/// the network's thread that told it never waits on the host reading: dropped while
/// [`TOLD_WAITING`] wait already, and lost where it is not a machine's process. What waits as
/// the machine stops is written first, for up to [`TOLD_ON_STOP`] ([`told_on_stop`]).
pub(crate) fn tell_host(message: serde_json::Value) {
    use std::sync::atomic::Ordering::SeqCst;
    static TOLD: OnceLock<Option<std::sync::mpsc::SyncSender<serde_json::Value>>> = OnceLock::new();
    let told = TOLD.get_or_init(|| {
        let (told, waiting) = std::sync::mpsc::sync_channel(TOLD_WAITING);
        std::thread::Builder::new()
            .name("told".into())
            .spawn(move || {
                for message in waiting {
                    let _ = send(&CtrlResp::Told(message));
                    TOLD_UNSENT.fetch_sub(1, SeqCst);
                }
            })
            .ok()
            .map(|_| told)
    });
    if let Some(told) = told {
        TOLD_UNSENT.fetch_add(1, SeqCst);
        if told.try_send(message).is_err() {
            TOLD_UNSENT.fetch_sub(1, SeqCst);
        }
    }
}

/// Wait for what the embedder's code told to be written to the host as the machine stops, for up
/// to [`TOLD_ON_STOP`]: libkrun ends the process then, which would drop what the writer thread
/// has not written yet.
fn told_on_stop() {
    let deadline = Instant::now() + TOLD_ON_STOP;
    while TOLD_UNSENT.load(std::sync::atomic::Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Tell the host `message`.
pub(super) fn send(message: &CtrlResp) -> io::Result<()> {
    let ctrlout = CTRLOUT
        .get()
        .ok_or_else(|| io::Error::other("ctrlout is not held"))?;
    wire::send(&mut *ctrlout.lock().unwrap(), message)
}

/// A pipe end the host left this process, as it named it.
///
/// # Safety
///
/// `end` is an end the host left open for this process, which nothing else in it holds.
#[cfg(unix)]
pub(super) unsafe fn from_raw(end: u64) -> File {
    // SAFETY: the caller's.
    unsafe { std::os::fd::FromRawFd::from_raw_fd(end as i32) }
}

#[cfg(windows)]
pub(super) unsafe fn from_raw(end: u64) -> File {
    // SAFETY: the caller's.
    unsafe { std::os::windows::io::FromRawHandle::from_raw_handle(end as usize as _) }
}

/// The machine process's `log`, each record a [`Log`](CtrlResp::Log) on `ctrlout` as it is
/// made: in the thread that makes it, so what the console's last lines are is out before
/// libkrun ends the process.
///
/// Whatever logs through the `log` facade in this process comes here -- not libkrun alone:
/// libkrun's records, the guest's console among them (under [`CONSOLE_TARGET`]), and this
/// crate's own, such as why the machine could not be built.
struct Logger;

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let message = record.args().to_string();
        // A terminal ends its lines with `\r\n`, and libkrun takes off only the `\n`.
        let message = match record.target() {
            CONSOLE_TARGET => message.trim_end_matches('\r').to_string(),
            _ => message,
        };
        let _ = send(&CtrlResp::Log {
            level: record.level().to_string(),
            target: record.target().to_string(),
            message,
        });
    }

    fn flush(&self) {}
}
/// A listener on this host's loopback for each of `ports`, which connections to that guest port
/// are relayed from. Refused for `0`, which is no port, and for one given twice.
fn published(ports: &[u16]) -> Result<Vec<(u16, TcpListener)>> {
    let mut published = Vec::with_capacity(ports.len());
    for (i, &port) in ports.iter().enumerate() {
        let refused = |why| Err(Error::Port { port, why });
        if port == 0 {
            return refused("not a port");
        }
        if ports[..i].contains(&port) {
            return refused("given twice");
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| Error::Io {
            context: format!("publishing guest port {port}"),
            source: e,
        })?;
        published.push((port, listener));
    }
    Ok(published)
}

/// The directory `name` beside this executable, such as `alib/`, if there is one, with its
/// programs made executable in the guest.
fn beside(name: &str) -> Option<std::path::PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.join(name);
    if !dir.is_dir() {
        return None;
    }
    #[cfg(windows)]
    executable(&dir, false);
    Some(dir)
}

/// Mark each file in `dir` executable for the guest, and with `deep` each file under it: `/abin`'s
/// programs, and what they install beside themselves, which they run by path too, such as
/// `browser`'s Chromium. `alib/`'s directories hold libraries, which the guest's loader maps
/// whatever their mode, and many of them, so only its top level is marked.
///
/// libkrun's virtiofs on Windows answers `0644` for a regular file unless its WSL extended
/// attributes say otherwise -- and NTFS keeps no mode for an unpacked release to have brought.
/// Every boot, so a directory replaced since is marked again. A file it fails on is said and
/// skipped, as a host with no `alib/` is a machine without it.
#[cfg(windows)]
fn executable(dir: &std::path::Path, deep: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if deep && path.is_dir() {
            executable(&path, true);
        }
        if !path.is_file() {
            continue;
        }
        if let Err(e) = crate::lx::set_owner_and_mode(&path, 0, 0, 0o100_755) {
            log::warn!(
                "{} will not be executable in the guest: {e}",
                path.display()
            );
        }
    }
}

/// The directory the image's process starts in -- a machine's, and a build step's: its config's
/// `WorkingDir`, under the root where that is relative, or the root where the config names
/// none -- unset, or set empty, as images built by older tools leave it.
pub(crate) fn workdir(config: &Config) -> String {
    match config.working_dir().as_deref().unwrap_or_default() {
        "" => "/".to_owned(),
        dir if dir.starts_with('/') => dir.to_owned(),
        dir => format!("/{dir}"),
    }
}

/// The environment the guest runs in: the image's, with `PATH` and `HOME` added when it
/// sets neither, with the values docker uses, and [`ABIN_DIR`] in front of `PATH` when `abin`
/// says the machine has one.
///
/// In front rather than behind: `/abin` is what virtx undertakes to provide, and an image's own
/// `index` should not be what a caller reading `abin/skills/` ends up running.
fn env(config: &Config, abin: bool) -> Vec<String> {
    let mut env = config.env().clone().unwrap_or_default();
    let set = |env: &[String], name: &str| env.iter().any(|var| var.starts_with(name));
    if !set(&env, "PATH=") {
        env.push(DEFAULT_PATH.to_string());
    }
    if !set(&env, "HOME=") {
        env.push("HOME=/root".to_string());
    }
    if abin && let Some(path) = env.iter_mut().find(|var| var.starts_with("PATH=")) {
        *path = match &path["PATH=".len()..] {
            "" => format!("PATH={ABIN_DIR}"),
            rest => format!("PATH={ABIN_DIR}:{rest}"),
        };
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_shutdown_sync_starts_the_time_for_reboot() {
        let start = Instant::now();
        let mut guest = Guest::Syncing(start);
        guest.heard(&CtrlResp::Synced, start);
        let later = start + STOP_TIMEOUT + Duration::from_secs(1);
        assert_eq!(guest.expired(later, Duration::ZERO), None);
        assert_eq!(
            guest.expired(start + SYNC_TIMEOUT, Duration::ZERO),
            Some(SYNC_FAILED)
        );

        guest.heard(&CtrlResp::ShutdownSynced, later);
        guest.heard(&CtrlResp::Pong, later + Duration::from_secs(1));
        assert_eq!(guest.expired(later, Duration::ZERO), None);
        assert_eq!(
            guest.expired(later + STOP_TIMEOUT, Duration::ZERO),
            Some(REBOOT_FAILED)
        );
    }

    #[test]
    fn a_working_dir_the_image_left_empty_or_unset_is_the_root_and_a_relative_one_under_it() {
        let mut set = Config::default();
        set.set_working_dir(Some("/app".to_string()));
        assert_eq!(workdir(&set), "/app");
        let mut relative = Config::default();
        relative.set_working_dir(Some("app".to_string()));
        assert_eq!(workdir(&relative), "/app");
        let mut empty = Config::default();
        empty.set_working_dir(Some(String::new()));
        assert_eq!(workdir(&empty), "/");
        assert_eq!(workdir(&Config::default()), "/");
    }

    #[test]
    fn a_path_the_image_did_not_set_is_added_and_one_it_did_is_left_alone() {
        let mut stated = Config::default();
        stated.set_env(Some(vec!["PATH=/opt/bin".to_string()]));
        let stated = env(&stated, false);
        assert!(stated.contains(&"PATH=/opt/bin".to_string()), "{stated:?}");
        assert!(!stated.iter().any(|var| var == DEFAULT_PATH), "{stated:?}");

        let silent = env(&Config::default(), false);
        assert!(silent.iter().any(|var| var == DEFAULT_PATH), "{silent:?}");
        assert!(silent.contains(&"HOME=/root".to_string()), "{silent:?}");
    }

    #[test]
    fn abin_goes_in_front_of_the_path_only_when_the_machine_has_one() {
        let mut stated = Config::default();
        stated.set_env(Some(vec!["PATH=/opt/bin".to_string()]));
        assert!(env(&stated, true).contains(&"PATH=/abin:/opt/bin".to_string()));

        let silent = env(&Config::default(), true);
        let path = format!("PATH=/abin:{}", &DEFAULT_PATH["PATH=".len()..]);
        assert!(silent.contains(&path), "{silent:?}");
        assert_eq!(
            silent.iter().filter(|var| var.starts_with("PATH=")).count(),
            1
        );

        let mut empty = Config::default();
        empty.set_env(Some(vec!["PATH=".to_string()]));
        assert!(env(&empty, true).contains(&"PATH=/abin".to_string()));

        assert!(
            !env(&Config::default(), false)
                .iter()
                .any(|var| var.contains("/abin"))
        );
    }

    #[test]
    fn a_port_is_refused_where_it_cannot_be_published() {
        assert!(matches!(published(&[0]), Err(Error::Port { port: 0, .. })));
        assert!(matches!(
            published(&[80, 443, 80]),
            Err(Error::Port { port: 80, .. })
        ));
        let ports: Vec<_> = published(&[80, 443])
            .unwrap()
            .iter()
            .map(|(port, listener)| (*port, listener.local_addr().unwrap().ip()))
            .collect();
        assert_eq!(
            ports,
            [
                (80, Ipv4Addr::LOCALHOST.into()),
                (443, Ipv4Addr::LOCALHOST.into())
            ]
        );
    }
}
