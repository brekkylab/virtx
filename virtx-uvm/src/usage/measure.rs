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

/// What a vCPU has run, or vCPUs between two readings, in nanoseconds: the time run, and the time
/// ready to run but waiting for a CPU, where the host counts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ran {
    pub(super) ns: u64,
    pub(super) waited_ns: Option<u64>,
}

impl Ran {
    /// What was run since `earlier`, a reading of the same vCPU: never less than nothing.
    fn since(self, earlier: Ran) -> Ran {
        Ran {
            ns: self.ns.saturating_sub(earlier.ns),
            waited_ns: (self.waited_ns.zip(earlier.waited_ns))
                .map(|(now, then)| now.saturating_sub(then)),
        }
    }
}

/// What the vCPUs ran from their `last` readings to `now`'s, each vCPU at its own place in both,
/// summed over those read at both; `last` becomes the latest each was read at. One not read now
/// keeps the last it was read at, so what it runs meanwhile is counted when it is read again, and
/// what it ran before its first reading never is. The time waited is none where no vCPU was read
/// at both or one was read without it.
fn ran_since(last: &mut [Option<Ran>], now: &[Option<Ran>]) -> Ran {
    let (mut ns, mut waited_ns, mut uncounted) = (0u64, None, false);
    for (last, now) in last.iter_mut().zip(now) {
        let Some(now) = *now else { continue };
        if let Some(then) = last.replace(now) {
            let ran = now.since(then);
            ns = ns.saturating_add(ran.ns);
            match ran.waited_ns {
                Some(waited) => waited_ns = Some(waited_ns.unwrap_or(0u64).saturating_add(waited)),
                None => uncounted = true,
            }
        }
    }
    Ran {
        ns,
        waited_ns: waited_ns.filter(|_| !uncounted),
    }
}

/// Whether a thread named `name` is one of the guest's vCPUs.
pub(super) fn is_vcpu(name: &str) -> bool {
    name.trim_end().starts_with("fc_vcpu")
}

/// What a window has added up so far: when it started, by this host's monotonic clock, the time
/// the vCPUs ran in it, the most they ran in one second of it, the time they waited in it where
/// the host counted it, and the most memory held at any tick of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    started: Instant,
    cpu_ns: u64,
    cpu_peak_ns: u64,
    cpu_waited_ns: Option<u64>,
    memory_peak: u64,
}

impl Window {
    fn new(started: Instant) -> Window {
        Window {
            started,
            cpu_ns: 0,
            cpu_peak_ns: 0,
            cpu_waited_ns: None,
            memory_peak: 0,
        }
    }

    /// The vCPUs ran `ran` in the `elapsed` since the last tick: counted, the time they waited
    /// too where the host counted it, and as a second's worth, the busiest if it is. A tick that
    /// took no time, which only a clock that did not move gives, is no second's.
    fn tick(&mut self, ran: Ran, elapsed: Duration) {
        self.cpu_ns = self.cpu_ns.saturating_add(ran.ns);
        if let Some(waited) = ran.waited_ns {
            self.cpu_waited_ns = Some(self.cpu_waited_ns.unwrap_or(0).saturating_add(waited));
        }
        let per_second = (u128::from(ran.ns) * 1_000_000_000).checked_div(elapsed.as_nanos());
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
            cpu_waited_ns: self.cpu_waited_ns,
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
            let mut last = Instant::now();
            let mut read = vcpus.read();
            let mut window = Window::new(last);
            loop {
                std::thread::sleep(super::TICK);
                let now = Instant::now();
                window.tick(ran_since(&mut read, &vcpus.read()), now - last);
                last = now;
                let memory = host::memory().unwrap_or_default();
                window.held(memory);
                if now.duration_since(window.started) >= window_of {
                    host::reset_peak();
                    let guest = said.lock().unwrap().take(now);
                    send(window.sample(now, wall_ms(), memory, guest));
                    window = Window::new(now);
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
    /// half a second's run in half a second is a whole second's -- and every tick's wait the host
    /// counted, none where it counted none; and its sample is as long as it ran, with the memory
    /// held as it ends and a peak the most held at any tick, the host's own peak among them, never
    /// under what is held as it ends; and the guest's memory as the agent said it.
    #[test]
    fn a_window_counts_each_tick_and_its_peaks_are_the_busiest_second_and_the_most_held() {
        let started = Instant::now();
        let mut window = Window::new(started);
        let ran = |ns, waited_ns| Ran { ns, waited_ns };
        window.tick(ran(200_000_000, Some(30_000_000)), Duration::from_secs(1));
        window.held(Memory {
            resident: 4096,
            peak: 4096,
        });
        window.tick(
            ran(500_000_000, Some(70_000_000)),
            Duration::from_millis(500),
        );
        window.held(Memory {
            resident: 1024,
            peak: 3072,
        });
        window.tick(ran(7, None), Duration::ZERO);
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
                cpu_waited_ns: Some(100_000_000),
                memory: 2048,
                memory_peak: 4096,
                guest: Some(guest),
            }
        );
        let fresh = Window::new(ended).sample(ended, 0, memory, None);
        assert_eq!(fresh.memory_peak, 2048, "never under what is held");
        assert_eq!(fresh.cpu_waited_ns, None, "no wait counted");
        let mut uncounted = Window::new(started);
        uncounted.tick(ran(1, None), Duration::from_secs(1));
        assert_eq!(uncounted.cpu_waited_ns, None, "on a host that counts none");
    }

    /// What a vCPU ran between two readings of it is their difference, the time waited none where
    /// either reading counted none, and never less than nothing.
    #[test]
    fn what_ran_between_two_readings_is_their_difference() {
        let ran = |ns, waited_ns| Ran { ns, waited_ns };
        assert_eq!(
            ran(900, Some(50)).since(ran(400, Some(20))),
            ran(500, Some(30))
        );
        assert_eq!(ran(900, Some(50)).since(ran(400, None)), ran(500, None));
        assert_eq!(ran(900, None).since(ran(400, Some(20))), ran(500, None));
        assert_eq!(
            ran(300, Some(10)).since(ran(400, Some(20))),
            ran(0, Some(0)),
            "never less than nothing"
        );
    }

    /// What the vCPUs ran is what each ran between its own readings, summed: one that could not
    /// be read is counted when it is read again, from the last it was read at, and what any ran
    /// before its first reading is never counted, however long it has run. The time waited is
    /// none where none was read twice or one was read without it.
    #[test]
    fn what_the_vcpus_ran_is_what_each_ran_between_its_own_readings() {
        let ran = |ns, waited_ns| Some(Ran { ns, waited_ns });
        let mut last = vec![None, None];
        assert_eq!(
            ran_since(
                &mut last,
                &[ran(3_600_000, Some(100)), ran(7_200_000, Some(200))]
            ),
            Ran {
                ns: 0,
                waited_ns: None
            },
            "where each starts"
        );
        assert_eq!(
            ran_since(
                &mut last,
                &[ran(3_600_500, Some(110)), ran(7_200_300, Some(220))]
            ),
            Ran {
                ns: 800,
                waited_ns: Some(30)
            }
        );
        assert_eq!(
            ran_since(&mut last, &[ran(3_601_000, Some(120)), None]),
            Ran {
                ns: 500,
                waited_ns: Some(10)
            },
            "the one read alone"
        );
        assert_eq!(
            ran_since(&mut last, &[None, None]),
            Ran {
                ns: 0,
                waited_ns: None
            },
            "none read"
        );
        assert_eq!(
            ran_since(
                &mut last,
                &[ran(3_601_000, Some(120)), ran(7_201_000, Some(250))]
            ),
            Ran {
                ns: 700,
                waited_ns: Some(30)
            },
            "the other from the last it was read at"
        );
        assert_eq!(
            ran_since(
                &mut last,
                &[ran(3_602_000, None), ran(7_202_000, Some(260))]
            ),
            Ran {
                ns: 2000,
                waited_ns: None
            },
            "one read without its wait"
        );
    }

    /// A thread is a vCPU where libkrun named it one, and this process's host gives the time such
    /// threads have run, most of what they say they ran, and on a Linux kernel that keeps
    /// schedstat the time they waited for a CPU, a good part of what two of them on one CPU kept
    /// from each other, where macOS counts none; and the memory the process holds, its peak no
    /// less.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_host_gives_vcpus_run_time_their_wait_and_the_memory_held() {
        use std::sync::{Barrier, mpsc};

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

        /// One of the CPUs this thread may run on, as a set of it alone.
        #[cfg(target_os = "linux")]
        fn one_cpu() -> libc::cpu_set_t {
            // SAFETY: cpu_set_t is a bit array, for which zero is a value; sched_getaffinity
            // writes at most the size it is given of it; CPU_ISSET and CPU_SET are given a CPU
            // under CPU_SETSIZE.
            unsafe {
                let mut allowed: libc::cpu_set_t = std::mem::zeroed();
                let read = libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut allowed);
                assert_eq!(read, 0, "{}", std::io::Error::last_os_error());
                let cpu = (0..libc::CPU_SETSIZE as usize)
                    .find(|&cpu| libc::CPU_ISSET(cpu, &allowed))
                    .unwrap();
                let mut one: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_SET(cpu, &mut one);
                one
            }
        }

        assert!(is_vcpu("fc_vcpu 11\n") && !is_vcpu("vmm worker"));
        #[cfg(target_os = "linux")]
        let cpu = one_cpu();
        let (spun, has_spun) = mpsc::channel();
        let both = Arc::new(Barrier::new(2));
        let counted = Arc::new(Barrier::new(3));
        let vcpus: Vec<_> = (0..2)
            .map(|n| {
                let (spun, both, counted) = (spun.clone(), both.clone(), counted.clone());
                std::thread::Builder::new()
                    .name(format!("fc_vcpu {n}"))
                    .spawn(move || {
                        #[cfg(target_os = "linux")]
                        // SAFETY: sched_setaffinity reads the set it is given.
                        let pinned = match unsafe {
                            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &cpu)
                        } {
                            0 => Ok(()),
                            _ => Err(std::io::Error::last_os_error()),
                        };
                        #[cfg(target_os = "macos")]
                        let pinned = std::io::Result::Ok(());
                        both.wait();
                        while ran() < Duration::from_millis(300) {}
                        spun.send(()).unwrap();
                        counted.wait();
                        pinned
                    })
                    .unwrap()
            })
            .collect();
        has_spun.recv().unwrap();
        has_spun.recv().unwrap();
        let read = host::Vcpus::find().read();
        counted.wait();
        for vcpu in vcpus {
            vcpu.join().unwrap().expect("a vCPU on the one CPU");
        }
        assert_eq!(read.len(), 2, "the two vCPUs alone: {read:?}");
        let ran: u64 = read.iter().flatten().map(|ran| ran.ns).sum();
        let waited: Option<u64> = read
            .iter()
            .map(|ran| ran.and_then(|ran| ran.waited_ns))
            .sum();
        // Most of the 600 ms the two ran by their own clocks.
        assert!(ran >= 400_000_000, "{read:?}");
        // On one CPU each waited while the other ran, about 600 ms in all: a quarter will do.
        #[cfg(target_os = "linux")]
        assert!(waited.is_some_and(|ns| ns >= 150_000_000), "{read:?}");
        #[cfg(target_os = "macos")]
        assert_eq!(waited, None);

        let memory = host::memory().unwrap();
        assert!(
            memory.resident > 0 && memory.peak >= memory.resident,
            "{memory:?}"
        );
    }
}
