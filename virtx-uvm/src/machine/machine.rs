use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::ffi::OsString;
use std::fmt::Display;
use std::fs::File;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use oci_spec::image::Config;
use serde::{Deserialize, Serialize};

use crate::fstree::FsTree;
use crate::machine::{
    Error, Result,
    boot::{self, BootArgs, CONSOLE_TARGET},
    wire::{self, CtrlReq, CtrlResp, IoReq, IoResp},
};

/// How many of the last lines the machine process logged a failure is told with.
const TAIL: usize = 50;

/// The log target [`enter`] tells the host why the machine could not be built under, as
/// [`Error::told`] has it.
const TOLD_TARGET: &str = "virtx_uvm::told";

/// The log target a machine's process says it is restored from its shape's snapshot under,
/// before it is built.
pub(super) const RESTORING_TARGET: &str = "virtx_uvm::restoring";

/// How long the guest has to write back its dirty pages at shutdown.
pub(super) const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the machine has to exit once the guest has synced.
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// The whole time allowed for a machine to flush its disk and stop.
pub(crate) const SHUTDOWN_TIMEOUT: Duration = SYNC_TIMEOUT
    .saturating_add(STOP_TIMEOUT)
    .saturating_add(boot::CHECK_EVERY);

/// How long [`Machine::io`] waits for the guest's answer, from when it is asked, before it
/// gives up on it.
pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(60);

/// What a machine is: the root filesystem it boots, the image's config it runs under, where
/// its writes go, and how big a machine runs them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MachineConfig {
    /// Its root filesystem's disk, as [`Store::insert_rootfs`](crate::ImageStore::insert_rootfs)
    /// answers it.
    pub rootfs: PathBuf,

    /// The image's runtime config: the environment and working directory the guest, and every
    /// command it runs, is given. Its entrypoint and command are not run.
    pub config: Config,

    /// The disk its writes go to, the overlay's upper layer: one `create_upper` made, which no
    /// other machine runs over while this one does.
    pub upper: PathBuf,

    /// How big it is, and where it may connect to.
    pub spec: MachineSpec,

    /// The volumes the guest sees, in the order they are mounted.
    #[serde(default)]
    pub volumes: Vec<MachineVolume>,

    /// A kept sandbox made before mount paths were checked. Only verified image aliases
    /// may be followed by its volume mounts.
    #[serde(default)]
    pub legacy_mount_paths: bool,

    /// The directory the guest sees at `/abin`, read-only: programs, and their `SKILL.md` under
    /// `skills/`. `None` is no `/abin`.
    #[serde(default)]
    pub abin: Option<PathBuf>,

    /// TCP ports in the guest the machine's process reaches, each on its loopback at a port
    /// of its choosing: the way in, which does not need a
    /// [`network`](MachineSpec::network).
    #[serde(default)]
    pub ports: Vec<u16>,

    /// TCP ports of its sandbox's client the guest reaches at its gateway: the way out to the
    /// client, which does not need a [`network`](MachineSpec::network) either.
    #[serde(default)]
    pub client_ports: Option<ClientRelay>,

    /// Whether [`upper`](Self::upper) is a sandbox's disk, opened in the machine's process
    /// through the embedder's [`Disks`](crate::disks::Disks). `None`, as a build's is: its file
    /// alone.
    #[serde(default)]
    pub sandbox_disk: Option<SandboxDisk>,

    /// Where machines of its shape keep the snapshot they are restored from, on x86_64 Linux: a
    /// home's `snapshots/`, as [`Sandbox`](crate::Sandbox) names it. `None` takes none, as a
    /// build's machine does.
    #[serde(default)]
    pub snapshots: Option<PathBuf>,

    /// The window, in milliseconds, over which its process measures what it uses once the guest
    /// is up, and tells the host ([`usage`](crate::usage)): a sandbox's machine's, booted
    /// where the server [`watch`](crate::usage::watch)es. `None`, as a build's machine has,
    /// measures nothing.
    #[serde(default)]
    pub samples: Option<u64>,
}

/// A sandbox's upper disk, as its machine is handed it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxDisk {
    /// What the machine fetches the disk's data from while it runs, as
    /// [`Disks::serve`](crate::disks::Disks::serve) answered: `None` for a disk all in its
    /// file.
    pub source: Option<PathBuf>,
}

/// Where a machine's connections to its client's ports go: a relay on this host's loopback,
/// which carries each on to the client that takes the port.
///
/// A connection to the relay opens with the [`greeting`](ClientRelay::greeting), and is
/// answered one byte before anything else: [`CLIENT_ACCEPTED`] once the client has reached
/// what the port is, anything else, or the end, for a refusal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRelay {
    /// Where on this host's loopback the relay listens.
    pub address: SocketAddr,
    /// The ports the guest may connect to, at `10.0.2.2`.
    pub ports: Vec<u16>,
    /// What tells the relay a connection is the machine's: 64 characters, handed to the
    /// machine's process in its environment rather than its arguments, which every user of
    /// this host may read.
    #[serde(skip)]
    pub key: String,
}

/// The byte the relay answers a connection it carries on with.
pub const CLIENT_ACCEPTED: u8 = 1;

/// How long a [`ClientRelay`]'s greeting is.
pub const CLIENT_GREETING: usize = 66;

/// The environment variable a machine's process is handed its relay's key in.
const CLIENT_KEY_ENV: &str = "VIRTX_CLIENT_RELAY_KEY";

impl ClientRelay {
    /// What a connection to `port` opens with: the key, then the port, big-endian.
    pub fn greeting(&self, port: u16) -> Vec<u8> {
        let mut greeting = Vec::with_capacity(CLIENT_GREETING);
        greeting.extend_from_slice(self.key.as_bytes());
        greeting.extend_from_slice(&port.to_be_bytes());
        greeting
    }
}

/// Make an empty upper disk at `path`, where nothing is yet, that may grow to `gib` GiB: a
/// ceiling and not an allocation, since the file is sparse. An ext4, since overlayfs takes
/// nothing else as an upper layer, formatted here rather than in the guest so that it works
/// over an image nobody prepared. One that fails to format is removed.
pub(crate) fn create_upper(path: &Path, gib: u32) -> Result<()> {
    let file =
        File::create_new(path).map_err(|e| Error::io(format!("creating {}", path.display()), e))?;
    if let Err(e) = FsTree::new().to_ext4(sparse(file), u64::from(gib) << 30) {
        let _ = std::fs::remove_file(path);
        return Err(e.into());
    }
    Ok(())
}

/// Grow the upper disk at `path`, which no machine runs over, to `gib` GiB, with what is on it
/// kept; one as large or larger is left. Its filesystem -- laid out by [`FsTree::to_ext4`] with
/// no room to grow in place, which a kernel will not grow either -- is written
/// again at the new size: at `part`, moved over it once whole and `before_move` has answered,
/// so a failure, `before_move`'s too, leaves it as it was. Only the mapped ranges of each
/// regular file are copied, leaving holes in the new disk.
pub(crate) fn grow_upper(
    path: &Path,
    part: &Path,
    gib: u32,
    before_move: impl FnOnce() -> io::Result<()>,
) -> Result<()> {
    let size = u64::from(gib) << 30;
    let read = |e: io::Error| Error::io(format!("reading {}", path.display()), e);
    if std::fs::metadata(path).map_err(read)?.len() >= size {
        return Ok(());
    }
    let tree = FsTree::from_upper(File::open(path).map_err(read)?)?;
    let _ = std::fs::remove_file(part);
    let grown = File::create_new(part)
        .map_err(|e| Error::io(format!("creating {}", part.display()), e))
        .and_then(move |file| Ok(tree.write_upper(sparse(file), size)?))
        .and_then(|()| {
            before_move().map_err(|e| Error::io(format!("growing {}", path.display()), e))
        })
        .and_then(|()| {
            std::fs::rename(part, path)
                .map_err(|e| Error::io(format!("moving {} into place", part.display()), e))
        });
    if grown.is_err() {
        let _ = std::fs::remove_file(part);
    }
    grown
}

/// `file`, new and about to be a disk, kept sparse by the host: its size a ceiling and not an
/// allocation.
///
/// Unix keeps every file so. NTFS keeps one so only once it is marked: unmarked, a write past
/// the end fills the gap with zeros first, which is seconds for each GiB, so formatting a 2 GiB
/// disk -- whose last group's bitmaps are at its end -- writes it whole. A volume that cannot
/// mark it (FAT) still takes the disk, at that cost.
fn sparse(file: File) -> File {
    mark_sparse(&file);
    file
}

pub(crate) fn mark_sparse(file: &File) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
        let mut returned = 0;
        // SAFETY: the handle is `file`'s, open for the call, and nothing goes in or out.
        unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            );
        }
    }
    #[cfg(not(windows))]
    let _ = file;
}

/// How big a machine is and where it may connect to, whatever it boots and runs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MachineSpec {
    pub vcpus: u8,

    pub ram_mib: u32,

    /// A virtio-gpu device carrying Vulkan, by way of venus. **Ignored unless the crate was
    /// built with the `gpu` feature**: a build that cannot serve Vulkan runs the machine
    /// without it rather than refusing to start. The image has to carry the guest half.
    pub gpu: bool,

    /// How much memory the guest's GPU may hold, in mebibytes. `None` is libkrun's 8 GiB.
    /// Ignored without [`gpu`](MachineSpec::gpu).
    pub gpu_memory_mib: Option<u32>,

    /// Whether the guest's own connections go anywhere: on, to the addresses the internet
    /// routes, and never to this host's loopback, its private and link-local ranges or cloud
    /// metadata at `169.254.169.254`; off, nowhere, and no names resolve. A guest reaches its
    /// own published ports either way.
    #[serde(default)]
    pub network: bool,

    /// What the embedder's [`Outward`](crate::outward::Outward) is given in this machine's
    /// process, with a [`network`](MachineSpec::network).
    #[serde(default)]
    pub outward: Option<serde_json::Value>,

    /// Which flows to the internet its guest may open, enforced at this machine's gateway (its
    /// resolver and its egress). `None` leaves a [`network`](MachineSpec::network) unfiltered;
    /// a policy makes it default-deny. Ignored without a network.
    #[serde(default)]
    pub egress_policy: Option<virtx_core::EgressPolicy>,
}

/// A volume shown in the guest: one kept on this host, pointed at rather than carried, so its
/// mounts' credentials stay in its `mounts.json` and out of the config; or an anonymous one,
/// kept on the machine's upper disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineVolume {
    /// Its own directory, as [`Volume::path`](crate::Volume::path) answers it. `None` is an
    /// anonymous volume: a directory of the upper disk outside the overlay, named there by
    /// [`at`](Self::at), so each boot over the disk finds what the last left in it.
    pub path: Option<PathBuf>,

    /// Where it appears in the guest: absolute, and made there if it is not.
    pub at: String,

    /// Whether the host refuses the guest's writes to its files. Its stores take none either
    /// way. An anonymous volume, which nothing but the guest writes, is refused with it.
    pub read_only: bool,
}

/// A running machine: its process, and the control channel to it. Dropped, the process is
/// killed, and what the guest had not yet written to its disk is lost.
///
/// Shared between threads: one waits on [`recv`](Machine::recv) while others
/// [`exec`](Machine::exec), [`signal`](Machine::signal), [`kill`](Machine::kill) and ask of its
/// files with [`io`](Machine::io).
pub struct Machine {
    process: Mutex<Child>,
    ctrlin: Mutex<io::PipeWriter>,
    ctrlout: Mutex<io::PipeReader>,
    /// Where requests go to the thread that holds `ioin` and `ioout`, which asks them one at a
    /// time.
    io: mpsc::Sender<IoJob>,
    /// Where on this host's loopback each of its [`ports`](MachineConfig::ports) is reached.
    pub published: Vec<(u16, SocketAddr)>,
    /// What the embedder serves its disk with ([`Disks::serve`](crate::disks::Disks::serve)),
    /// held until its process has been killed and waited for.
    held: Option<crate::disks::Held>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let process = self.process.get_mut().unwrap();
        let _ = process.kill();
        let _ = process.wait();
        // Its network's link, left behind by a process that ended before libkrun connected.
        #[cfg(windows)]
        let _ = std::fs::remove_file(super::net::link_path(process.id()));
    }
}

impl Machine {
    /// This, holding `held` until it is dropped: once its process has ended.
    pub(crate) fn holding(mut self, held: Option<crate::disks::Held>) -> Machine {
        self.held = held;
        self
    }

    /// Boot `config` in a process of its own, and answer once the guest takes commands.
    ///
    /// The process is `cmd` -- a program and its arguments -- with the machine's boot args
    /// after them as its last argument. The program has to call [`enter`] first thing in its
    /// `main` when it is run so, and on macOS be signed with the
    /// `com.apple.security.hypervisor` entitlement.
    ///
    /// A machine restored from its shape's snapshot that does not come up is started once more
    /// without it: the snapshot's failure is its own, not the machine's.
    pub fn start(config: MachineConfig, cmd: &[OsString]) -> Result<Machine> {
        Self::boot(config, cmd, false)
    }

    /// A retry without a snapshot is still the same boot of the sandbox.
    pub(crate) fn boot(
        config: MachineConfig,
        cmd: &[OsString],
        reopening: bool,
    ) -> Result<Machine> {
        let booted = config.snapshots.is_some().then(|| MachineConfig {
            snapshots: None,
            ..config.clone()
        });
        let mut restoring = false;
        match (
            Machine::start_once(config, cmd, reopening, &mut restoring),
            booted,
        ) {
            (Err(e), Some(booted)) if restoring => {
                log::warn!("a machine restored from its shape's snapshot did not come up: {e}");
                Machine::start_once(booted, cmd, reopening, &mut restoring)
            }
            (started, _) => started,
        }
    }

    /// [`start`](Machine::start) once, saying in `restoring` whether the process said it was
    /// restored from its shape's snapshot.
    fn start_once(
        config: MachineConfig,
        cmd: &[OsString],
        reopening: bool,
        restoring: &mut bool,
    ) -> Result<Machine> {
        let Some((program, cmd)) = cmd.split_first() else {
            return Err(Error::NoCommand);
        };
        let (their_ctrlin, ctrlin) = io::pipe().map_err(|e| Error::io("making ctrlin", e))?;
        let (mut ctrlout, their_ctrlout) =
            io::pipe().map_err(|e| Error::io("making ctrlout", e))?;
        let (their_ioin, ioin) = io::pipe().map_err(|e| Error::io("making ioin", e))?;
        let (ioout, their_ioout) = io::pipe().map_err(|e| Error::io("making ioout", e))?;
        // Named here, once for every machine this process starts, rather than in each.
        let snapshot_host = config
            .snapshots
            .as_ref()
            .and_then(|_| super::snapshot::host(Path::new(program)));
        let args = BootArgs {
            config,
            reopening,
            snapshot_host,
            ctrlin: raw(&their_ctrlin),
            ctrlout: raw(&their_ctrlout),
            ioin: raw(&their_ioin),
            ioout: raw(&their_ioout),
        };
        let mut command = Command::new(program);
        command
            .args(cmd)
            .arg(serde_json::to_string(&args).expect("a machine's boot args serialize"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(relay) = &args.config.client_ports {
            command.env(CLIENT_KEY_ENV, &relay.key);
        }
        inherit(
            &mut command,
            [args.ctrlin, args.ctrlout, args.ioin, args.ioout],
        )
        .map_err(|e| Error::io("handing the machine its channels", e))?;
        // A process group of its own, which is not sent what its starter's group is -- on Unix
        // a terminal's ctrl-c, on Windows ctrl-break, and ctrl-c, which the group ignores: its
        // starter stops it, rather than any of them ending it mid-write.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        );
        let mut process = command
            .spawn()
            .map_err(|e| Error::io("starting the machine's process", e))?;
        // The process's now: held here too, they would keep the channels open past its end.
        drop((their_ctrlin, their_ctrlout, their_ioin, their_ioout));

        let mut tail = VecDeque::with_capacity(TAIL);
        let mut told = None;
        let mut refused = None;
        loop {
            match wire::recv(&mut ctrlout).ok().flatten() {
                Some(CtrlResp::MountRefused {
                    volume,
                    at,
                    symlink,
                }) => {
                    if let Some(volume) = args.config.volumes.get(volume) {
                        let name = volume
                            .path
                            .as_deref()
                            .and_then(Path::file_name)
                            .and_then(|name| name.to_str())
                            .unwrap_or("(anonymous)");
                        refused = Some(Error::MountPoint {
                            volume: name.into(),
                            at,
                            why: if symlink {
                                "the path crosses a symbolic link"
                            } else {
                                "already a mount point"
                            },
                        });
                    }
                }
                Some(CtrlResp::Ready(published)) => {
                    return Ok(Machine {
                        process: Mutex::new(process),
                        ctrlin: Mutex::new(ctrlin),
                        ctrlout: Mutex::new(ctrlout),
                        io: files(ioin, ioout),
                        published,
                        held: None,
                    });
                }
                Some(CtrlResp::Log {
                    target, message, ..
                }) if target == TOLD_TARGET => told = Some(message),
                Some(CtrlResp::Log { target, .. }) if target == RESTORING_TARGET => {
                    *restoring = true;
                }
                Some(CtrlResp::Log {
                    target, message, ..
                }) => {
                    // Of a volume's files, which this process's stderr has with its other
                    // accounts: the rest is read only where the machine does not start.
                    #[cfg(windows)]
                    if target == crate::lx::LOG_TARGET {
                        use std::io::Write as _;
                        let _ = writeln!(io::stderr(), "{message}");
                    }
                    if tail.len() == TAIL {
                        tail.pop_front();
                    }
                    tail.push_back((target, message));
                }
                Some(_) => {}
                None => {
                    let status = process
                        .wait()
                        .map_err(|e| Error::io("waiting for the machine's process", e))?;
                    #[cfg(windows)]
                    let _ = std::fs::remove_file(super::net::link_path(process.id()));
                    return Err(refused
                        .unwrap_or_else(|| did_not_start(status, tail.make_contiguous(), told)));
                }
            }
        }
    }

    /// Start `cmd` in the guest, beside whatever else runs there. Answered by a
    /// [`Started`](CtrlResp::Started) from [`recv`](Machine::recv), each `exec` in turn,
    /// with its pid there: the id its output and its end come back under. Its stdin a pipe to
    /// write with [`write_stdin`](Machine::write_stdin) if `stdin`, empty if not.
    pub fn exec(
        &self,
        cmd: Vec<String>,
        stdin: bool,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    ) -> Result<()> {
        self.exec_with_secrets(cmd, stdin, env, cwd, BTreeMap::new())
    }

    pub(crate) fn exec_with_secrets(
        &self,
        cmd: Vec<String>,
        stdin: bool,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
        secrets: BTreeMap<String, String>,
    ) -> Result<()> {
        if cmd.is_empty() {
            return Err(Error::NoCommand);
        }
        wire::send(
            &mut *self.ctrlin.lock().unwrap(),
            &CtrlReq::Exec {
                secrets,
                cmd,
                stdin,
                env,
                cwd,
            },
        )
        .map_err(|e| Error::io("sending the command", e))
    }

    /// Write `data` to the stdin of the process `id`, started with one by
    /// [`exec`](Machine::exec), and close it after if `eof`: answered by a
    /// [`Written`](CtrlResp::Written) from [`recv`](Machine::recv) that carries `seq`.
    pub fn write_stdin(&self, id: u32, seq: u64, data: String, eof: bool) -> Result<()> {
        wire::send(
            &mut *self.ctrlin.lock().unwrap(),
            &CtrlReq::Stdin { id, seq, data, eof },
        )
        .map_err(|e| Error::io("writing to a process's stdin", e))
    }

    /// Send `signal`, as Linux numbers it, to the process `id` and everything it started.
    pub fn signal(&self, id: u32, signal: i32) -> Result<()> {
        wire::send(
            &mut *self.ctrlin.lock().unwrap(),
            &CtrlReq::Signal { id, signal },
        )
        .map_err(|e| Error::io("sending the signal", e))
    }

    /// Have the guest put what it has written on its disks: answered by a
    /// [`Synced`](CtrlResp::Synced) from [`recv`](Machine::recv).
    pub fn sync(&self) -> Result<()> {
        wire::send(&mut *self.ctrlin.lock().unwrap(), &CtrlReq::Sync)
            .map_err(|e| Error::io("asking the guest to sync", e))
    }

    /// Pause the machine -- its vCPUs and its devices, its whole process -- until what this
    /// answers drops: its disks are left as they are meanwhile, to be copied whole. Its process
    /// is neither stopped nor killed meanwhile: [`stop`](Machine::stop) and
    /// [`kill`](Machine::kill) wait. Refused once its process has ended.
    pub fn pause(&self) -> Result<Paused<'_>> {
        let mut process = self.process.lock().unwrap();
        // Waited for already, or ended: its pid may be another process's by now.
        match process.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) => {
                let ended = io::Error::other("its process has ended");
                return Err(Error::io("pausing the machine", ended));
            }
            Err(e) => return Err(Error::io("pausing the machine", e)),
        }
        #[cfg(unix)]
        {
            // SAFETY: a signal to this machine's own process, not waited for above, and not
            // reaped while its lock is held.
            if unsafe { libc::kill(process.id() as libc::pid_t, libc::SIGSTOP) } == -1 {
                return Err(Error::io("pausing the machine", io::Error::last_os_error()));
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            // SAFETY: this machine's own process's handle, open for as long as `process` is.
            let status = unsafe { NtSuspendProcess(process.as_raw_handle()) };
            if status < 0 {
                return Err(Error::io(
                    "pausing the machine",
                    io::Error::other(format!("NTSTATUS {status:#x}")),
                ));
            }
        }
        Ok(Paused(process))
    }

    /// Have the guest sync its disks and end. Wait until the machine has released its
    /// resources and [`recv`](Machine::recv) ends.
    pub fn stop(&self) {
        let _ = wire::send(&mut *self.ctrlin.lock().unwrap(), &CtrlReq::Shutdown);
        let mut process = self.process.lock().unwrap();
        // Allow the machine one last check of its own deadlines before killing a stuck process.
        let until = Instant::now() + SHUTDOWN_TIMEOUT;
        let pid = process.id();
        let status = loop {
            match process.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
                _ => {
                    eprintln!(
                        "killing machine {pid} without a confirmed shutdown, writes may be lost"
                    );
                    let _ = process.kill();
                    let _ = process.wait();
                    return;
                }
            }
        };
        match status.code() {
            Some(boot::SYNC_FAILED) => eprintln!(
                "machine {pid}: no shutdown sync confirmed within {SYNC_TIMEOUT:?}, writes may be lost"
            ),
            Some(boot::REBOOT_FAILED) => eprintln!(
                "machine {pid}: guest synced but the machine did not exit within {STOP_TIMEOUT:?}"
            ),
            _ => {}
        }
    }

    /// Kill the machine's process, and answer once it has ended and let go of what it held, so
    /// [`recv`](Machine::recv) ends. What the guest had not yet written to its disks is lost.
    pub fn kill(&self) {
        let mut process = self.process.lock().unwrap();
        let _ = process.kill();
        let _ = process.wait();
    }

    /// Ask `request` of the guest's files, with `data` for a [`Write`](IoReq::Write),
    /// and wait for the answer, with what it read for a [`Read`](IoReq::Read). One
    /// request at a time: another waits until this one is answered, and neither waits past
    /// `IO_TIMEOUT`. One given up on is not asked, unless it already was.
    pub fn io(&self, request: &IoReq, data: &[u8]) -> Result<(IoResp, Vec<u8>)> {
        let deadline = Instant::now() + IO_TIMEOUT;
        let (answer, answered) = mpsc::sync_channel(1);
        let job = IoJob {
            request: request.clone(),
            data: data.to_vec(),
            deadline,
            answer,
        };
        let gone = || Error::io("asking the guest's files", io::ErrorKind::BrokenPipe.into());
        self.io.send(job).map_err(|_| gone())?;
        match answered.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(answer) => answer,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::io(
                "waiting for the guest's files",
                io::ErrorKind::TimedOut.into(),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(gone()),
        }
    }

    /// The next thing the machine says, waiting for it; `None` once its process has ended.
    /// One thread at a time waits here.
    pub fn recv(&self) -> Option<CtrlResp> {
        wire::recv(&mut *self.ctrlout.lock().unwrap())
            .ok()
            .flatten()
    }
}

/// A machine paused by [`Machine::pause`], resumed as this drops.
pub struct Paused<'a>(std::sync::MutexGuard<'a, Child>);

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: as in `pause`.
            unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGCONT) };
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            // SAFETY: as in `pause`.
            unsafe { NtResumeProcess(self.0.as_raw_handle()) };
        }
    }
}

// Every thread of a process suspended, or resumed, at once, as `SIGSTOP` and `SIGCONT` do:
// exported by ntdll alone.
#[cfg(windows)]
#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtSuspendProcess(process: std::os::windows::io::RawHandle) -> i32;
    fn NtResumeProcess(process: std::os::windows::io::RawHandle) -> i32;
}

/// A request for the thread [`files`] starts, and where its answer goes.
struct IoJob {
    request: IoReq,
    data: Vec<u8>,
    /// When whoever asked stops waiting.
    deadline: Instant,
    answer: mpsc::SyncSender<Result<(IoResp, Vec<u8>)>>,
}

/// Start the thread that asks the guest's files over `ioin` and `ioout`, a request at a time,
/// and answer where requests for it go. It ends with the [`Machine`], or once the channel has.
fn files(mut ioin: io::PipeWriter, mut ioout: io::PipeReader) -> mpsc::Sender<IoJob> {
    let (jobs, queued) = mpsc::channel::<IoJob>();
    std::thread::spawn(move || {
        for job in queued {
            if Instant::now() >= job.deadline {
                continue;
            }
            let answer = exchange(&mut ioin, &mut ioout, &job.request, &job.data);
            let broken = answer.is_err();
            let _ = job.answer.send(answer);
            if broken {
                // A frame cut short leaves the channel out of step for good.
                break;
            }
        }
    });
    jobs
}

/// Send `request`, with `data` for a [`Write`](IoReq::Write), and read its answer.
fn exchange(
    ioin: &mut io::PipeWriter,
    ioout: &mut io::PipeReader,
    request: &IoReq,
    data: &[u8],
) -> Result<(IoResp, Vec<u8>)> {
    wire::send(ioin, request).map_err(|e| Error::io("sending to the guest's files", e))?;
    if matches!(request, IoReq::Write { .. }) {
        wire::send_data(ioin, data).map_err(|e| Error::io("sending to the guest's files", e))?;
    }
    let answer = wire::recv::<IoResp>(ioout)
        .and_then(|answer| answer.ok_or_else(|| io::ErrorKind::UnexpectedEof.into()))
        .map_err(|e| Error::io("reading the guest's answer", e))?;
    let read = match answer {
        IoResp::Data => {
            wire::recv_data(ioout).map_err(|e| Error::io("reading the guest's answer", e))?
        }
        _ => Vec::new(),
    };
    Ok((answer, read))
}

/// Why a machine whose process ended with `status` before it was up did not start, from the
/// last records it `logged`, each a target and a message, and `told`, why as [`enter`] told it.
/// The account has every record; what a caller elsewhere is told has the guest console's and
/// `told`, since libkrun's records and this crate's can name this host's paths.
fn did_not_start(status: impl Display, logged: &[(String, String)], told: Option<String>) -> Error {
    let why = format!("the machine's process ended with {status} before it was up");
    let said = |lines: Vec<String>| match lines.is_empty() {
        true => why.clone(),
        false => format!("{why}; last logged:\n{}", lines.join("\n")),
    };
    let line = |(target, message): &(String, String)| format!("{target}: {message}");
    let console = logged.iter().filter(|(target, _)| target == CONSOLE_TARGET);
    Error::DidNotStart {
        account: said(logged.iter().map(line).collect()),
        told: said(console.map(line).chain(told).collect()),
    }
}

/// A pipe end as the command line names it.
///
/// Neither std nor tokio hands a child anything past its stdin, stdout and stderr, so the
/// channels' ends are kept open across `exec` and named on its command line: by descriptor
/// number on Unix, by handle value on Windows.
#[cfg(unix)]
fn raw(end: &impl std::os::fd::AsRawFd) -> u64 {
    end.as_raw_fd() as u64
}

#[cfg(windows)]
fn raw(end: &impl std::os::windows::io::AsRawHandle) -> u64 {
    end.as_raw_handle() as usize as u64
}

/// Keep `ends` open in the process `command` spawns, and nothing else of this one's but its
/// stdio. On macOS a pipe or a socket is made inheritable and only then marked otherwise, so
/// one another thread is making as this forks would go to the machine too and stay open for as
/// long as it runs: another machine's spawn, waiting on its status pipe, would wait that long.
#[cfg(unix)]
fn inherit(command: &mut Command, ends: [u64; 4]) -> io::Result<()> {
    use std::os::unix::process::CommandExt as _;

    let mut others = Descriptors::new();
    // SAFETY: what runs between `fork` and `exec` makes system calls alone, into memory made
    // before the fork.
    unsafe {
        command.pre_exec(move || {
            others.close_on_exec();
            for end in ends {
                if libc::fcntl(end as i32, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(())
}

/// What a child needs to mark every descriptor past its stdio to close on `exec`, between
/// `fork` and `exec`, where nothing may allocate: made before the fork.
#[cfg(unix)]
struct Descriptors {
    /// Below which every descriptor is, for when the open ones cannot be found otherwise.
    limit: libc::c_int,
    /// Room for the open ones as macOS lists them: twice as many as are open now, for those
    /// other threads open before the fork.
    #[cfg(target_os = "macos")]
    listed: Vec<libc::proc_fdinfo>,
}

#[cfg(unix)]
impl Descriptors {
    fn new() -> Descriptors {
        // SAFETY: `sysconf` reads a limit.
        let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        let limit = match limit {
            1.. => limit.min(libc::c_int::MAX.into()) as libc::c_int,
            _ => libc::c_int::MAX,
        };
        // macOS's soft limit may be unlimited, `sysconf` then answering `LONG_MAX`; no descriptor
        // is open past `kern.maxfilesperproc`.
        #[cfg(target_os = "macos")]
        let limit = {
            let mut most: libc::c_int = 0;
            let mut size = std::mem::size_of::<libc::c_int>();
            // SAFETY: `most` is `size` bytes.
            let read = unsafe {
                libc::sysctlbyname(
                    c"kern.maxfilesperproc".as_ptr(),
                    (&raw mut most).cast(),
                    &mut size,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if read == 0 && most > 0 {
                limit.min(most)
            } else {
                limit
            }
        };
        #[cfg(target_os = "macos")]
        let listed = {
            // SAFETY: with no buffer, `proc_pidinfo` answers how large one has to be.
            let bytes = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDLISTFDS,
                    0,
                    std::ptr::null_mut(),
                    0,
                )
            };
            let open = bytes.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>();
            let empty = libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0,
            };
            vec![empty; 2 * open + 64]
        };
        Descriptors {
            limit,
            #[cfg(target_os = "macos")]
            listed,
        }
    }

    /// Mark every descriptor of this process past its stdio to close on `exec`.
    fn close_on_exec(&mut self) {
        #[cfg(target_os = "linux")]
        // SAFETY: `close_range` closes nothing with `CLOSE_RANGE_CLOEXEC`.
        if unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        } == 0
        {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            let size = std::mem::size_of_val(self.listed.as_slice());
            // SAFETY: `listed` is `size` bytes; `proc_pidinfo` is a system call, nothing more.
            let bytes = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDLISTFDS,
                    0,
                    self.listed.as_mut_ptr().cast(),
                    size as libc::c_int,
                )
            };
            // Short of full, it listed every one.
            if bytes > 0 && (bytes as usize) < size {
                let listed = bytes as usize / std::mem::size_of::<libc::proc_fdinfo>();
                for info in &self.listed[..listed] {
                    close_on_exec(info.proc_fd);
                }
                return;
            }
        }
        for fd in 3..self.limit {
            close_on_exec(fd);
        }
    }
}

/// Mark `fd` to close on `exec`, if it is open and past stdio.
#[cfg(unix)]
fn close_on_exec(fd: libc::c_int) {
    if fd < 3 {
        return;
    }
    // SAFETY: `fcntl` on a descriptor that may not be open answers so, and changes nothing.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags != -1 && flags & libc::FD_CLOEXEC == 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Keep `ends` open in the process `command` spawns, which they are not by default.
///
/// Inheritable from here on, so a process this one spawns meanwhile gets them too, and holds
/// the channel open for as long as it lives.
#[cfg(windows)]
fn inherit(_: &mut Command, ends: [u64; 4]) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    for end in ends {
        // SAFETY: `end` is a handle this process holds open until the child is spawned.
        let set = unsafe {
            SetHandleInformation(end as usize as _, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Become the machine this process was spawned with by [`Machine::start`]. Does not come back
/// unless the machine could not be built or broke, and either way tells the host why first.
pub fn enter() -> Result<Infallible> {
    let args = std::env::args_os().last().unwrap_or_default();
    let mut args: BootArgs = serde_json::from_slice(args.as_encoded_bytes())
        .map_err(|e| Error::io("reading the machine to be", io::Error::other(e)))?;
    if let Some(relay) = &mut args.config.client_ports {
        relay.key = std::env::var(CLIENT_KEY_ENV).unwrap_or_default();
    }
    #[cfg(unix)]
    raise_open_files();
    // SAFETY: `start` left these open for this process, and named them to it alone.
    let ctrlin = unsafe { boot::hold(args.ctrlin, args.ctrlout) };
    // SAFETY: as above.
    let io = unsafe { (boot::from_raw(args.ioin), boot::from_raw(args.ioout)) };
    let entered = boot::boot(args.config, args.snapshot_host, args.reopening, ctrlin, io);
    if let Err(e) = &entered {
        log::error!("{e}");
        log::error!(target: TOLD_TARGET, "{}", e.told());
    }
    entered
}

/// Let this process hold as many files as it may, since each of its network's flows holds a
/// socket: up to its hard limit, which on macOS is held to `kern.maxfilesperproc` whatever it
/// says, and no more than a million.
#[cfg(unix)]
fn raise_open_files() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is the `rlimit` it fills in.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let most = limit.rlim_max.min(1 << 20);
    #[cfg(target_os = "macos")]
    let most = {
        let (mut per_process, mut len): (libc::c_int, _) = (0, size_of::<libc::c_int>());
        // SAFETY: a NUL-terminated name, and an int to fill in with its size.
        let read = unsafe {
            libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&raw mut per_process).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        match read {
            0 if per_process > 0 => most.min(per_process as libc::rlim_t),
            _ => most,
        }
    };
    if most > limit.rlim_cur {
        limit.rlim_cur = most;
        // SAFETY: as above.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            log::warn!(
                "raising the open files limit: {}",
                io::Error::last_os_error()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_upper_is_an_empty_filesystem_made_once() {
        let dir = std::env::temp_dir().join(format!("virtx-uvm-upper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("work.ext4");
        create_upper(&path, 2).unwrap();

        let read = FsTree::from_ext4(File::open(&path).unwrap()).unwrap();
        let paths: Vec<_> = read.walk().into_iter().map(|(path, ..)| path).collect();
        assert_eq!(paths, [b"".to_vec(), b"lost+found".to_vec()]);
        assert!(matches!(create_upper(&path, 2), Err(Error::Io { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_machine_that_did_not_start_tells_its_console_and_why_and_no_more() {
        let logged = [
            (
                "devices::virtio::block",
                "opening /store/rootfs/a.vmdk: denied",
            ),
            (CONSOLE_TARGET, "[    0.100000] Booting"),
            (
                "virtx_uvm::machine::machine",
                "attaching the root's image: boot error: /store/rootfs/a.vmdk",
            ),
        ]
        .map(|(target, message)| (target.to_string(), message.to_string()));
        let told = "attaching the root's image: boot error".to_string();
        let Error::DidNotStart { account, told } =
            did_not_start("exit status: 1", &logged, Some(told))
        else {
            unreachable!()
        };
        let why = "the machine's process ended with exit status: 1 before it was up";
        assert_eq!(
            account,
            format!(
                "{why}; last logged:\n\
                 devices::virtio::block: opening /store/rootfs/a.vmdk: denied\n\
                 init_or_kernel: [    0.100000] Booting\n\
                 virtx_uvm::machine::machine: attaching the root's image: boot error: \
                 /store/rootfs/a.vmdk"
            )
        );
        assert_eq!(
            told,
            format!(
                "{why}; last logged:\n\
                 init_or_kernel: [    0.100000] Booting\n\
                 attaching the root's image: boot error"
            )
        );

        let Error::DidNotStart { account, told } = did_not_start("signal: 9", &[], None) else {
            unreachable!()
        };
        let why = "the machine's process ended with signal: 9 before it was up";
        assert_eq!((account.as_str(), told.as_str()), (why, why));
    }

    #[test]
    fn an_upper_grown_is_as_large_with_what_was_on_it_and_never_shrinks_and_told_once_written() {
        use crate::fstree::{Entry, Meta};
        let dir = tempfile::tempdir().unwrap();
        let (path, part) = (dir.path().join("w.ext4"), dir.path().join("w.ext4.part"));
        let mut tree = FsTree::new();
        let meta = Meta {
            mode: 0o700,
            ..Meta::default()
        };
        let mut data = vec![0; (4 << 20) + 1];
        data[4096] = 1;
        data[4 << 20] = 2;
        tree.insert(b"kept", Entry::File { meta, data }).unwrap();
        tree.to_ext4(File::create_new(&path).unwrap(), 1 << 30)
            .unwrap();
        let before = FsTree::from_ext4(File::open(&path).unwrap()).unwrap();

        // Told once it is written, and left as it was where that fails.
        let failed = grow_upper(&path, &part, 3, || {
            assert_eq!(std::fs::metadata(&part).unwrap().len(), 3 << 30);
            Err(io::Error::other("refused"))
        });
        assert!(matches!(failed, Err(Error::Io { .. })), "{failed:?}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 1 << 30);
        assert!(!part.exists());

        grow_upper(&path, &part, 3, || Ok(())).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 3 << 30);
        let after = FsTree::from_ext4(File::open(&path).unwrap()).unwrap();
        assert_eq!(after.digest(), before.digest());
        assert!(!part.exists());

        let told = || panic!("told of a disk not grown");
        grow_upper(&path, &part, 2, told).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 3 << 30);
    }

    /// What the machine's process is handed is what the parent wrote.
    #[test]
    fn a_config_survives_the_trip_to_the_machine_s_process() {
        let mut config = Config::default();
        config.set_env(Some(vec!["A=1".to_string()]));
        let sent = MachineConfig {
            rootfs: PathBuf::from("/store/rootfs/sha256/abc.vmdk"),
            config,
            upper: PathBuf::from("/sandbox/work.ext4"),
            spec: MachineSpec {
                vcpus: 2,
                ram_mib: 2048,
                gpu: false,
                gpu_memory_mib: None,
                network: true,
                outward: None,
                egress_policy: None,
            },
            volumes: vec![
                MachineVolume {
                    path: Some(PathBuf::from("/store/volume/data")),
                    at: "/data".to_string(),
                    read_only: true,
                },
                MachineVolume {
                    path: None,
                    at: "/var/lib/docker".to_string(),
                    read_only: false,
                },
            ],
            legacy_mount_paths: true,
            abin: Some(PathBuf::from("/sandbox/abin/work")),
            ports: vec![3000],
            client_ports: Some(ClientRelay {
                address: "127.0.0.1:4000".parse().unwrap(),
                ports: vec![9222],
                key: "k".repeat(64),
            }),
            sandbox_disk: Some(SandboxDisk {
                source: Some(PathBuf::from("/run/disk.sock")),
            }),
            snapshots: Some(PathBuf::from("/home/snapshots")),
            samples: Some(10_000),
        };
        let read: MachineConfig =
            serde_json::from_str(&serde_json::to_string(&sent).unwrap()).unwrap();
        assert_eq!(read.rootfs, sent.rootfs);
        assert_eq!(read.config, sent.config);
        assert_eq!(read.upper, sent.upper);
        assert_eq!(read.volumes, sent.volumes);
        assert_eq!(read.legacy_mount_paths, sent.legacy_mount_paths);
        assert_eq!(read.abin, sent.abin);
        assert_eq!(read.spec.network, sent.spec.network);
        assert_eq!(read.ports, sent.ports);
        assert_eq!(read.sandbox_disk, sent.sandbox_disk);
        assert_eq!(read.snapshots, sent.snapshots);
        assert_eq!(read.samples, sent.samples);
        // All of the relay but its key, which goes in the process's environment.
        let relay = read.client_ports.unwrap();
        assert_eq!(relay.address, "127.0.0.1:4000".parse().unwrap());
        assert_eq!(relay.ports, [9222]);
        assert_eq!(relay.key, "");
        let arguments = serde_json::to_string(&sent).unwrap();
        assert!(!arguments.contains(&"k".repeat(64)), "{arguments}");
    }
}
