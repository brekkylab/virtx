//! `virtx-uvm-guest` -- the agent inside each of virtx-uvm's machines.
//!
//! libkrun's init execs this on the boot root. It opens the channel and reads the root to build
//! ([`root`]) as its first message: the image under the machine's ext4, the volumes mounted.
//! Standing in it where the image said, it says the guest is up and runs the commands the host
//! sends side by side, each in a process group of its own, sending what they write a line at a
//! time.
//!
//! Beside them it does what the host asks of the guest's files on the I/O channel, one request
//! at a time. What the host sees is the root as the guest's processes see it, volumes and all,
//! but for the kernel's own filesystems; and a link, a device or a pipe is not
//! there as far as it is told: none is listed or followed at the end of a path, and none is
//! removed.
//!
//! Each channel is a named virtio-console port, not stdin and stdout: those are the guest's
//! console, where the kernel prints, and one kernel warning would corrupt a frame there.
//!
//! Once in the root and before it says the guest is up, it adds to its own environment, which
//! every command inherits, what `/alib` holds for this image ([`alib_env`]): only from in here
//! is the image's root seen.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Seek as _, SeekFrom, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{
    DirBuilderExt as _, FileExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

mod legacy_volume;

#[path = "../../virtx-uvm/src/machine/wire.rs"]
mod wire;

use wire::{
    CtrlReq, CtrlResp, IO_PORT_NAME, IoFailure, IoMeta, IoReq, IoResp, MAX_DATA, PORT_NAME, Taken,
};

/// The port's writing half, shared by everything that says something on it, so two messages
/// never interleave.
type Out = Arc<Mutex<File>>;

/// The cgroup every command run here goes under -- each in one of its own within it -- its
/// processes held to [`AGENT_PIDS`] fewer than the kernel's threads or pids, its memory to all
/// but [`AGENT_MEMORY`], and its CPU weighed under one of this agent's threads: so that a
/// command forking without end -- a fork bomb -- leaves this agent the processes, the memory and
/// the CPU it needs to answer the host and to stop, and a command run beside it the CPU of one
/// command, not one of the bomb's thousands of processes. None where the kernel has no cgroup2
/// or no `pids` controller.
static JOBS: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
/// What of the kernel's threads the commands may not take: this agent's.
const AGENT_PIDS: u64 = 256;
/// What of the machine's memory the commands may not take, for this agent and the kernel: an
/// eighth of it, up to this.
const AGENT_MEMORY: u64 = 128 << 20;
/// What of the commands' memory one command may not take, for another to start beside it: a
/// sixteenth of the machine's, up to this. Without it, one that takes all there is leaves every
/// other reclaiming beside it to start.
const JOB_ROOM: u64 = 64 << 20;
/// The most memory one command may take, where the kernel has the `memory` controller.
static JOB_MEMORY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
/// What of the commands' processes one command may not take, for another to start beside it: an
/// eighth of them, up to this. Without it, one forking without end leaves every other command
/// unable to fork.
const JOB_PIDS_ROOM: u64 = 256;
/// The most processes one command may have.
static JOB_PIDS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
static GROUPS: JobGroups = JobGroups {
    next: std::sync::atomic::AtomicU64::new(0),
    pending: Mutex::new(Vec::new()),
};
/// Each running command's cgroup, where commands are held by their memory, and how its memory
/// stood at [`watch_thrashing`]'s last look.
static WATCHED: Watched = Watched::new();
/// How often [`watch_thrashing`] looks, and how many looks in a row a command may thrash at its
/// memory limit before it is killed.
const THRASH_LOOK: Duration = Duration::from_secs(1);
const THRASH_LOOKS: u32 = 3;
/// What of its memory limit a command out of memory has left for pages reclaim can take, at
/// most: a thirty-second of it. One whose own memory fills its limit has its program's pages
/// alone, a few MiB.
const THRASH_ROOM: u64 = 32;

/// A command's memory as [`watch_thrashing`] last saw it: how often it had hit its limit, how
/// many pages it had read back after letting them go, how many looks in a row it thrashed, and
/// whether it was killed for it.
#[derive(Default)]
struct Thrash {
    max: u64,
    refaults: u64,
    strikes: u32,
    killed: bool,
}

/// The commands [`watch_thrashing`] looks at, and the watcher's waking when one is added. The
/// watcher parks on `wake` while there is none, so a machine with no command running is not
/// woken once a second.
struct Watched {
    commands: Mutex<BTreeMap<PathBuf, Thrash>>,
    wake: Condvar,
    /// How many times the watcher has entered the wait, and the test's wake on it.
    #[cfg(test)]
    waits: (Mutex<usize>, Condvar),
}

impl Watched {
    const fn new() -> Self {
        Self {
            commands: Mutex::new(BTreeMap::new()),
            wake: Condvar::new(),
            #[cfg(test)]
            waits: (Mutex::new(0), Condvar::new()),
        }
    }

    /// Adds a command's cgroup for [`watch_thrashing`] to look at, waking the watcher when this
    /// is the first command watched: a watcher with commands to look at is not parked.
    fn add(&self, own: PathBuf) {
        let mut commands = self.commands.lock().unwrap();
        let first = commands.is_empty();
        commands.insert(own, Thrash::default());
        drop(commands);
        if first {
            self.wake.notify_one();
        }
    }

    /// Stops watching a command's cgroup, answering how its memory stood at the last look.
    fn remove(&self, own: &Path) -> Option<Thrash> {
        self.commands.lock().unwrap().remove(own)
    }

    /// The commands to look at, waiting while there is none to watch.
    fn watching(&self) -> MutexGuard<'_, BTreeMap<PathBuf, Thrash>> {
        let mut commands = self.commands.lock().unwrap();
        while commands.is_empty() {
            #[cfg(test)]
            {
                let (entered, wake) = &self.waits;
                *entered.lock().unwrap() += 1;
                wake.notify_one();
            }
            commands = self.wake.wait(commands).unwrap();
        }
        commands
    }

    /// Looks at the commands every [`THRASH_LOOK`], parked while there is none.
    fn watch(&self, mut look: impl FnMut(&mut BTreeMap<PathBuf, Thrash>)) -> ! {
        loop {
            look(&mut self.watching());
            thread::sleep(THRASH_LOOK);
        }
    }
}

/// Kill each command whose memory has run out, as the kernel's OOM killer kills one whose
/// memory it cannot take back. The kernel kills only where reclaiming gets nowhere, and a
/// command whose own anonymous memory fills its limit still has its program's pages to let go
/// of and read back, again and again, for minutes, without end. One that, between two looks,
/// hit its limit, read back more than a sixteenth of it in pages, and holds all but a
/// [`THRASH_ROOM`]th of it in memory that cannot be reclaimed is out of memory; for
/// [`THRASH_LOOKS`] looks in a row, its cgroup is killed. A command that only reads more files
/// than its limit holds hits it and reads back as much, but holds what it read as file pages,
/// which are reclaimed: it is never killed.
fn watch_thrashing() {
    let Some(&most) = JOB_MEMORY.get() else {
        return;
    };
    // SAFETY: `sysconf` has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    let enough = most / page / 16;
    let counted = |read: &str, name: &str| -> u64 {
        read.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')?.parse().ok())
            .unwrap_or(0)
    };
    let read = |own: &Path, file: &str| fs::read_to_string(own.join(file)).unwrap_or_default();
    WATCHED.watch(|commands| {
        for (own, thrash) in commands {
            if thrash.killed {
                continue;
            }
            let max = counted(&read(own, "memory.events"), "max");
            let stat = read(own, "memory.stat");
            let refaults = counted(&stat, "workingset_refault_file");
            // What it holds less what reclaim can take: the file pages on their lists, and the
            // kernel's reclaimable caches. Anonymous memory, with no swap, and tmpfs stay.
            let reclaimable = ["active_file", "inactive_file", "slab_reclaimable"]
                .map(|name| counted(&stat, name))
                .iter()
                .sum::<u64>();
            let current = read(own, "memory.current").trim().parse().unwrap_or(0u64);
            let held = current.saturating_sub(reclaimable);
            let thrashing = max > thrash.max
                && refaults.saturating_sub(thrash.refaults) > enough
                && held >= most - most / THRASH_ROOM;
            thrash.strikes = if thrashing { thrash.strikes + 1 } else { 0 };
            (thrash.max, thrash.refaults) = (max, refaults);
            if thrash.strikes >= THRASH_LOOKS {
                thrash.killed = fs::write(own.join("cgroup.kill"), "1").is_ok();
            }
        }
    })
}

/// How often the guest's memory is said, once the host has asked ([`CtrlReq::Memory`]).
const MEMORY_EVERY: Duration = Duration::from_secs(1);

/// Whether the guest's memory is said: from the host's first [`CtrlReq::Memory`] on, so a host
/// that never asks has no thread and nothing read for it.
static SAYING_MEMORY: std::sync::Once = std::sync::Once::new();

/// Say the guest's memory on `out` every [`MEMORY_EVERY`], from a thread of its own, from the
/// first time the host asks on.
fn say_memory(out: &Out) {
    SAYING_MEMORY.call_once(|| {
        let out = Arc::clone(out);
        thread::spawn(move || {
            loop {
                thread::sleep(MEMORY_EVERY);
                if let Some((total, used)) = read_memory() {
                    send(&out, &CtrlResp::Memory { total, used });
                }
            }
        });
    });
}

/// All the guest's memory and what is used of it now, by [`memory_of`].
fn read_memory() -> Option<(u64, u64)> {
    memory_of(&fs::read_to_string("/proc/meminfo").ok()?)
}

/// Of `/proc/meminfo`, in bytes: all there is (`MemTotal`), and what is used of it, all there is
/// less what programs can have without swapping (`MemAvailable`): the free memory, and the page
/// cache and other caches the kernel gives back for them. `None` where it says either not.
fn memory_of(meminfo: &str) -> Option<(u64, u64)> {
    let total = meminfo_kib(meminfo, "MemTotal")?;
    let available = meminfo_kib(meminfo, "MemAvailable")?;
    Some((total << 10, total.saturating_sub(available) << 10))
}

/// The kibibytes `/proc/meminfo` gives `field`: a line `<field>:  <n> kB`.
fn meminfo_kib(meminfo: &str, field: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        let rest = line.strip_prefix(field)?.strip_prefix(':')?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// The cgroup for commands, made: its `pids.max` the kernel's threads or pids, the fewer, less
/// [`AGENT_PIDS`], and each command's that less [`JOB_PIDS_ROOM`]; its `memory.max` the
/// machine's less [`AGENT_MEMORY`], and each command's that less [`JOB_ROOM`]. What it could not
/// hold them by is said on the console.
fn jobs_cgroup() -> Option<PathBuf> {
    let jobs = held_cgroup();
    let held = |what| jobs.is_some() && held_by(what);
    let missing: Vec<&str> = ["pids", "cpu", "memory"]
        .into_iter()
        .filter(|what| !held(what))
        .collect();
    if !missing.is_empty() {
        eprintln!(
            "{}: commands not held by the cgroup controllers {}",
            env!("CARGO_BIN_NAME"),
            missing.join(", ")
        );
    }
    jobs
}

/// Whether the commands' cgroup holds them by the controller `what`.
fn held_by(what: &str) -> bool {
    std::fs::read_to_string("/sys/fs/cgroup/jobs/cgroup.subtree_control")
        .is_ok_and(|held| held.split_whitespace().any(|c| c == what))
}

/// [`jobs_cgroup`]'s making.
fn held_cgroup() -> Option<PathBuf> {
    let root = std::path::Path::new("/sys/fs/cgroup");
    std::fs::write(root.join("cgroup.subtree_control"), "+pids").ok()?;
    // And the CPU: every command together weighs a tenth of one of this agent's threads, which
    // so answers the host while they take the rest -- all of it, when this agent waits, as it
    // mostly does. Without the controller, the pids alone.
    let weighed = std::fs::write(root.join("cgroup.subtree_control"), "+cpu").is_ok();
    let memory = std::fs::write(root.join("cgroup.subtree_control"), "+memory").is_ok();
    let jobs = root.join("jobs");
    std::fs::create_dir_all(&jobs).ok()?;
    // The kernel's own default for its pids, where it was built with fewer: a machine's
    // processes held by its memory (`threads-max`), not by 4096 whatever its size.
    let _ = std::fs::write("/proc/sys/kernel/pid_max", "32768");
    let read =
        |path: &str| -> Option<u64> { std::fs::read_to_string(path).ok()?.trim().parse().ok() };
    // Whichever runs out first: threads, or pids.
    let threads = read("/proc/sys/kernel/threads-max")?.min(read("/proc/sys/kernel/pid_max")?);
    let most = threads.saturating_sub(AGENT_PIDS).max(64);
    std::fs::write(jobs.join("pids.max"), most.to_string()).ok()?;
    let _ = JOB_PIDS.set(most - (most / 8).min(JOB_PIDS_ROOM));
    if weighed {
        let _ = std::fs::write(jobs.join("cpu.weight"), "10");
        let _ = std::fs::write(jobs.join("cgroup.subtree_control"), "+cpu");
    }
    let _ = std::fs::write(jobs.join("cgroup.subtree_control"), "+pids");
    if memory && let Some(total) = memory_total() {
        let together = total - (total / 8).min(AGENT_MEMORY);
        let limited = std::fs::write(jobs.join("memory.max"), together.to_string()).is_ok();
        if limited && std::fs::write(jobs.join("cgroup.subtree_control"), "+memory").is_ok() {
            let _ = JOB_MEMORY.set(together - (total / 16).min(JOB_ROOM));
        }
    }
    Some(jobs)
}

/// Whether the kernel's OOM killer has killed a process in the cgroup `own`: its
/// `memory.events`' `oom_kill`, which is none where the kernel has no `memory` controller.
fn oom_killed(own: &Path) -> bool {
    let events = std::fs::read_to_string(own.join("memory.events")).unwrap_or_default();
    events.lines().any(|line| {
        line.strip_prefix("oom_kill ")
            .and_then(|n| n.trim().parse::<u64>().ok())
            .is_some_and(|n| n > 0)
    })
}

/// The machine's memory, in bytes: `MemTotal` in `/proc/meminfo`.
fn memory_total() -> Option<u64> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    Some(meminfo_kib(&meminfo, "MemTotal")? << 10)
}

#[derive(Default)]
struct JobGroups {
    next: std::sync::atomic::AtomicU64,
    pending: Mutex<Vec<PathBuf>>,
}

impl JobGroups {
    /// Only retry a removal the command itself attempted. An empty cgroup may still
    /// have its `memory.events` to be read by the thread waiting for that command.
    fn create(&self, jobs: &Path) -> Option<PathBuf> {
        self.pending
            .lock()
            .unwrap()
            .retain(|own| Self::removal_failed(own));
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let own = jobs.join(n.to_string());
        std::fs::create_dir(&own).ok()?;
        Some(own)
    }

    fn remove(&self, own: PathBuf) {
        if Self::removal_failed(&own) {
            self.pending.lock().unwrap().push(own);
        }
    }

    fn removal_failed(own: &Path) -> bool {
        fs::remove_dir(own).is_err_and(|e| e.kind() != io::ErrorKind::NotFound)
    }
}

/// `command`'s process put in a cgroup of its own under [`JOBS`] before it starts, if there is
/// one: what is answered is that cgroup's `cgroup.procs`, to be held open until the process has
/// started, and the cgroup, to remove once it ends. Those of commands ended that something they
/// left running held then, with nothing left in them now, are removed first.
fn in_jobs(command: &mut Command) -> Option<(File, PathBuf)> {
    let jobs = JOBS.get()?.as_ref()?;
    let own = GROUPS.create(jobs)?;
    if let Some(most) = JOB_MEMORY.get() {
        let _ = std::fs::write(own.join("memory.max"), most.to_string());
    }
    if let Some(most) = JOB_PIDS.get() {
        let _ = std::fs::write(own.join("pids.max"), most.to_string());
    }
    let Ok(procs) = File::options().write(true).open(own.join("cgroup.procs")) else {
        GROUPS.remove(own);
        return None;
    };
    let fd = procs.as_raw_fd();
    // SAFETY: `write` is async-signal-safe; `fd` is open until the process has started. One
    // that fails leaves the process where it is.
    unsafe {
        command.pre_exec(move || {
            libc::write(fd, b"0".as_ptr().cast(), 1);
            Ok(())
        });
    }
    Some((procs, own))
}

/// The stdin of each process started with one, by pid.
type Stdins = Arc<Mutex<HashMap<u32, Input>>>;

/// How many writes to one process's stdin are queued at most. The host sends the next only once
/// the last is [`Written`](CtrlResp::Written), so one waits at most; past this, as when writes
/// were given up on while the process did not read, one is answered [`Full`](Taken::Full) and
/// not taken, rather than the loop waiting.
const INPUT_QUEUED: usize = 4;

/// What one write to a process's stdin asks: `data`, then its stdin closed if `eof`. `seq` is
/// the host's number for it, which its [`Written`](CtrlResp::Written) carries back.
struct Queued {
    seq: u64,
    data: String,
    eof: bool,
}

/// A process's stdin, written on a thread of its own, each write answered
/// [`Written`](CtrlResp::Written) once it is, or once it never will be: the loop that takes the
/// host's requests never waits on a process's reading, and what a process has not read is never
/// more than [`INPUT_QUEUED`] writes. Dropped, what is queued is still written, and then its
/// stdin closed.
struct Input(std::sync::mpsc::SyncSender<Queued>);

impl Input {
    /// The stdin of process `id`, written to `to`.
    fn start(out: &Out, id: u32, to: ChildStdin) -> Input {
        let (queued, taken) = std::sync::mpsc::sync_channel::<Queued>(INPUT_QUEUED);
        let out = Arc::clone(out);
        thread::spawn(move || {
            let mut to = Some(to);
            while let Ok(Queued { seq, data, eof }) = taken.recv() {
                let (bytes, whole) = match &mut to {
                    Some(pipe) => write_counted(pipe, data.as_bytes()),
                    None => (0, false),
                };
                // Its reader gone, or its stdin closed: nothing more is written.
                if !whole || eof {
                    to = None;
                }
                let taken = if whole { Taken::Whole } else { Taken::Closed };
                send(
                    &out,
                    &CtrlResp::Written {
                        id,
                        seq,
                        bytes,
                        taken,
                    },
                );
            }
        });
        Input(queued)
    }

    /// `queued` queued, for process `id`, and whether it was: where the queue is full it is
    /// answered [`Full`](Taken::Full), and the stdin left as it was.
    fn put(&self, out: &Out, id: u32, queued: Queued) -> bool {
        let seq = queued.seq;
        match self.0.try_send(queued) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                send(out, &not_written(id, seq, Taken::Full));
                false
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                send(out, &not_written(id, seq, Taken::Closed));
                false
            }
        }
    }
}

/// Write `data` to `pipe`: how many bytes of it went in, and whether all did. An empty `data`
/// writes nothing and asks whether the pipe still has a reader, which is what any write would
/// find out.
fn write_counted(pipe: &mut ChildStdin, data: &[u8]) -> (u64, bool) {
    if data.is_empty() {
        let mut poll = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one `pollfd` of a descriptor `pipe` holds open, not waited on.
        let polled = unsafe { libc::poll(&mut poll, 1, 0) };
        return (0, polled >= 0 && poll.revents & libc::POLLERR == 0);
    }
    let mut bytes = 0;
    while bytes < data.len() {
        match pipe.write(&data[bytes..]) {
            Ok(0) => break,
            Ok(n) => bytes += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    (bytes as u64, bytes == data.len())
}

/// The answer to write `seq` to process `id` that wrote none of it, `taken` saying why.
fn not_written(id: u32, seq: u64, taken: Taken) -> CtrlResp {
    CtrlResp::Written {
        id,
        seq,
        bytes: 0,
        taken,
    }
}

/// The most of a line one message carries: escaped as JSON, a byte is at most six, well within
/// a frame.
const LINE_LIMIT: u64 = 64 << 10;

/// What the host does not see at the root: the kernel's filesystems, which are no files to
/// read or write.
const HIDDEN: [&str; 3] = ["proc", "sys", "dev"];

/// Where the libraries built against each C library are, and venus's manifest in each.
/// `ALIB_GLIBC32` is glibc's for 32-bit x86 programs, and only an x86_64 server has it.
const ALIB_MUSL: &str = "/alib/musl";
const ALIB_GLIBC: &str = "/alib/glibc";
const ALIB_GLIBC32: &str = "/alib/glibc32";
const ALIB_ICD: &str = "virtio_icd.json";

fn main() -> ExitCode {
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let said = format!("{}: {e}", env!("CARGO_BIN_NAME"));
            eprintln!("{said}");
            // And to the kernel's log, which reaches the console libkrun logs on the host: the
            // stderr port libkrun gives this agent goes nowhere.
            // Never created: a `/dev` with no devtmpfs on it yet would keep a file of it.
            let _ = File::options()
                .write(true)
                .open("/dev/kmsg")
                .and_then(|mut kmsg| kmsg.write_all(format!("<3>{said}\n").as_bytes()));
            ExitCode::FAILURE
        }
    }
}

/// Where the two disks and the overlay of them are mounted on the boot root, and the
/// directories on the upper disk the overlay writes to.
const LOWER_AT: &str = "/lower";
const UPPER_AT: &str = "/upper";
const UPPER_DIR: &str = "/upper/upper";
const WORK_DIR: &str = "/upper/work";
const NEW_ROOT: &str = "/newroot";
/// The directory on the upper disk each anonymous volume's is in, beside the overlay's.
const VOLUMES_DIR: &str = "/upper/volumes";

/// Seeds the guest's random pool with the host's `seed`, crediting it, and has the kernel's
/// generator take it at once; and sets the wall clock to the host's.
fn renew(asked: &wire::MachineInfo) -> io::Result<()> {
    if !asked.seed.is_empty() {
        // `struct rand_pool_info`: bits credited, bytes, then the bytes.
        let mut info = Vec::with_capacity(8 + asked.seed.len());
        info.extend(((asked.seed.len() * 8) as i32).to_ne_bytes());
        info.extend((asked.seed.len() as i32).to_ne_bytes());
        info.extend(&asked.seed);
        let random = File::options().write(true).open("/dev/random")?;
        // RNDADDENTROPY and RNDRESEEDCRNG, _IOW('R', 0x03, int[2]) and _IO('R', 0x07).
        const RNDADDENTROPY: libc::c_ulong = 0x4008_5203;
        const RNDRESEEDCRNG: libc::c_ulong = 0x5207;
        // SAFETY: `info` is a `rand_pool_info` as long as it says; the second takes nothing.
        unsafe {
            if libc::ioctl(random.as_raw_fd(), RNDADDENTROPY as _, info.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(random.as_raw_fd(), RNDRESEEDCRNG as _) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    // A restored guest may hold what its snapshot's disks' first blocks were: dropped, so the
    // disks are read as they are.
    for device in [&asked.lower_device, &asked.upper_device] {
        if let Ok(disk) = File::open(device) {
            // BLKFLSBUF, _IO(0x12, 97).
            // SAFETY: takes no argument.
            unsafe { libc::ioctl(disk.as_raw_fd(), 0x1261 as _) };
        }
    }
    if let Some((secs, nanos)) = asked.now {
        let now = libc::timespec {
            tv_sec: secs as _,
            tv_nsec: nanos as _,
        };
        // SAFETY: a valid timespec.
        if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &now) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Build the root the commands run in and step into it: the upper disk overlaid on the lower,
/// the kernel's filesystems, the resolver named on the overlay, and over it each share and
/// each anonymous volume where it was asked. Then stand in the working directory asked, made
/// where the root has none, or in the root where it cannot be.
///
/// libkrun's init stays PID 1 on the boot root it started this from, which is where it tells
/// the host how the machine ended.
fn root(asked: &wire::MachineInfo, out: &Out) -> io::Result<()> {
    // The boot root is shared by the time this runs, and a mount under a shared one cannot be
    // moved.
    mount(None, "/", None, libc::MS_REC | libc::MS_PRIVATE, None)?;
    // The two disks at once: each mount waits on its own disk's reads.
    std::thread::scope(|s| {
        let lower = s.spawn(|| {
            mount(
                Some(&asked.lower_device),
                LOWER_AT,
                Some(&asked.lower_fstype),
                libc::MS_RDONLY,
                None,
            )
        });
        let upper = mount(
            Some(&asked.upper_device),
            UPPER_AT,
            Some(&asked.upper_fstype),
            0,
            None,
        );
        lower
            .join()
            .map_err(|_| io::Error::other("mounting the lower disk panicked"))??;
        upper
    })?;
    fs::create_dir_all(UPPER_DIR)?;
    fs::create_dir_all(WORK_DIR)?;
    let layers = format!("lowerdir={LOWER_AT},upperdir={UPPER_DIR},workdir={WORK_DIR}");
    mount(Some("overlay"), NEW_ROOT, Some("overlay"), 0, Some(&layers))?;
    let image = (asked.reopening && asked.legacy_mount_paths)
        .then(|| File::open(LOWER_AT))
        .transpose()?;
    // Each anonymous volume's directory, opened while the boot root still names the upper
    // disk, with whether this boot made it.
    let mut disks = Vec::new();
    for each in &asked.mounts {
        let wire::Mount::Disk { dir, .. } = each else {
            continue;
        };
        fs::create_dir_all(VOLUMES_DIR)?;
        let dir = Path::new(VOLUMES_DIR).join(dir);
        let made = match fs::create_dir(&dir) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(e),
        };
        disks.push((File::open(&dir)?, made));
    }

    std::env::set_current_dir(NEW_ROOT)?;
    mount(Some("."), "/", None, libc::MS_MOVE, None)?;
    std::os::unix::fs::chroot(".")?;
    std::env::set_current_dir("/")?;

    let quiet = libc::MS_NOEXEC | libc::MS_NOSUID | libc::MS_RELATIME;
    for (source, at, flags) in [
        ("devtmpfs", "/dev", libc::MS_RELATIME),
        ("proc", "/proc", libc::MS_NODEV | quiet),
        ("sysfs", "/sys", libc::MS_NODEV | quiet),
        ("cgroup2", "/sys/fs/cgroup", libc::MS_NODEV | quiet),
        ("devpts", "/dev/pts", quiet),
        ("tmpfs", "/dev/shm", quiet),
    ] {
        fs::create_dir_all(at)?;
        mount(Some(source), at, Some(source), flags, None)?;
    }
    let _ = std::os::unix::fs::symlink("/proc/self/fd", "/dev/fd");
    mount(None, "/", None, libc::MS_REC | libc::MS_SHARED, None)?;

    // A guest whose network interface cannot be set up, or an image whose `/etc/resolv.conf`
    // cannot be written, reaches nothing or resolves no names, and runs anyway.
    if let Some(network) = &asked.network {
        if let Err(e) = network_interface(network) {
            eprintln!(
                "{}: setting up {NETWORK_INTERFACE}: {e}",
                env!("CARGO_BIN_NAME")
            );
        }
        if let Some(nameserver) = network.nameserver
            && let Err(e) = fs::write("/etc/resolv.conf", format!("nameserver {nameserver}\n"))
        {
            eprintln!("{}: naming the resolver: {e}", env!("CARGO_BIN_NAME"));
        }
    }
    // The only links a kept sandbox may use are those verified against its immutable
    // image. Neither directory descriptor is kept past root setup.
    let mut legacy = image
        .map(|image| -> io::Result<_> {
            Ok(LegacyMounts {
                root: File::open("/")?,
                image,
                mounted: Vec::new(),
            })
        })
        .transpose()?;
    let mut disks = disks.into_iter();
    for each in &asked.mounts {
        match each {
            wire::Mount::Share { tag, at, volume } => {
                mount_share(
                    tag,
                    at,
                    *volume,
                    asked.reopening,
                    out,
                    if volume.is_some() {
                        legacy.as_mut()
                    } else {
                        None
                    },
                )?;
            }
            wire::Mount::Disk { at, volume, .. } => {
                let (dir, made) = disks.next().expect("one opened for each");
                mount_disk(
                    at,
                    *volume,
                    dir,
                    made,
                    asked.reopening,
                    out,
                    legacy.as_mut(),
                )?;
            }
        }
    }
    // An image's config may name a directory none of its layers has, as a build leaves the
    // one its last `WORKDIR` names when no `RUN` comes after. Made once the volumes are
    // mounted, as runc makes a container's, so one under a volume's mount point is made in
    // the volume. One that cannot be made or stood in -- a file in its place, a read-only
    // volume -- leaves the agent in the root rather than failing the boot, which would leave a
    // sandbox none of whose jobs could reach its disk to put it right.
    if let Err(e) = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&asked.workdir)
        .and_then(|()| std::env::set_current_dir(&asked.workdir))
    {
        warn(format!("standing in {}: {e}; in / instead", asked.workdir));
    }
    Ok(())
}

/// The two roots used to check old image aliases, and the volumes already mounted
/// at their resolved paths.
struct LegacyMounts {
    root: File,
    image: File,
    mounted: Vec<PathBuf>,
}

struct MountTarget {
    dir: File,
    canonical: Option<PathBuf>,
    required: bool,
}

struct MountFailure {
    error: io::Error,
    required: bool,
}

impl LegacyMounts {
    fn target(&self, at: &str, out: &Out, volume: usize) -> Result<MountTarget, MountFailure> {
        match legacy_volume::resolve(&self.root, &self.image, at, &self.mounted) {
            Ok((dir, path, alias)) => Ok(MountTarget {
                dir,
                canonical: Some(path),
                required: alias,
            }),
            Err(legacy_volume::Refusal::DirectIo(error)) => Err(MountFailure {
                error,
                required: false,
            }),
            Err(legacy_volume::Refusal::AliasIo(error)) => Err(MountFailure {
                error,
                required: true,
            }),
            Err(refusal) => {
                send(
                    out,
                    &CtrlResp::MountRefused {
                        volume,
                        at: at.into(),
                        symlink: matches!(refusal, legacy_volume::Refusal::Link),
                    },
                );
                Err(MountFailure {
                    error: io::Error::other(format!("cannot verify a legacy volume at {at}")),
                    required: true,
                })
            }
        }
    }
}

/// A new sandbox requires all its volumes on its first boot. An older sandbox
/// also requires any volume it reaches through a verified image link.
fn mount_target(
    at: &str,
    out: &Out,
    volume: Option<usize>,
    reopening: bool,
    legacy: Option<&LegacyMounts>,
) -> Result<MountTarget, MountFailure> {
    match legacy {
        Some(legacy) => legacy.target(at, out, volume.expect("a legacy volume")),
        None => {
            let required = !reopening;
            volume_dir(at, out, if required { volume } else { None })
                .map(|dir| MountTarget {
                    dir,
                    canonical: None,
                    required,
                })
                .map_err(|error| MountFailure { error, required })
        }
    }
}

/// Mount an anonymous volume from its already-open directory. Only a new directory
/// inherits the ownership and mode of its target.
fn mount_disk(
    at: &str,
    volume: usize,
    dir: File,
    made: bool,
    reopening: bool,
    out: &Out,
    mut legacy: Option<&mut LegacyMounts>,
) -> io::Result<()> {
    let mounted = mount_target(at, out, Some(volume), reopening, legacy.as_deref()).and_then(
        |MountTarget {
             dir: target,
             canonical,
             required,
         }| {
            let mounted = (|| -> io::Result<()> {
                // A new one takes the mode and owner of what it is mounted over, so one
                // over `/tmp` is as writable as `/tmp` was.
                if made {
                    let over = target.metadata()?;
                    std::os::unix::fs::fchown(&dir, Some(over.uid()), Some(over.gid()))?;
                    dir.set_permissions(fs::Permissions::from_mode(over.mode() & 0o7777))?;
                }
                let source = format!("/proc/self/fd/{}", dir.as_raw_fd());
                let path = format!("/proc/self/fd/{}", target.as_raw_fd());
                mount(Some(&source), &path, None, libc::MS_BIND, None)?;
                Ok(())
            })();
            if mounted.is_ok()
                && let (Some(legacy), Some(path)) = (legacy.as_mut(), canonical)
            {
                legacy.mounted.push(path);
            }
            mounted.map_err(|error| MountFailure { error, required })
        },
    );
    let said = |e: io::Error| format!("an anonymous volume at {at}: {e}");
    match mounted {
        Ok(()) => {}
        // A first boot and an older sandbox's image alias require the volume.
        Err(MountFailure {
            error,
            required: true,
        }) => {
            return Err(io::Error::new(error.kind(), said(error)));
        }
        // A job has since put something in the way: booted without it, which
        // leaves a sandbox whose jobs can clear the way for its next boot.
        Err(MountFailure {
            error,
            required: false,
        }) => warn(format!("{}; booting without it", said(error))),
    }
    Ok(())
}

fn mount_share(
    tag: &str,
    at: &str,
    volume: Option<usize>,
    reopening: bool,
    out: &Out,
    legacy: Option<&mut LegacyMounts>,
) -> io::Result<()> {
    let MountTarget {
        dir: target,
        canonical,
        ..
    } = match mount_target(at, out, volume, reopening, legacy.as_deref()) {
        Ok(target) => target,
        Err(failure) if !tag.starts_with(wire::MOUNT_TAG) => return Err(failure.error),
        Err(MountFailure {
            error,
            required: false,
        }) => {
            // Let a job repair the mount point before the next boot.
            warn(format!(
                "a named volume at {at}: {error}; booting without it"
            ));
            return Ok(());
        }
        Err(MountFailure {
            error,
            required: true,
        }) => {
            return Err(io::Error::new(
                error.kind(),
                format!("a named volume at {at}: {error}"),
            ));
        }
    };
    let path = format!("/proc/self/fd/{}", target.as_raw_fd());
    mount(Some(tag), &path, Some("virtiofs"), 0, None)
        .map_err(|e| io::Error::new(e.kind(), format!("a share at {at}: {e}")))?;
    if let (Some(legacy), Some(path)) = (legacy, canonical) {
        legacy.mounted.push(path);
    }
    Ok(())
}

/// Say `said` of a boot that goes on without something it was asked for, in the kernel's log,
/// which `dmesg` reads in the guest: the host keeps a booting machine's console only to tell why
/// one did not start, and this agent's stderr goes nowhere.
fn warn(said: String) {
    let said = format!("<4>{}: {said}\n", env!("CARGO_BIN_NAME"));
    let _ = File::options()
        .write(true)
        .open("/dev/kmsg")
        .and_then(|mut kmsg| kmsg.write_all(said.as_bytes()));
}

/// The guest's one virtio-net interface, which the kernel names first.
const NETWORK_INTERFACE: &str = "eth0";

/// Give [`NETWORK_INTERFACE`] its v4 and v6 addresses and MTU, bring it up, and route everything
/// off the link through the gateway. Connections to a published port arrive at the guest's
/// loopback over the link, which the kernel takes as martian unless told otherwise
/// (`route_localnet`).
fn network_interface(network: &wire::GuestNetwork) -> io::Result<()> {
    fs::write(
        format!("/proc/sys/net/ipv4/conf/{NETWORK_INTERFACE}/route_localnet"),
        "1",
    )?;
    let ioctl = |fd: libc::c_int, request: libc::c_ulong, arg: *mut libc::c_void| {
        // SAFETY: each `arg` is the struct `request` takes, alive for the call.
        match unsafe { libc::ioctl(fd, request as _, arg) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    let inet = |ip: std::net::Ipv4Addr| {
        let mut addr: libc::sockaddr = unsafe { std::mem::zeroed() };
        let sin = &mut addr as *mut libc::sockaddr as *mut libc::sockaddr_in;
        // SAFETY: a `sockaddr_in` fits in a `sockaddr`, which is what it is passed as.
        unsafe {
            (*sin).sin_family = libc::AF_INET as libc::sa_family_t;
            (*sin).sin_addr.s_addr = u32::from(ip).to_be();
        }
        addr
    };
    // SAFETY: a socket, closed when `fd` drops.
    let fd = match unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) }
    {
        -1 => return Err(io::Error::last_os_error()),
        fd => unsafe { OwnedFd::from_raw_fd(fd) },
    };
    let fd = fd.as_raw_fd();

    // SAFETY: zero is an empty request, filled in below.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in req.ifr_name.iter_mut().zip(NETWORK_INTERFACE.bytes()) {
        *to = from as libc::c_char;
    }
    req.ifr_ifru.ifru_addr = inet(network.address);
    ioctl(fd, libc::SIOCSIFADDR, &mut req as *mut _ as _)?;
    let mask = u32::MAX
        .checked_shl(32 - u32::from(network.prefix))
        .unwrap_or(0);
    req.ifr_ifru.ifru_netmask = inet(mask.into());
    ioctl(fd, libc::SIOCSIFNETMASK, &mut req as *mut _ as _)?;
    req.ifr_ifru.ifru_mtu = network.mtu as libc::c_int;
    ioctl(fd, libc::SIOCSIFMTU, &mut req as *mut _ as _)?;
    ioctl(fd, libc::SIOCGIFFLAGS, &mut req as *mut _ as _)?;
    // SAFETY: `SIOCGIFFLAGS` filled in the flags.
    unsafe { req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short };
    ioctl(fd, libc::SIOCSIFFLAGS, &mut req as *mut _ as _)?;

    // SAFETY: zero is the default route to nowhere, filled in below.
    let mut route: libc::rtentry = unsafe { std::mem::zeroed() };
    route.rt_dst = inet(std::net::Ipv4Addr::UNSPECIFIED);
    route.rt_genmask = inet(std::net::Ipv4Addr::UNSPECIFIED);
    route.rt_gateway = inet(network.gateway);
    route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
    ioctl(fd, libc::SIOCADDRT, &mut route as *mut _ as _)?;

    // v6 is given by hand too, as the gateway sends no router advertisements; duplicate address
    // detection, which would hold the address back a second, finds nothing on a link of two.
    fs::write(
        format!("/proc/sys/net/ipv6/conf/{NETWORK_INTERFACE}/accept_dad"),
        "0",
    )?;
    // SAFETY: a socket, closed when `fd6` drops.
    let fd6 =
        match unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) } {
            -1 => return Err(io::Error::last_os_error()),
            fd => unsafe { OwnedFd::from_raw_fd(fd) },
        };
    let fd6 = fd6.as_raw_fd();
    let name = std::ffi::CString::new(NETWORK_INTERFACE).map_err(io::Error::other)?;
    // SAFETY: a NUL-terminated name.
    let index = match unsafe { libc::if_nametoindex(name.as_ptr()) } {
        0 => return Err(io::Error::last_os_error()),
        index => index as libc::c_int,
    };
    let mut address = libc::in6_ifreq {
        ifr6_addr: libc::in6_addr {
            s6_addr: network.address_v6.octets(),
        },
        ifr6_prefixlen: u32::from(network.prefix_v6),
        ifr6_ifindex: index,
    };
    ioctl(fd6, libc::SIOCSIFADDR, &mut address as *mut _ as _)?;
    // The kernel's `struct in6_rtmsg`, whose fields libc keeps private.
    #[repr(C)]
    struct In6Rtmsg {
        dst: libc::in6_addr,
        src: libc::in6_addr,
        gateway: libc::in6_addr,
        kind: u32,
        dst_len: u16,
        src_len: u16,
        metric: u32,
        info: libc::c_ulong,
        flags: u32,
        ifindex: libc::c_int,
    }
    let any = libc::in6_addr { s6_addr: [0; 16] };
    let mut route = In6Rtmsg {
        dst: any,
        src: any,
        gateway: libc::in6_addr {
            s6_addr: network.gateway_v6.octets(),
        },
        kind: 0,
        dst_len: 0,
        src_len: 0,
        metric: 1,
        info: 0,
        flags: u32::from(libc::RTF_UP | libc::RTF_GATEWAY),
        ifindex: index,
    };
    ioctl(fd6, libc::SIOCADDRT, &mut route as *mut _ as _)
}

/// Open one component at a time, even when creating parents. Another sandbox can change a
/// shared volume, so the mount uses the open directory too, without looking up its name again.
fn volume_dir(at: &str, out: &Out, fatal: Option<usize>) -> io::Result<File> {
    let mut dir = File::open("/")?;
    let mut parts = Path::new(at).components().peekable();
    if parts.next() != Some(std::path::Component::RootDir) {
        return Err(io::Error::other("a volume path must be absolute"));
    }
    let refuse = |symlink| {
        if let Some(volume) = fatal {
            send(
                out,
                &CtrlResp::MountRefused {
                    volume,
                    at: at.into(),
                    symlink,
                },
            );
        }
        io::Error::other(format!("cannot mount a volume at {at}"))
    };
    while let Some(part) = parts.next() {
        let std::path::Component::Normal(name) = part else {
            return Err(io::Error::other("invalid volume path"));
        };
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name);
        let open = || {
            File::options()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
                .open(&path)
        };
        dir = match open() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Err(e) = fs::create_dir(&path)
                    && e.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(e);
                }
                open()
            }
            opened => opened,
        }
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                refuse(true)
            } else {
                e
            }
        })?;
        let meta = dir.metadata()?;
        if meta.is_symlink() {
            return Err(refuse(true));
        }
        if !meta.is_dir() {
            return Err(io::Error::from_raw_os_error(if parts.peek().is_some() {
                libc::ENOTDIR
            } else {
                libc::EEXIST
            }));
        }
    }
    let mut stat = std::mem::MaybeUninit::<libc::statx>::uninit();
    // SAFETY: AT_EMPTY_PATH selects the open directory. statx fills stat on success.
    if unsafe {
        libc::statx(
            dir.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_BASIC_STATS,
            stat.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statx succeeded.
    if unsafe { stat.assume_init() }.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0 {
        return Err(refuse(false));
    }
    Ok(dir)
}

/// `mount(2)`, its failure naming what was being mounted where.
fn mount(
    source: Option<&str>,
    at: &str,
    fstype: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let c = |s: Option<&str>| {
        s.map(|s| std::ffi::CString::new(s).map_err(io::Error::other))
            .transpose()
    };
    let (source_c, at_c, fstype_c, data_c) =
        (c(source)?, c(Some(at))?.unwrap(), c(fstype)?, c(data)?);
    let ptr = |s: &Option<std::ffi::CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
    // SAFETY: each pointer is null or a string that lives until the call returns.
    let mounted = unsafe {
        libc::mount(
            ptr(&source_c),
            at_c.as_ptr(),
            ptr(&fstype_c),
            flags,
            ptr(&data_c).cast(),
        )
    };
    if mounted == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    Err(io::Error::new(
        e.kind(),
        format!("mounting {} at {at}: {e}", source.unwrap_or("-")),
    ))
}

/// When the machine has a GPU, put `/alib`'s libraries for the image's C library on
/// `LD_LIBRARY_PATH`, after whatever the image set, and venus as the Vulkan driver when the
/// image names none. Without a GPU there is no driver to give, and `/alib`'s loader, searched
/// before the image's own directories, would only shadow a loader the image brings, such as
/// lavapipe's. Nothing without an `/alib`.
///
/// On glibc the 32-bit libraries go after the 64-bit ones, and both manifests are named: each
/// program takes its own. The dynamic linker passes over a library of the other width and looks
/// on down the path, and the loader opens only the manifest whose `library_arch` is its own.
/// Without them a 32-bit program, such as a 32-bit Windows game under Proton, would be left
/// with no Vulkan driver at all, since the one named is 64-bit.
///
/// # Safety
///
/// Changes this process's environment: only while it has one thread.
unsafe fn alib_env() {
    let gpu = fs::read_dir("/dev/dri").is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
    });
    if !gpu {
        return;
    }
    // The C library `/bin/sh` runs on, by the dynamic linker it names, rather than whether one
    // is installed: an image on glibc may have musl beside it.
    let musl = fs::read("/bin/sh").is_ok_and(|sh| sh.windows(8).any(|w| w == b"ld-musl-"));
    let dir = if musl { ALIB_MUSL } else { ALIB_GLIBC };
    if !Path::new(dir).is_dir() {
        return;
    }
    let mut dirs = vec![dir];
    if !musl && Path::new(ALIB_GLIBC32).is_dir() {
        dirs.push(ALIB_GLIBC32);
    }
    let ours = dirs.join(":");
    let path = match std::env::var("LD_LIBRARY_PATH") {
        Ok(set) if !set.is_empty() => format!("{set}:{ours}"),
        _ => ours,
    };
    let named = ["VK_DRIVER_FILES", "VK_ICD_FILENAMES"]
        .iter()
        .any(|var| std::env::var_os(var).is_some());
    // SAFETY: the caller's.
    unsafe {
        std::env::set_var("LD_LIBRARY_PATH", path);
        if !named {
            // Both names: loaders built before 1.3.207 read only the second.
            let icd = dirs
                .iter()
                .map(|dir| format!("{dir}/{ALIB_ICD}"))
                .collect::<Vec<_>>()
                .join(":");
            std::env::set_var("VK_DRIVER_FILES", &icd);
            std::env::set_var("VK_ICD_FILENAMES", &icd);
        }
    }
}

fn serve() -> io::Result<()> {
    // One descriptor, split in two: the driver allows a single opener per port.
    let mut input = File::options()
        .read(true)
        .write(true)
        .open(find(PORT_NAME)?)?;
    let out: Out = Arc::new(Mutex::new(input.try_clone()?));
    // Everything before is the same for every machine of one shape: where its snapshot is taken.
    send(&out, &CtrlResp::Waiting);
    let asked = wire::recv(&mut input)?
        .ok_or_else(|| io::Error::other("the channel ended before it named a root"))?;
    renew(&asked)?;
    root(&asked, &out)?;
    // SAFETY: nothing else runs yet; the threads start below.
    unsafe { alib_env() };
    let io = File::options()
        .read(true)
        .write(true)
        .open(find(IO_PORT_NAME)?)?;
    thread::spawn(move || {
        if let Err(e) = files(io) {
            eprintln!("{}: the I/O channel: {e}", env!("CARGO_BIN_NAME"));
        }
    });

    JOBS.get_or_init(jobs_cgroup);
    thread::spawn(watch_thrashing);
    send(&out, &CtrlResp::Ready(Vec::new()));
    let stdins = Stdins::default();
    while let Some(message) = wire::recv(&mut input)? {
        match message {
            CtrlReq::Exec {
                cmd,
                stdin,
                env,
                cwd,
            } => exec(&out, &stdins, cmd, stdin, env, cwd),
            // Handed to its writer, never written here: a process not reading holds up no other.
            // Answered `Closed` at once for a process with no stdin here. An `eof` not queued
            // leaves the stdin open.
            CtrlReq::Stdin { id, seq, data, eof } => {
                let mut stdins = stdins.lock().unwrap();
                let queued = match stdins.get(&id) {
                    Some(input) => input.put(&out, id, Queued { seq, data, eof }),
                    None => {
                        send(&out, &not_written(id, seq, Taken::Closed));
                        false
                    }
                };
                if eof && queued {
                    stdins.remove(&id);
                }
            }
            // SAFETY: `kill` takes plain values; a group that is gone is an error it returns.
            CtrlReq::Signal { id, signal } => unsafe {
                libc::kill(-(id as libc::pid_t), signal);
            },
            CtrlReq::Shutdown => {
                // SAFETY: sync takes no arguments and reboot takes a plain value.
                unsafe { libc::sync() };
                send(&out, &CtrlResp::ShutdownSynced);
                unsafe { libc::reboot(libc::RB_AUTOBOOT) };
            }
            // On a thread of its own, so the agent answers pings while a sync takes a while.
            CtrlReq::Sync => {
                let out = Arc::clone(&out);
                thread::spawn(move || {
                    // SAFETY: `sync` takes nothing.
                    unsafe { libc::sync() };
                    send(&out, &CtrlResp::Synced);
                });
            }
            CtrlReq::Ping => send(&out, &CtrlResp::Pong),
            CtrlReq::Memory => say_memory(&out),
        }
    }
    Ok(())
}

/// How long a port is waited for. The host adds and names each port once the guest's driver
/// asks, so on a busy host a port can still be unnamed when this agent first looks.
const PORT_WAIT: Duration = Duration::from_secs(10);

/// The virtio-console port named `name`, waited for up to [`PORT_WAIT`].
fn find(name: &str) -> io::Result<PathBuf> {
    find_in(
        Path::new("/dev"),
        Path::new("/sys/class/virtio-ports"),
        name,
        PORT_WAIT,
    )
}

/// The port named `name` in `ports`, sysfs's class of them, as its device under `dev`: looked
/// for again until `wait` has passed.
fn find_in(dev: &Path, ports: &Path, name: &str, wait: Duration) -> io::Result<PathBuf> {
    let until = Instant::now() + wait;
    loop {
        let by_name = dev.join("virtio-ports").join(name);
        if by_name.exists() {
            return Ok(by_name);
        }
        // Absent, or not yet named: the port has not come yet. The class unread is said once
        // the wait is over, as the likelier cause.
        let unread = match fs::read_dir(ports) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let named = fs::read_to_string(entry.path().join("name")).unwrap_or_default();
                    if named.trim() == name {
                        return Ok(dev.join(entry.file_name()));
                    }
                }
                None
            }
            Err(e) => Some(e),
        };
        if Instant::now() >= until {
            let why = unread
                .map(|e| format!(": {}: {e}", ports.display()))
                .unwrap_or_default();
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no virtio-console port named `{name}` after {wait:?}{why}"),
            ));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Start `cmd` in a process group of its own, its stdin a pipe if `stdin`, answer the host with
/// its pid -- before anything it writes, which goes after -- and send how it ended once it has.
fn exec(
    out: &Out,
    stdins: &Stdins,
    cmd: Vec<String>,
    stdin: bool,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
) {
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .envs(env)
        .stdin(if stdin { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // Made first, so a caller names one without a command before to make it; a directory that
    // cannot be made is why the process did not start, not its command.
    if let Some(cwd) = &cwd {
        if let Err(e) = fs::create_dir_all(cwd) {
            send(out, &CtrlResp::Started(Err(format!("{cwd}: {e}"))));
            return;
        }
        command.current_dir(cwd);
    }
    let cgroup = in_jobs(&mut command);
    let started = command.spawn();
    // Its process is in it, or never will be: the descriptor that put it there is done.
    let cgroup = cgroup.map(|(_, own)| own);
    let mut child = match started {
        Ok(child) => child,
        Err(e) => {
            if let Some(own) = cgroup {
                GROUPS.remove(own);
            }
            send(out, &CtrlResp::Started(Err(format!("{}: {e}", cmd[0]))));
            return;
        }
    };
    let id = child.id();
    if let Some(own) = cgroup.as_ref().filter(|_| JOB_MEMORY.get().is_some()) {
        WATCHED.add(own.clone());
    }
    // Its stdin taken before its start is said, so that a write the host sends at once finds it.
    if let Some(pipe) = child.stdin.take() {
        stdins
            .lock()
            .unwrap()
            .insert(id, Input::start(out, id, pipe));
    }
    send(out, &CtrlResp::Started(Ok(id)));

    let (read, all_read) = std::sync::mpsc::channel();
    let stdout = Piped::start(
        out,
        child.stdout.take().map(OwnedFd::from),
        read.clone(),
        move |line| CtrlResp::Stdout { id, line },
    );
    let stderr = Piped::start(
        out,
        child.stderr.take().map(OwnedFd::from),
        read,
        move |line| CtrlResp::Stderr { id, line },
    );
    let (out, stdins) = (Arc::clone(out), Arc::clone(stdins));
    thread::spawn(move || {
        // It ends when its process does -- not when its output does, which a program it left
        // running in the background (`server &`) holds open for as long as that runs. What it
        // wrote before it ended is said first, so its end is the last thing said of it: each
        // pipe read up to what was in it as the process ended, or to its end if sooner.
        let code = code(&mut child);
        // Killed, and the kernel's OOM killer killed in its cgroup, or it was killed for
        // thrashing at its limit: its memory ran out. Read before the cgroup goes.
        let starved = cgroup.as_ref().and_then(|own| WATCHED.remove(own));
        let starved = starved.is_some_and(|thrash| thrash.killed);
        let oom =
            code == 128 + libc::SIGKILL && (starved || cgroup.as_deref().is_some_and(oom_killed));
        // Its cgroup gone with it, unless a program it left running is in it still.
        if let Some(own) = cgroup {
            GROUPS.remove(own);
        }
        // Its stdin, if still open, closed once what is queued is: no process reads it.
        drop(stdins.lock().unwrap().remove(&id));
        stdout.exited();
        stderr.exited();
        for _ in 0..2 {
            if all_read.recv().is_err() {
                break;
            }
        }
        send(&out, &CtrlResp::Exited { id, code, oom });
    });
}

/// One of a process's pipes, read on a thread of its own: each line sent up to what was in it
/// when its process ended, and what comes after -- a background program's -- read and dropped,
/// so that a program writing to it is never held up by a full pipe.
struct Piped {
    /// The pipe, held here too so that [`exited`](Piped::exited) asks about it and no
    /// descriptor that took its number after its thread let go.
    pipe: Option<Arc<File>>,
    /// Written a byte by [`exited`](Piped::exited), to wake its thread from waiting on the pipe.
    wake: Option<File>,
    /// What has been read, and once its process has ended, what was in the pipe by then: read
    /// under the lock, so the two are counted alike.
    count: Arc<Mutex<Count>>,
}

#[derive(Default)]
struct Count {
    read: u64,
    until: Option<u64>,
}

impl Piped {
    fn start(
        out: &Out,
        pipe: Option<OwnedFd>,
        read: std::sync::mpsc::Sender<()>,
        wrapped: impl Fn(String) -> CtrlResp + Send + 'static,
    ) -> Self {
        let count = Arc::new(Mutex::new(Count::default()));
        let Some(pipe) = pipe else {
            let _ = read.send(());
            return Self {
                pipe: None,
                wake: None,
                count,
            };
        };
        let (mut woken, wake) = wake_pipe().map_or((None, None), |(r, w)| (Some(r), Some(w)));
        let pipe = Arc::new(File::from(pipe));
        let (out, counted, reading) = (Arc::clone(out), Arc::clone(&count), Arc::clone(&pipe));
        thread::spawn(move || {
            // Each read's lines said together, in as few writes as the device takes: each write
            // costs the machine an exit to its host, dear under nested virtualization.
            let say = |lines: &mut Vec<Vec<u8>>| {
                if lines.is_empty() {
                    return;
                }
                let messages: Vec<CtrlResp> = lines
                    .iter()
                    .map(|line| wrapped(String::from_utf8_lossy(line).into_owned()))
                    .collect();
                let _ = wire::send_all(&mut *out.lock().unwrap(), &messages);
                lines.clear();
            };
            let mut said: Vec<Vec<u8>> = Vec::new();
            let mut line = Vec::new();
            let mut chunk = vec![0u8; 64 << 10];
            let mut told = Some(read);
            loop {
                let caught_up = {
                    let count = counted.lock().unwrap();
                    count.until.is_some_and(|until| count.read >= until)
                };
                if caught_up && let Some(told) = told.take() {
                    if !line.is_empty() {
                        said.push(std::mem::take(&mut line));
                    }
                    say(&mut said);
                    let _ = told.send(());
                    // Nothing waits on the wake past this: its descriptor given back.
                    woken = None;
                }
                // Until its process has ended, the pipe or the wake, whichever comes first; after,
                // the pipe alone, read only to be dropped.
                if told.is_some() && !readable(reading.as_raw_fd(), woken.as_ref()) {
                    continue;
                }
                // How much was read, and how much of it was in the pipe when its process ended.
                let (n, own) = {
                    let mut count = counted.lock().unwrap();
                    match (&*reading).read(&mut chunk) {
                        Ok(0) | Err(_) => (0, 0),
                        Ok(n) => {
                            let before = count.read;
                            count.read += n as u64;
                            let own = count.until.map_or(n as u64, |until| {
                                until.saturating_sub(before).min(n as u64)
                            });
                            (n, own as usize)
                        }
                    }
                };
                if n == 0 {
                    if let Some(told) = told {
                        if !line.is_empty() {
                            said.push(std::mem::take(&mut line));
                        }
                        say(&mut said);
                        let _ = told.send(());
                    }
                    return;
                }
                // Past its process's end, it is a background program's: dropped.
                if told.is_none() {
                    continue;
                }
                let mut rest = &chunk[..own];
                while let Some(at) = rest.iter().position(|b| *b == b'\n') {
                    line.extend_from_slice(&rest[..at]);
                    said.push(std::mem::take(&mut line));
                    rest = &rest[at + 1..];
                }
                line.extend_from_slice(rest);
                // One longer than [`LINE_LIMIT`] goes as several.
                while line.len() as u64 >= LINE_LIMIT {
                    said.push(line.drain(..LINE_LIMIT as usize).collect());
                }
                say(&mut said);
            }
        });
        Self {
            pipe: Some(pipe),
            wake,
            count,
        }
    }

    /// Its process has ended: what is in the pipe now is the last of what it wrote, as far as
    /// the agent can tell -- a program it left running may have written there since it ended.
    fn exited(&self) {
        let mut count = self.count.lock().unwrap();
        let waiting = self.pipe.as_ref().map_or(0, |pipe| {
            let mut n: libc::c_int = 0;
            // SAFETY: a descriptor `pipe` holds open, and an int.
            match unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut n) } {
                0 => n.max(0) as u64,
                _ => 0,
            }
        });
        count.until = Some(count.read + waiting);
        if let Some(mut wake) = self.wake.as_ref() {
            let _ = wake.write_all(&[0]);
        }
    }
}

/// A pipe to wake a [`Piped`]'s thread with: its reading end, then its writing end, neither
/// inherited by a command.
fn wake_pipe() -> io::Result<(File, File)> {
    let mut fds = [0; 2];
    // SAFETY: two ints for `pipe2` to fill.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: two descriptors just made, owned by nothing else.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

/// Waits for `fd` to have something to read, or to have ended, or for `woken` to be: whether
/// `fd` is ready. What woke `woken` is taken from it. Without one -- the guest out of
/// descriptors -- a tenth of a second at most, so that its process ending is still seen.
fn readable(fd: i32, woken: Option<&File>) -> bool {
    let pollfd = |fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut polled = [pollfd(fd), pollfd(woken.map_or(-1, |w| w.as_raw_fd()))];
    let bound = if woken.is_some() { -1 } else { 100 };
    // SAFETY: two `pollfd`s of descriptors held open, or of -1, which `poll` passes over.
    if unsafe { libc::poll(polled.as_mut_ptr(), 2, bound) } <= 0 {
        return false;
    }
    if polled[1].revents != 0
        && let Some(mut woken) = woken
    {
        let _ = woken.read(&mut [0; 8]);
    }
    polled[0].revents != 0
}

/// How `child` ended: its exit code, `128 + signal` for one a signal ended.
fn code(child: &mut Child) -> i32 {
    match child.wait() {
        Ok(status) => status
            .code()
            .or(status.signal().map(|signal| 128 + signal))
            .unwrap_or(-1),
        Err(_) => -1,
    }
}

/// Tell the host `message`. A port that will not take it is a host that is gone, which hears
/// nothing more either way.
fn send(out: &Out, message: &CtrlResp) {
    let _ = wire::send(&mut *out.lock().unwrap(), message);
}

/// Do what the host asks of the files on `port`, each request answered before the next is read,
/// until it stops asking.
fn files(mut port: File) -> io::Result<()> {
    while let Some(request) = wire::recv::<IoReq>(&mut port)? {
        let data = match request {
            IoReq::Write { .. } => wire::recv_data(&mut port)?,
            _ => Vec::new(),
        };
        let mut read = Vec::new();
        let answer = file_io(request, &data, &mut read).unwrap_or_else(IoResp::Failed);
        if matches!(answer, IoResp::Entries(_) | IoResp::Tagged(_)) {
            send_listing(&mut port, &answer, &read)?;
            continue;
        }
        wire::send(&mut port, &answer)?;
        if answer == IoResp::Data {
            wire::send_data(&mut port, &read)?;
        }
    }
    Ok(())
}

/// A listing can outgrow one frame. Send a refusal in its place so the next
/// request still starts on a frame boundary.
fn send_listing(port: &mut impl io::Write, answer: &IoResp, digests: &[u8]) -> io::Result<()> {
    let bytes = serde_json::to_vec(answer).map_err(io::Error::other)?;
    if bytes.len() > wire::MAX_FRAME {
        let failure = IoFailure::Other("directory listing too large".into());
        wire::send(port, &IoResp::Failed(failure))
    } else {
        wire::send_data(port, &bytes)?;
        if matches!(answer, IoResp::Tagged(_)) {
            wire::send_data(port, digests)?;
        }
        Ok(())
    }
}

/// Do `request`, with `data` to write, and put what it read in `read`.
fn file_io(request: IoReq, data: &[u8], read: &mut Vec<u8>) -> Result<IoResp, IoFailure> {
    match request {
        IoReq::Stat { path, tag } => {
            let path = shown(&path)?;
            let meta = fs::symlink_metadata(&path).map_err(failed)?;
            described(&path, meta, tag, None).map(IoResp::Meta)
        }
        IoReq::ReadDir { path, tag } => {
            let path = shown(&path)?;
            let at_root = path == Path::new("/");
            let mut entries = Vec::new();
            // Hash hard links once per listing. No tag survives into another request.
            let mut links = HashMap::new();
            for entry in fs::read_dir(&path).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if at_root && HIDDEN.contains(&name.as_str()) {
                    continue;
                }
                // Not followed: a link is left out, whatever it points at.
                if let Ok(meta) = entry.metadata() {
                    match described(&entry.path(), meta, tag, Some(&mut links)) {
                        Ok(mut meta) => {
                            // Keep the listing within its original frame budget. Each
                            // 32-byte digest costs less than its entry in the first frame.
                            if let Some(digest) = meta.digest.take() {
                                read.extend_from_slice(&digest);
                            }
                            entries.push((name, meta));
                        }
                        Err(IoFailure::NotFound) => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok(if read.is_empty() {
                IoResp::Entries(entries)
            } else {
                IoResp::Tagged(entries)
            })
        }
        IoReq::Read { path, offset, len } => {
            let mut file = open_file(
                &shown(&path)?,
                File::options().read(true),
                IoFailure::NotFound,
            )?;
            file.seek(SeekFrom::Start(offset)).map_err(failed)?;
            file.take(len.min(MAX_DATA as u64))
                .read_to_end(read)
                .map_err(failed)?;
            Ok(IoResp::Data)
        }
        IoReq::Write { path, offset } => {
            let mut file = open_file(
                &shown(&path)?,
                File::options().write(true).create(true),
                IoFailure::Forbidden,
            )?;
            match offset {
                Some(offset) => file.seek(SeekFrom::Start(offset)).map(drop),
                None => file.set_len(0),
            }
            .map_err(failed)?;
            file.write_all(data).map_err(failed)?;
            Ok(IoResp::Done)
        }
        IoReq::CreateDir { path } => {
            fs::create_dir(shown(&path)?).map_err(failed)?;
            Ok(IoResp::Done)
        }
        IoReq::Remove { path } => {
            let path = below_root(&path)?;
            match fs::symlink_metadata(&path).map_err(failed)? {
                meta if meta.is_dir() => fs::remove_dir_all(&path),
                meta if meta.is_file() => fs::remove_file(&path),
                _ => return Err(IoFailure::NotFound),
            }
            .map_err(failed)?;
            Ok(IoResp::Done)
        }
        IoReq::Rename { from, to, keep } => {
            let (from, to) = (below_root(&from)?, below_root(&to)?);
            let meta = fs::symlink_metadata(&from).map_err(failed)?;
            if !meta.is_file() && !meta.is_dir() {
                return Err(IoFailure::NotFound);
            }
            if keep
                && let Ok(there) = fs::symlink_metadata(&to)
                && there.is_file()
            {
                fs::set_permissions(&from, fs::Permissions::from_mode(there.mode()))
                    .map_err(failed)?;
                std::os::unix::fs::lchown(&from, Some(there.uid()), Some(there.gid()))
                    .map_err(failed)?;
            }
            fs::rename(&from, &to).map_err(failed)?;
            Ok(IoResp::Done)
        }
        IoReq::Copy { from, to } => {
            let mut from = open_file(
                &shown(&from)?,
                File::options().read(true),
                IoFailure::NotFound,
            )?;
            let mut to = open_file(
                &below_root(&to)?,
                File::options().write(true).create(true),
                IoFailure::Forbidden,
            )?;
            let (source, there) = (
                from.metadata().map_err(failed)?,
                to.metadata().map_err(failed)?,
            );
            if (source.dev(), source.ino()) == (there.dev(), there.ino()) {
                return Err(IoFailure::Forbidden);
            }
            to.set_len(0).map_err(failed)?;
            io::copy(&mut from, &mut to).map_err(failed)?;
            to.set_permissions(source.permissions()).map_err(failed)?;
            Ok(IoResp::Done)
        }
    }
}

/// `path` as the guest names it, refused where it leads anywhere the host is not shown: it is
/// absolute, and steps neither up nor into a hidden directory.
fn shown(path: &str) -> Result<PathBuf, IoFailure> {
    let Some(rest) = path.strip_prefix('/') else {
        return Err(IoFailure::Forbidden);
    };
    let mut shown = PathBuf::from("/");
    for (i, part) in rest.split('/').filter(|part| !part.is_empty()).enumerate() {
        if matches!(part, "." | "..") || part.contains('\0') {
            return Err(IoFailure::Forbidden);
        }
        if i == 0 && HIDDEN.contains(&part) {
            return Err(IoFailure::NotFound);
        }
        shown.push(part);
    }
    Ok(shown)
}

/// [`shown`], and not the root, which is neither removed nor moved.
fn below_root(path: &str) -> Result<PathBuf, IoFailure> {
    let path = shown(path)?;
    match path == Path::new("/") {
        true => Err(IoFailure::Forbidden),
        false => Ok(path),
    }
}

/// The file at `path` opened with `options`, not followed, and refused with `other` unless it
/// is a regular one.
///
/// Opened without blocking and only then checked, so a pipe or a device the guest made there
/// is neither waited on nor written: `open` would wait for a pipe's other end for good.
fn open_file(
    path: &Path,
    options: &mut fs::OpenOptions,
    other: IoFailure,
) -> Result<File, IoFailure> {
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            // A pipe with no reader, or a device with nothing behind it.
            Some(libc::ENXIO | libc::ENODEV) => other.clone(),
            _ => failed(e),
        })?;
    let meta = file.metadata().map_err(failed)?;
    if meta.is_dir() {
        return Err(IoFailure::IsADirectory);
    }
    if !meta.is_file() {
        return Err(other);
    }
    // SAFETY: `fcntl` takes the descriptor `file` holds open, and plain flags.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) } == -1 {
        return Err(failed(io::Error::last_os_error()));
    }
    Ok(file)
}

/// What `meta` is, if it is a file or a directory.
fn described(
    path: &Path,
    mut meta: fs::Metadata,
    tag: bool,
    links: Option<&mut HashMap<(u64, u64), IoMeta>>,
) -> Result<IoMeta, IoFailure> {
    if !meta.is_file() && !meta.is_dir() {
        return Err(IoFailure::NotFound);
    }
    let mut save = None;
    // Two writes of the same length can share a guest clock tick, even in place.
    // Read at most the observed length so a writer appending cannot keep us here.
    let digest = if tag && meta.is_file() {
        let file = open_file(path, File::options().read(true), IoFailure::NotFound)?;
        meta = file.metadata().map_err(failed)?;
        if let Some(links) = links.filter(|_| meta.nlink() > 1) {
            match links.entry((meta.dev(), meta.ino())) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    return Ok(entry.get().clone());
                }
                std::collections::hash_map::Entry::Vacant(entry) => save = Some(entry),
            }
        }
        Some(content_tag(&file, meta.len()).map_err(failed)?)
    } else {
        None
    };
    let description = IoMeta {
        digest,
        is_dir: meta.is_dir(),
        len: if meta.is_dir() { 0 } else { meta.len() },
        modified: meta
            .modified()
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok()),
    };
    if let Some(entry) = save {
        entry.insert(description.clone());
    }
    Ok(description)
}

/// Hash the length and each nonzero block with its offset. A hole and the same
/// bytes written as zeros agree, even when the filesystem reports no holes.
fn content_tag(file: &File, len: u64) -> io::Result<[u8; 32]> {
    const BLOCK: u64 = 64 * 1024;
    let mut digest = Sha256::new();
    digest.update(len.to_be_bytes());
    let mut buffer = vec![0; len.min(BLOCK) as usize];
    let mut at = 0;
    while at < len {
        let chunk = &mut buffer[..(len - at).min(BLOCK) as usize];
        file.read_exact_at(chunk, at)?;
        if chunk.iter().any(|&byte| byte != 0) {
            digest.update(at.to_be_bytes());
            digest.update(chunk);
        } else if at + BLOCK < len {
            // SAFETY: this file is open, and read_exact_at ignores the seek position.
            let data = unsafe { libc::lseek(file.as_raw_fd(), (at + BLOCK) as _, libc::SEEK_DATA) };
            if data >= 0 {
                at = data as u64 / BLOCK * BLOCK;
                continue;
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ENXIO) => break,
                Some(libc::EINVAL) => {}
                _ => return Err(e),
            }
        }
        at += BLOCK;
    }
    Ok(digest.finalize().into())
}

/// What failing with `e` is told as. A link at the end of a path, which `O_NOFOLLOW` will not
/// open, is one the host is not shown.
fn failed(e: io::Error) -> IoFailure {
    if e.raw_os_error() == Some(libc::ELOOP) {
        return IoFailure::Forbidden;
    }
    match e.kind() {
        io::ErrorKind::NotFound => IoFailure::NotFound,
        io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty => IoFailure::Exists,
        io::ErrorKind::NotADirectory => IoFailure::NotADirectory,
        io::ErrorKind::IsADirectory => IoFailure::IsADirectory,
        io::ErrorKind::PermissionDenied
        | io::ErrorKind::ReadOnlyFilesystem
        | io::ErrorKind::CrossesDevices
        | io::ErrorKind::InvalidInput => IoFailure::Forbidden,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => IoFailure::Full,
        _ => IoFailure::Other(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of the test's own, standing in for `/dev` and sysfs.
    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("virtx-guest-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_files_tag_depends_on_the_bytes_and_their_positions_not_the_holes() {
        let dir = scratch("tags");
        let path = dir.join("file");
        let file = File::create_new(&path).unwrap();
        let len = 4 * 65536 + 1;
        file.set_len(len).unwrap();
        let tag = || content_tag(&file, len).unwrap();
        let holes = tag();
        file.write_all_at(b"x", len - 1).unwrap();
        let last = tag();
        assert_ne!(holes, last);
        file.write_all_at(&vec![0; len as usize], 0).unwrap();
        assert_eq!(tag(), holes);
        file.write_all_at(b"x", 65536).unwrap();
        let first = tag();
        file.write_all_at(b"\0", 65536).unwrap();
        file.write_all_at(b"x", 2 * 65536).unwrap();
        assert_ne!(tag(), first);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hard_links_share_one_description_only_within_a_listing() {
        let dir = scratch("links");
        let a = dir.join("a");
        let b = dir.join("b");
        fs::write(&a, "one").unwrap();
        fs::hard_link(&a, &b).unwrap();
        let describe = |path: &Path, links: &mut HashMap<_, _>| {
            described(path, path.metadata().unwrap(), true, Some(links)).unwrap()
        };
        let mut links = HashMap::new();
        let first = describe(&a, &mut links);
        fs::write(&b, "longer").unwrap();
        assert_eq!(describe(&b, &mut links), first);
        assert_ne!(describe(&b, &mut HashMap::new()).digest, first.digest);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_oversized_listing_leaves_the_next_reply_readable() {
        for tagged in [false, true] {
            let mut port = Vec::new();
            let meta = IoMeta {
                is_dir: false,
                len: 0,
                modified: None,
                digest: None,
            };
            let entries = vec![("a".repeat(wire::MAX_FRAME), meta)];
            if tagged {
                send_listing(&mut port, &IoResp::Tagged(entries), &[0; 32]).unwrap();
            } else {
                send_listing(&mut port, &IoResp::Entries(entries), &[]).unwrap();
            }
            wire::send(&mut port, &IoResp::Done).unwrap();
            let mut input = port.as_slice();
            assert!(matches!(
                wire::recv(&mut input).unwrap(),
                Some(IoResp::Failed(_))
            ));
            assert_eq!(wire::recv(&mut input).unwrap(), Some(IoResp::Done));
        }
    }

    #[test]
    fn a_first_boot_retry_refuses_an_anonymous_volume_blocked_by_a_file() {
        let dir = scratch("retry-mount");
        let at = dir.join("file");
        fs::write(&at, b"not a mount directory").unwrap();
        let at = at.to_str().unwrap();
        let out = Arc::new(Mutex::new(File::create(dir.join("control")).unwrap()));
        let source = || File::open(&dir).unwrap();
        let failed = mount_disk(at, 0, source(), false, false, &out, None).unwrap_err();
        assert!(failed.to_string().contains(at));
        mount_disk(at, 0, source(), false, true, &out, None).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_legacy_boot_skips_both_volumes_when_a_file_blocks_a_direct_path() {
        let dir = scratch("legacy-direct-blocked");
        let guest = dir.join("guest");
        let image = dir.join("image");
        fs::create_dir(&guest).unwrap();
        fs::create_dir(&image).unwrap();
        fs::write(guest.join("blocked"), b"ordinary file").unwrap();
        let mut legacy = LegacyMounts {
            root: File::open(&guest).unwrap(),
            image: File::open(image).unwrap(),
            mounted: Vec::new(),
        };
        let control = dir.join("control");
        let out = Arc::new(Mutex::new(File::create(&control).unwrap()));
        let tag = format!("{}0", wire::MOUNT_TAG);
        let at = "/blocked";
        assert!(mount_share(&tag, at, Some(0), true, &out, Some(&mut legacy)).is_ok());
        assert!(
            mount_disk(
                at,
                1,
                File::open(&dir).unwrap(),
                false,
                true,
                &out,
                Some(&mut legacy)
            )
            .is_ok()
        );
        assert!(legacy.mounted.is_empty());
        assert_eq!(fs::metadata(control).unwrap().len(), 0);
        assert_eq!(fs::read(guest.join("blocked")).unwrap(), b"ordinary file");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_legacy_boot_refuses_both_volumes_at_an_unverified_link() {
        let dir = scratch("legacy-refusal");
        let guest = dir.join("guest");
        let image = dir.join("image");
        fs::create_dir_all(guest.join("other")).unwrap();
        fs::create_dir(&image).unwrap();
        std::os::unix::fs::symlink("/other", guest.join("alias")).unwrap();
        let mut legacy = LegacyMounts {
            root: File::open(&guest).unwrap(),
            image: File::open(image).unwrap(),
            mounted: Vec::new(),
        };
        let control = dir.join("control");
        let out = Arc::new(Mutex::new(File::create(&control).unwrap()));
        let at = "/alias";
        let tag = format!("{}0", wire::MOUNT_TAG);
        assert!(mount_share(&tag, at, Some(0), true, &out, Some(&mut legacy)).is_err());
        assert!(
            mount_disk(
                at,
                1,
                File::open(&dir).unwrap(),
                false,
                true,
                &out,
                Some(&mut legacy)
            )
            .is_err()
        );
        assert!(legacy.mounted.is_empty());

        let mut control = File::open(control).unwrap();
        for volume in [0, 1] {
            assert_eq!(
                wire::recv::<CtrlResp>(&mut control).unwrap(),
                Some(CtrlResp::MountRefused {
                    volume,
                    at: at.into(),
                    symlink: true
                })
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_uncreatable_directory_only_skips_a_named_share_on_reopen() {
        let dir = scratch("long-mount-point");
        let path = dir.join("a".repeat(256));
        let at = path.to_str().unwrap();
        let named = format!("{}0", wire::MOUNT_TAG);

        let out = Arc::new(Mutex::new(File::create(dir.join("control")).unwrap()));
        let first = mount_share(&named, at, Some(0), false, &out, None).unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::InvalidFilename);
        assert!(first.to_string().contains(at));
        let system = mount_share("system", at, None, true, &out, None).unwrap_err();
        assert_eq!(system.raw_os_error(), Some(libc::ENAMETOOLONG));
        mount_share(&named, at, Some(0), true, &out, None).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_port_named_after_the_first_look_is_found() {
        let dir = scratch("named-late");
        let (dev, ports) = (dir.join("dev"), dir.join("ports"));
        let naming = {
            let ports = ports.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                fs::create_dir_all(ports.join("vport1p1")).unwrap();
                fs::write(ports.join("vport1p1/name"), format!("{PORT_NAME}\n")).unwrap();
            })
        };
        let found = find_in(&dev, &ports, PORT_NAME, Duration::from_secs(5));
        naming.join().unwrap();
        assert_eq!(found.unwrap(), dev.join("vport1p1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_port_never_named_is_not_found_once_the_wait_is_over() {
        let dir = scratch("never-named");
        let ports = dir.join("ports");
        fs::create_dir_all(ports.join("vport1p1")).unwrap();
        fs::write(ports.join("vport1p1/name"), format!("{IO_PORT_NAME}\n")).unwrap();
        let found = find_in(
            &dir.join("dev"),
            &ports,
            PORT_NAME,
            Duration::from_millis(50),
        );
        assert_eq!(found.unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_class_never_there_is_named_once_the_wait_is_over() {
        let dir = scratch("no-class");
        let ports = dir.join("ports");
        let found = find_in(
            &dir.join("dev"),
            &ports,
            PORT_NAME,
            Duration::from_millis(50),
        );
        let said = found.unwrap_err().to_string();
        assert!(said.contains(&ports.display().to_string()), "{said}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_command_leaves_an_empty_cgroup_until_its_oom_count_is_read() {
        let jobs = scratch("oom");
        let groups = JobGroups::default();
        let own = groups.create(&jobs).unwrap();
        // The process has exited. An empty cgroup can be removed even with memory.events in it.
        groups.create(&jobs).unwrap();
        assert!(own.is_dir());
        groups.remove(own.clone());
        assert!(!own.exists());
        fs::remove_dir_all(jobs).unwrap();
    }

    #[test]
    fn a_cgroup_held_at_exit_is_removed_by_a_later_command_once_empty() {
        let jobs = scratch("held");
        let groups = JobGroups::default();
        let own = groups.create(&jobs).unwrap();
        let held = own.join("held");
        File::create(&held).unwrap();
        groups.remove(own.clone());
        groups.create(&jobs).unwrap();
        fs::remove_file(held).unwrap();
        groups.create(&jobs).unwrap();
        assert!(!own.exists());
        fs::remove_dir_all(jobs).unwrap();
    }

    #[test]
    fn an_absolute_path_is_shown_as_it_is_and_cleaned_of_empty_parts() {
        assert_eq!(shown("/data/a.txt").unwrap(), PathBuf::from("/data/a.txt"));
        assert_eq!(
            shown("//data///a.txt").unwrap(),
            PathBuf::from("/data/a.txt")
        );
    }

    #[test]
    fn the_root_is_shown_as_the_root() {
        assert_eq!(shown("/").unwrap(), PathBuf::from("/"));
    }

    #[test]
    fn a_path_that_is_not_absolute_is_forbidden() {
        assert_eq!(shown("data/a.txt"), Err(IoFailure::Forbidden));
    }

    #[test]
    fn a_path_that_steps_in_place_or_up_is_forbidden() {
        assert_eq!(shown("/data/../etc"), Err(IoFailure::Forbidden));
        assert_eq!(shown("/data/./a"), Err(IoFailure::Forbidden));
    }

    #[test]
    fn a_path_with_a_nul_byte_is_forbidden() {
        assert_eq!(shown("/data/a\0b"), Err(IoFailure::Forbidden));
    }

    #[test]
    fn a_path_in_a_hidden_top_level_directory_is_not_found() {
        assert_eq!(shown("/proc/1"), Err(IoFailure::NotFound));
        assert_eq!(shown("/sys"), Err(IoFailure::NotFound));
        assert_eq!(shown("/dev/null"), Err(IoFailure::NotFound));
    }

    #[test]
    fn a_hidden_directory_behind_empty_parts_is_not_found() {
        assert_eq!(shown("//proc/1"), Err(IoFailure::NotFound));
    }

    #[test]
    fn a_hidden_name_below_the_top_level_is_shown() {
        assert_eq!(shown("/data/proc").unwrap(), PathBuf::from("/data/proc"));
    }

    #[test]
    fn the_root_is_neither_removed_nor_moved() {
        assert_eq!(below_root("/"), Err(IoFailure::Forbidden));
    }

    #[test]
    fn the_root_behind_empty_parts_is_neither_removed_nor_moved() {
        assert_eq!(below_root("//"), Err(IoFailure::Forbidden));
    }

    #[test]
    fn a_path_below_the_root_comes_through_as_it_is() {
        assert_eq!(below_root("/tmp"), Ok(PathBuf::from("/tmp")));
    }

    #[test]
    fn the_refusals_of_shown_come_through_as_they_are() {
        assert_eq!(below_root("data/a.txt"), Err(IoFailure::Forbidden));
        assert_eq!(below_root("/data/../etc"), Err(IoFailure::Forbidden));
        assert_eq!(below_root("/sys"), Err(IoFailure::NotFound));
    }

    /// The guest's memory is `/proc/meminfo`'s as the kernel writes it, each field by its whole
    /// name, in bytes: used is all there is less what programs can have, so the page cache,
    /// which the kernel gives back for them, is not used.
    #[test]
    fn the_memory_used_is_all_there_is_less_what_programs_can_have() {
        let meminfo = "MemTotalx:  9 kB\nMemTotal:        1004000 kB\nMemFree:          100000 kB\n\
                       MemAvailable:     804000 kB\nCached:           700000 kB\n";
        assert_eq!(memory_of(meminfo), Some((1_004_000 * 1024, 200_000 * 1024)));
        assert_eq!(memory_of("MemTotal: 1000 kB\nMemFree: 10 kB\n"), None);
    }

    const WATCH_TIMEOUT: Duration = Duration::from_secs(60);

    /// Waits until the watcher has entered its wait `n` times, and has released the commands, so
    /// it is parked when this returns.
    fn parked(watched: &Watched, n: usize) {
        let deadline = Instant::now() + WATCH_TIMEOUT;
        let (entered, wake) = &watched.waits;
        let mut count = entered.lock().unwrap();
        while *count < n {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the watcher did not park");
            count = wake.wait_timeout(count, left).unwrap().0;
        }
        drop(count);
        // The watcher holds the commands until it enters its wait and releases them there, so
        // taking them now means it is in the wait, not between the check and the wait.
        drop(watched.commands.lock().unwrap());
    }

    /// Starts a watcher thread that waits for commands to look at and says the first it saw.
    fn spawn_watcher(
        watched: &Arc<Watched>,
    ) -> (
        std::sync::mpsc::Receiver<Option<PathBuf>>,
        thread::JoinHandle<()>,
    ) {
        let (looked, look) = std::sync::mpsc::channel();
        let looking = thread::spawn({
            let watched = Arc::clone(watched);
            move || {
                let commands = watched.watching();
                looked.send(commands.keys().next().cloned()).unwrap();
            }
        });
        (look, looking)
    }

    /// The watcher parks while no command runs: its look does not come back until a command is
    /// put in, however many look intervals pass, and one put in wakes it.
    #[test]
    fn the_watcher_parks_while_no_command_is_watched() {
        let watched = Arc::new(Watched::new());
        let (look, looking) = spawn_watcher(&watched);
        parked(&watched, 1);
        assert_eq!(
            look.recv_timeout(THRASH_LOOK * 2),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "the watcher looked with no command to watch"
        );
        assert_eq!(
            *watched.waits.0.lock().unwrap(),
            1,
            "the watcher woke with no command to watch"
        );
        watched.add(PathBuf::from("/a command"));
        assert_eq!(
            look.recv_timeout(WATCH_TIMEOUT).unwrap(),
            Some(PathBuf::from("/a command"))
        );
        looking.join().unwrap();
    }

    /// The map's condition decides what the watcher sees, not how many times it was notified: a
    /// wake with no command in the map leaves it parked.
    #[test]
    fn the_watcher_is_released_by_the_map_and_not_by_a_wake() {
        let watched = Arc::new(Watched::new());
        let (look, looking) = spawn_watcher(&watched);
        parked(&watched, 1);
        {
            // Held so the watcher is waiting, not between its check and its wait, when it is woken.
            let _commands = watched.commands.lock().unwrap();
            watched.wake.notify_one();
        }
        parked(&watched, 2);
        assert_eq!(
            look.recv_timeout(THRASH_LOOK),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "the watcher looked with no command to watch"
        );
        watched.add(PathBuf::from("/a command"));
        assert_eq!(
            look.recv_timeout(WATCH_TIMEOUT).unwrap(),
            Some(PathBuf::from("/a command"))
        );
        looking.join().unwrap();
    }

    /// A command added before the watcher starts is there when it looks, so it does not park.
    #[test]
    fn a_command_added_before_the_watcher_starts_is_seen_at_once() {
        let watched = Arc::new(Watched::new());
        watched.add(PathBuf::from("/a command"));
        let (look, looking) = spawn_watcher(&watched);
        assert_eq!(
            look.recv_timeout(WATCH_TIMEOUT).unwrap(),
            Some(PathBuf::from("/a command"))
        );
        assert_eq!(*watched.waits.0.lock().unwrap(), 0);
        looking.join().unwrap();
    }

    /// Once the last command is removed the watcher parks again, and a command added after it
    /// has parked wakes it again.
    #[test]
    fn the_watcher_parks_again_after_the_last_command_is_removed() {
        let watched = Arc::new(Watched::new());
        let (looked, look) = std::sync::mpsc::channel();
        thread::spawn({
            let watched = Arc::clone(&watched);
            move || {
                watched.watch(|commands| {
                    looked
                        .send(commands.keys().cloned().collect::<Vec<_>>())
                        .unwrap();
                })
            }
        });
        parked(&watched, 1);
        for (n, own) in ["/the first command", "/the second command"]
            .into_iter()
            .enumerate()
        {
            let own = PathBuf::from(own);
            watched.add(own.clone());
            assert_eq!(look.recv_timeout(WATCH_TIMEOUT).unwrap(), vec![own.clone()]);
            assert!(watched.remove(&own).is_some());
            parked(&watched, n + 2);
            // Looks sent before the removal may still be queued; the watcher is parked now, so
            // nothing it sends from here can be a look at a command.
            while look.try_recv().is_ok() {}
            assert_eq!(
                look.recv_timeout(THRASH_LOOK),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout),
                "the watcher looked with no command to watch"
            );
        }
    }

    /// While another command is watched, removing one leaves the watcher looking, not parked.
    #[test]
    fn a_second_command_keeps_the_watcher_from_parking_when_the_first_leaves() {
        let watched = Arc::new(Watched::new());
        watched.add(PathBuf::from("/the first command"));
        watched.add(PathBuf::from("/the second command"));
        let (look, looking) = spawn_watcher(&watched);
        assert_eq!(
            look.recv_timeout(WATCH_TIMEOUT).unwrap(),
            Some(PathBuf::from("/the first command"))
        );
        looking.join().unwrap();
        assert!(watched.remove(Path::new("/the first command")).is_some());
        let (look, looking) = spawn_watcher(&watched);
        assert_eq!(
            look.recv_timeout(WATCH_TIMEOUT).unwrap(),
            Some(PathBuf::from("/the second command"))
        );
        looking.join().unwrap();
        assert_eq!(*watched.waits.0.lock().unwrap(), 0);
    }
}
