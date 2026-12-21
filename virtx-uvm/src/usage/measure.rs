//! A machine measuring itself: each tick's readings of its host, added up into windows, with what
//! its agent said of the guest's memory.

// A host but Linux and macOS measures nothing yet, so what adds a window up is its tests' alone
// there.
#![cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
use super::linux as host;
#[cfg(target_os = "macos")]
use super::macos as host;
use super::{GuestMemory, Sample};

/// How recently the agent must have said the guest's memory for a window to have it: two of the
/// seconds it says it every, so a window that ends between two of its sayings has the last, and
/// one whose agent has gone quiet has none.
const SAID_WITHIN: Duration = Duration::from_secs(2);

/// What the agent has said of the guest's memory: the last, and when, and the most used it said
/// in the window so far, no more than the memory the machine was given. Kept by the machine's
/// process as it reads the agent, and taken by its samples as each window ends.
#[derive(Debug)]
pub(crate) struct Said {
    given: u64,
    last: Option<(Instant, u64, u64)>,
    peak: u64,
}

impl Said {
    /// Nothing said yet, of a guest given `given` bytes.
    pub(crate) fn new(given: u64) -> Said {
        Said {
            given,
            last: None,
            peak: 0,
        }
    }

    /// The agent says, `at`, that the guest has `total` and uses `used`: no more than it was
    /// given where it says it has more, and all it has where it says it uses more.
    pub(crate) fn said(&mut self, at: Instant, total: u64, used: u64) {
        let total = total.min(self.given);
        let used = used.min(total);
        self.last = Some((at, total, used));
        self.peak = self.peak.max(used);
    }

    /// The guest's memory for the window ending `now`: the last the agent said, where it said it
    /// in the last [`SAID_WITHIN`], with the most used it said in the window, or the last where it
    /// said nothing new in it, and never more than the last total. The next window's peak starts
    /// anew.
    fn take(&mut self, now: Instant) -> Option<GuestMemory> {
        let peak = std::mem::take(&mut self.peak);
        let (at, total, used) = self.last?;
        (now.saturating_duration_since(at) <= SAID_WITHIN).then_some(GuestMemory {
            total,
            used,
            used_peak: peak.max(used).min(total),
        })
    }
}

/// The process's memory as its host counts it, in bytes: held now, and the most held at once
/// since the host's peak was last reset, or what is held now where the host cannot tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Memory {
    pub(super) resident: u64,
    pub(super) peak: u64,
}

/// Whether a thread named `name` is one of the guest's vCPUs.
pub(super) fn is_vcpu(name: &str) -> bool {
    name.trim_end().starts_with("fc_vcpu")
}

/// What a window has added up so far: when it started, by this host's monotonic clock, the time
/// the vCPUs ran in it, the most they ran in one second of it, and the most memory held at any
/// tick of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    started: Instant,
    cpu_ns: u64,
    cpu_peak_ns: u64,
    memory_peak: u64,
}

impl Window {
    fn new(started: Instant) -> Window {
        Window {
            started,
            cpu_ns: 0,
            cpu_peak_ns: 0,
            memory_peak: 0,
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

    /// The process held `memory` at a tick: the window's peak, if it is the most yet.
    fn held(&mut self, memory: Memory) {
        self.memory_peak = self.memory_peak.max(memory.peak).max(memory.resident);
    }

    /// The window as it ends at `ended`, `at_ms` by the wall clock, with the memory held then,
    /// its peak the most held at any tick of it, and the guest's as its agent said it.
    fn sample(
        &self,
        ended: Instant,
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
            memory_peak: self.memory_peak.max(memory.peak).max(memory.resident),
            guest,
        }
    }
}

/// Measure this process from a thread of its own, the [`Sample`] of each `window` handed to
/// `send` with what the agent [`Said`] of the guest's memory in it, for as long as the process
/// runs; `ask` has the agent start saying it, from a thread of its own, so a guest that reads
/// nothing holds up no sample. Called once its guest is up, when its vCPUs' threads are there to
/// be found.
#[cfg(any(target_os = "linux", target_os = "macos"))]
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
            let vcpus = host::Vcpus::find();
            host::reset_peak();
            let mut last = (Instant::now(), vcpus.ran_ns());
            let mut window = Window::new(last.0);
            loop {
                std::thread::sleep(super::TICK);
                let now = (Instant::now(), vcpus.ran_ns());
                window.tick(now.1.saturating_sub(last.1), now.0 - last.0);
                last = now;
                let memory = host::memory().unwrap_or_default();
                window.held(memory);
                if now.0.duration_since(window.started) >= window_of {
                    host::reset_peak();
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

/// A machine's process measures nothing on a host but Linux and macOS, and asks its agent for
/// nothing.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn start(
    _window: Duration,
    _ask: impl FnOnce() + Send + 'static,
    _said: Arc<Mutex<Said>>,
    _send: impl Fn(Sample) + Send + 'static,
) {
}

/// Milliseconds since the epoch, by the wall clock.
fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window has the guest's memory as the agent last said it, with the most used it said in
    /// the window: the last again in a window it said nothing new in, as long as it said it in
    /// the last two seconds, and none once it is older. Each window's peak starts anew. A guest
    /// that says it has more than it was given has what it was given, and one that says it uses
    /// more than it has uses all it has, at its peak too.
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
        let mut said = Said::new(1000);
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
        said.said(at(4600), 1000, u64::MAX);
        assert_eq!(
            said.take(at(4700)),
            memory(1000, 1000),
            "no more than all it has"
        );
        said.said(at(4800), u64::MAX, 900);
        said.said(at(4900), 500, 400);
        assert_eq!(
            said.take(at(5000)).map(|g| (g.total, g.used, g.used_peak)),
            Some((500, 400, 500)),
            "no more than it was given, nor at its peak than it has"
        );
    }

    /// A window counts every tick's run time, its peak the busiest tick's as a second's worth --
    /// half a second's run in half a second is a whole second's -- and its sample is as long as
    /// it ran, with the memory held as it ends and a peak the most held at any tick, the host's
    /// own peak among them, never under what is held as it ends; and the guest's memory as the
    /// agent said it.
    #[test]
    fn a_window_counts_each_tick_and_its_peaks_are_the_busiest_second_and_the_most_held() {
        let started = Instant::now();
        let mut window = Window::new(started);
        window.tick(200_000_000, Duration::from_secs(1));
        window.held(Memory {
            resident: 4096,
            peak: 4096,
        });
        window.tick(500_000_000, Duration::from_millis(500));
        window.held(Memory {
            resident: 1024,
            peak: 3072,
        });
        window.tick(7, Duration::ZERO);
        let guest = GuestMemory {
            total: 4096,
            used: 512,
            used_peak: 1024,
        };
        let ended = started + Duration::from_secs(10);
        let memory = Memory {
            resident: 2048,
            peak: 1024,
        };
        let sample = window.sample(ended, 1_700_000_000_000, memory, Some(guest));
        assert_eq!(
            sample,
            Sample {
                at_ms: 1_700_000_000_000,
                window_ms: 10_000,
                cpu_ns: 700_000_007,
                cpu_peak_ns: 1_000_000_000,
                memory: 2048,
                memory_peak: 4096,
                guest: Some(guest),
            }
        );
        let fresh = Window::new(ended).sample(ended, 0, memory, None);
        assert_eq!(fresh.memory_peak, 2048, "never under what is held");
    }

    /// A thread is a vCPU where libkrun named it one, and this process's host gives it the time
    /// such a thread has run, most of what the thread says it ran, and the memory the process
    /// holds, its peak no less.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_host_gives_a_vcpu_s_run_time_and_the_memory_held() {
        use std::sync::mpsc;

        /// The time the calling thread has run, by its own clock.
        fn ran() -> Duration {
            let mut now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: clock_gettime writes the timespec it is given.
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
            Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
        }

        assert!(is_vcpu("fc_vcpu 11\n") && !is_vcpu("vmm worker"));
        let (spun, has_spun) = mpsc::channel();
        let (done, wait) = mpsc::channel::<()>();
        let vcpu = std::thread::Builder::new()
            .name("fc_vcpu 0".into())
            .spawn(move || {
                while ran() < Duration::from_millis(300) {}
                spun.send(()).unwrap();
                let _ = wait.recv();
            })
            .unwrap();
        has_spun.recv().unwrap();
        let ran_ns = host::Vcpus::find().ran_ns();
        done.send(()).unwrap();
        vcpu.join().unwrap();
        // 200 ms, not 300: a kernel without schedstat counts in clock ticks.
        assert!(ran_ns >= 200_000_000, "{ran_ns} ns");

        let memory = host::memory().unwrap();
        assert!(
            memory.resident > 0 && memory.peak >= memory.resident,
            "{memory:?}"
        );
    }
}
