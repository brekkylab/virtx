//! What each sandbox's machine uses of its host, as its own process measures it, for an embedder
//! that shows a sandbox's CPU and memory over time.
//!
//! A server that [`set_sampled`] has each sandbox's machine measure itself once it is up: every
//! [`TICK`], the time its vCPUs ran, and every window the server chose a [`Sample`] of it -- the
//! time they ran in it, the most they ran in any one second of it, the memory resident as it
//! ended and the most resident at once in it -- which reaches the server's [`set_sampled`] with
//! the sandbox it came from. A server that never says it boots its machines as before: nothing is
//! measured, and no thread wakes for it.
//!
//! The time is the vCPUs' alone, the threads libkrun names `fc_vcpu`: the process's other
//! threads -- the network's, the disks', the VMM's -- are its host's work for the guest, not the
//! guest's, and a guest that only moves bytes would read as busy with them. The memory is the
//! process's resident set, which holds the guest's memory as the guest touched it, less what its
//! balloon reported free and gave back, and libkrun's own beside it; a guest's memory in huge
//! pages is added, which the resident set does not count. That is what the sandbox costs its
//! host, not what its programs use: a guest's page cache is in it. So each sample also carries
//! the memory the guest used ([`GuestMemory`]), as its agent says it every second once asked,
//! which leaves the caches out; it is the guest's word, for showing, not for metering.
//!
//! Measured on Linux alone, from `/proc/self`; a machine elsewhere says nothing, and asks its
//! agent for nothing.

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

pub use crate::machine::wire::{GuestMemory, Sample};

/// How often a machine reads the time its vCPUs ran: the second the busiest is told by, the
/// same for every server, so that a sample's peak means one thing.
pub const TICK: Duration = Duration::from_secs(1);

/// Where what machines measure goes, with the sandbox's id and root.
type Sampled = Arc<dyn Fn(&str, &Path, Sample) + Send + Sync>;

/// How long each sample is of, and where it goes.
static SAMPLED: RwLock<Option<(Duration, Sampled)>> = RwLock::new(None);

/// Where this server's sandboxes' machines' [`Sample`]s go, each of `every` -- in whole
/// [`TICK`]s, one at the least: `sampled` with the sandbox's id and root, in the order each
/// machine measured them, from a thread of the sandbox's own, which it is not to hold. A machine
/// booted after this measures itself; one already up does not, until it boots again. Said again,
/// the last is where they go, and how long.
pub fn set_sampled(every: Duration, sampled: impl Fn(&str, &Path, Sample) + Send + Sync + 'static) {
    *SAMPLED.write().unwrap() = Some((window_of(every), Arc::new(sampled)));
}

/// `every` in whole ticks, one at the least.
fn window_of(every: Duration) -> Duration {
    let ticks = every.as_nanos() / TICK.as_nanos();
    TICK * u32::try_from(ticks).unwrap_or(u32::MAX).max(1)
}

/// The window a sandbox's machine booting now is to measure itself over; `None` for none.
pub(crate) fn wanted() -> Option<Duration> {
    SAMPLED.read().unwrap().as_ref().map(|(window, _)| *window)
}

/// Sandbox `sandbox`, under `root`, measured `sample`.
pub(crate) fn sampled(sandbox: &str, root: &Path, sample: Sample) {
    let sampled = SAMPLED
        .read()
        .unwrap()
        .as_ref()
        .map(|(_, to)| Arc::clone(to));
    if let Some(sampled) = sampled {
        sampled(sandbox, root, sample);
    }
}

/// How recently the agent must have said the guest's memory for a window to have it: two of the
/// seconds it says it every, so a window that ends between two of its sayings has the last, and
/// one whose agent has gone quiet has none.
#[cfg(any(target_os = "linux", test))]
const SAID_WITHIN: Duration = Duration::from_secs(2);

/// What the agent has said of the guest's memory: the last, and when, and the most used it said
/// in the window so far. Kept by the machine's process as it reads the agent, and taken by its
/// samples as each window ends.
#[derive(Debug, Default)]
pub(crate) struct Said {
    last: Option<(Instant, u64, u64)>,
    peak: u64,
}

impl Said {
    /// The agent says, `at`, that the guest has `total` and uses `used`.
    pub(crate) fn said(&mut self, at: Instant, total: u64, used: u64) {
        self.last = Some((at, total, used));
        self.peak = self.peak.max(used);
    }

    /// The guest's memory for the window ending `now`: the last the agent said, where it said it
    /// in the last [`SAID_WITHIN`], with the most used it said in the window, or the last where it
    /// said nothing new in it. The next window's peak starts anew.
    #[cfg(any(target_os = "linux", test))]
    fn take(&mut self, now: Instant) -> Option<GuestMemory> {
        let peak = std::mem::take(&mut self.peak);
        let (at, total, used) = self.last?;
        (now.saturating_duration_since(at) <= SAID_WITHIN).then_some(GuestMemory {
            total,
            used,
            used_peak: peak.max(used),
        })
    }
}

/// What a window has added up so far: when it started, by this host's monotonic clock, the time
/// the vCPUs ran in it, and the most they ran in one second of it.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    started: std::time::Instant,
    cpu_ns: u64,
    cpu_peak_ns: u64,
}

#[cfg(any(target_os = "linux", test))]
impl Window {
    fn new(started: std::time::Instant) -> Window {
        Window {
            started,
            cpu_ns: 0,
            cpu_peak_ns: 0,
        }
    }

    /// The vCPUs ran `ran_ns` in the `elapsed` since the last tick: counted, and as a second's
    /// worth, the busiest if it is. A tick that took no time, which only a clock that did not
    /// move gives, is no second's.
    fn tick(&mut self, ran_ns: u64, elapsed: Duration) {
        self.cpu_ns = self.cpu_ns.saturating_add(ran_ns);
        let per_second = (u128::from(ran_ns) * 1_000_000_000).checked_div(elapsed.as_nanos());
        if let Some(per_second) = per_second {
            let per_second = u64::try_from(per_second).unwrap_or(u64::MAX);
            self.cpu_peak_ns = self.cpu_peak_ns.max(per_second);
        }
    }

    /// The window as it ends at `ended`, `at_ms` by the wall clock, with the memory resident
    /// then and the most resident in it, and the guest's as its agent said it.
    fn sample(
        &self,
        ended: std::time::Instant,
        at_ms: u64,
        memory: Memory,
        guest: Option<GuestMemory>,
    ) -> Sample {
        let window = ended.saturating_duration_since(self.started);
        Sample {
            at_ms,
            window_ms: u64::try_from(window.as_millis()).unwrap_or(u64::MAX),
            cpu_ns: self.cpu_ns,
            cpu_peak_ns: self.cpu_peak_ns,
            memory: memory.resident,
            memory_peak: memory.peak.max(memory.resident),
            guest,
        }
    }
}

/// The process's memory, in bytes: resident now, and the most resident at once since the peak
/// was last reset.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Memory {
    resident: u64,
    peak: u64,
}

#[cfg(any(target_os = "linux", test))]
impl Memory {
    /// Of `/proc/self/status`: `VmRSS` and `VmHWM`, each with `HugetlbPages`, which neither
    /// counts. `None` where it has no `VmRSS`.
    fn of_status(status: &str) -> Option<Memory> {
        let huge = status_kib(status, "HugetlbPages").unwrap_or(0);
        let resident = status_kib(status, "VmRSS")?;
        let peak = status_kib(status, "VmHWM").unwrap_or(resident);
        Some(Memory {
            resident: (resident + huge) * 1024,
            peak: (peak + huge) * 1024,
        })
    }
}

/// The kibibytes `/proc/<pid>/status` gives `field`: a line `<field>:  <n> kB`.
#[cfg(any(target_os = "linux", test))]
fn status_kib(status: &str, field: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(field)?.strip_prefix(':')?;
        let mut words = rest.split_whitespace();
        let n = words.next()?.parse().ok()?;
        matches!(words.next(), Some("kB") | None).then_some(n)
    })
}

/// The time a thread has run, in nanoseconds, as `/proc/<pid>/task/<tid>/schedstat` gives it:
/// its first number.
#[cfg(any(target_os = "linux", test))]
fn schedstat_ns(schedstat: &str) -> Option<u64> {
    schedstat.split_whitespace().next()?.parse().ok()
}

/// The clock ticks a thread has run, in user and system mode, as `/proc/<pid>/task/<tid>/stat`
/// gives them: its 14th and 15th fields, counted after its name, which is in parentheses and may
/// hold spaces and parentheses of its own -- `(fc_vcpu 0)` does.
#[cfg(any(target_os = "linux", test))]
fn stat_ticks(stat: &str) -> Option<u64> {
    let (_, after) = stat.rsplit_once(')')?;
    // After the name: state is the 3rd field, so utime, the 14th, is the 12th here.
    let mut fields = after.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some(user + system)
}

/// Whether a thread named `comm` is one of the guest's vCPUs.
#[cfg(any(target_os = "linux", test))]
fn is_vcpu(comm: &str) -> bool {
    comm.trim_end().starts_with("fc_vcpu")
}

#[cfg(target_os = "linux")]
pub(crate) use linux::start;

/// A machine's process measures nothing off Linux, and asks its agent for nothing.
#[cfg(not(target_os = "linux"))]
pub(crate) fn start(
    _window: Duration,
    _ask: impl FnOnce() + Send + 'static,
    _said: Arc<std::sync::Mutex<Said>>,
    _send: impl Fn(Sample) + Send + 'static,
) {
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::{Memory, Said, Sample, TICK, Window, is_vcpu, schedstat_ns, stat_ticks};

    /// Measure this process from a thread of its own, the [`Sample`] of each `window` handed to
    /// `send` with what the agent [`Said`] of the guest's memory in it, for as long as the
    /// process runs; `ask` has the agent start saying it, from a thread of its own, so a guest
    /// that reads nothing holds up no sample. Called once its guest is up, when its vCPUs'
    /// threads are there to be found.
    pub(crate) fn start(
        window_of: Duration,
        ask: impl FnOnce() + Send + 'static,
        said: Arc<Mutex<Said>>,
        send: impl Fn(Sample) + Send + 'static,
    ) {
        if let Err(e) = std::thread::Builder::new()
            .name("samples ask".into())
            .spawn(ask)
        {
            log::warn!("a machine not asking its agent for the guest's memory: {e}");
        }
        let spawned = std::thread::Builder::new()
            .name("samples".into())
            .spawn(move || {
                let threads = vcpus();
                let ns_per_tick = ns_per_tick();
                let ran = || ran_ns(&threads, ns_per_tick);
                reset_peak();
                let mut last = (Instant::now(), ran());
                let mut window = Window::new(last.0);
                loop {
                    std::thread::sleep(TICK);
                    let now = (Instant::now(), ran());
                    window.tick(now.1.saturating_sub(last.1), now.0 - last.0);
                    last = now;
                    if now.0.duration_since(window.started) >= window_of {
                        let memory = memory().unwrap_or_default();
                        reset_peak();
                        let guest = said.lock().unwrap().take(now.0);
                        send(window.sample(now.0, wall_ms(), memory, guest));
                        window = Window::new(now.0);
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("a machine not measuring itself: {e}");
        }
    }

    /// Each of this process's threads that is one of the guest's vCPUs, by its directory under
    /// `/proc/self/task`; every thread, where none is named as one.
    fn vcpus() -> Vec<PathBuf> {
        let threads: Vec<PathBuf> = std::fs::read_dir("/proc/self/task")
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        let vcpus: Vec<PathBuf> = (threads.iter())
            .filter(|thread| {
                std::fs::read_to_string(thread.join("comm")).is_ok_and(|comm| is_vcpu(&comm))
            })
            .cloned()
            .collect();
        match vcpus.is_empty() {
            true => threads,
            false => vcpus,
        }
    }

    /// The time `threads` have run, summed, in nanoseconds: of each one's `schedstat`, or of its
    /// `stat` in clock ticks where the kernel keeps no schedstat. A thread gone counts nothing.
    fn ran_ns(threads: &[PathBuf], ns_per_tick: u64) -> u64 {
        threads
            .iter()
            .filter_map(|thread| {
                let schedstat = std::fs::read_to_string(thread.join("schedstat")).ok();
                match schedstat.as_deref().and_then(schedstat_ns) {
                    Some(ns) => Some(ns),
                    None => std::fs::read_to_string(thread.join("stat"))
                        .ok()
                        .as_deref()
                        .and_then(stat_ticks)
                        .map(|ticks| ticks.saturating_mul(ns_per_tick)),
                }
            })
            .fold(0u64, u64::saturating_add)
    }

    /// The nanoseconds in a clock tick of `stat`'s.
    fn ns_per_tick() -> u64 {
        // SAFETY: sysconf reads a constant of the system's.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        match u64::try_from(hz) {
            Ok(hz) if hz > 0 => 1_000_000_000 / hz,
            _ => 10_000_000,
        }
    }

    /// This process's memory now.
    fn memory() -> Option<Memory> {
        Memory::of_status(&std::fs::read_to_string("/proc/self/status").ok()?)
    }

    /// The most resident at once, reset to what is resident now (`clear_refs`'s `5`), so that
    /// the next window's peak is its own. Where the kernel cannot, the peak goes on being the
    /// most since the machine booted.
    fn reset_peak() {
        let _ = std::fs::write("/proc/self/clear_refs", "5");
    }

    /// Milliseconds since the epoch, by the wall clock.
    fn wall_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// What `/proc` says of a thread and of the process is read as the kernel writes it: a
    /// thread's run time, the first number of its schedstat, or its user and system ticks after
    /// its name, parentheses in the name and all; a vCPU, a thread libkrun names `fc_vcpu`; and
    /// memory, the resident set and its peak with the huge pages neither counts, each field by
    /// its whole name, in bytes.
    #[test]
    fn proc_is_read_as_the_kernel_writes_it() {
        assert_eq!(schedstat_ns("12345678 900 42\n"), Some(12_345_678));
        assert_eq!(schedstat_ns("x 1 2"), None);
        let odd = "7 (a (b) c) R 1 7 7 0 -1 0 0 0 0 0 150 25 0 0 20 0 1 0";
        assert_eq!(stat_ticks(odd), Some(175));
        assert_eq!(stat_ticks("7 (short) R 1 2"), None);
        assert!(is_vcpu("fc_vcpu 11\n") && !is_vcpu("vmm worker"));
        let status = "VmRSSx:\t9 kB\nVmHWM:\t3000 kB\nVmRSS:\t2000 kB\nHugetlbPages:\t1024 kB\n";
        assert_eq!(
            Memory::of_status(status),
            Some(Memory {
                resident: 3024 * 1024,
                peak: 4024 * 1024,
            })
        );
        assert_eq!(Memory::of_status("Name:\tvirtx\n"), None);
    }

    /// A window has the guest's memory as the agent last said it, with the most used it said in
    /// the window: the last again in a window it said nothing new in, as long as it said it in
    /// the last two seconds, and none once it is older. Each window's peak starts anew.
    #[test]
    fn a_window_has_what_the_guest_last_said_and_the_most_used_in_it() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let memory = |used, used_peak| {
            Some(GuestMemory {
                total: 1000,
                used,
                used_peak,
            })
        };
        let mut said = Said::default();
        assert_eq!(said.take(at(0)), None);
        said.said(at(100), 1000, 300);
        said.said(at(1100), 1000, 700);
        said.said(at(2100), 1000, 400);
        assert_eq!(said.take(at(2500)), memory(400, 700));
        assert_eq!(
            said.take(at(3500)),
            memory(400, 400),
            "nothing new, the last"
        );
        assert_eq!(
            said.take(at(4200)),
            None,
            "the last more than two seconds old"
        );
        said.said(at(4300), 1000, 200);
        assert_eq!(said.take(at(4500)), memory(200, 200));
    }

    /// A window is whole ticks long, one at the least; it counts every tick's run time, its peak
    /// the busiest tick's as a second's worth -- half a second's run in half a second is a whole
    /// second's -- and its sample is as long as it ran, with a peak never under what is resident
    /// as it ends, and the guest's memory as the agent said it.
    #[test]
    fn a_window_counts_each_tick_and_its_peak_is_the_busiest_second() {
        assert_eq!(
            window_of(Duration::from_millis(10_700)),
            Duration::from_secs(10)
        );
        assert_eq!(window_of(Duration::ZERO), TICK);
        let started = Instant::now();
        let mut window = Window::new(started);
        window.tick(200_000_000, Duration::from_secs(1));
        window.tick(500_000_000, Duration::from_millis(500));
        window.tick(7, Duration::ZERO);
        let memory = Memory {
            resident: 2048,
            peak: 1024,
        };
        let guest = GuestMemory {
            total: 4096,
            used: 512,
            used_peak: 1024,
        };
        let ended = started + Duration::from_secs(10);
        let sample = window.sample(ended, 1_700_000_000_000, memory, Some(guest));
        assert_eq!(
            sample,
            Sample {
                at_ms: 1_700_000_000_000,
                window_ms: 10_000,
                cpu_ns: 700_000_007,
                cpu_peak_ns: 1_000_000_000,
                memory: 2048,
                memory_peak: 2048,
                guest: Some(guest),
            }
        );
    }
}
