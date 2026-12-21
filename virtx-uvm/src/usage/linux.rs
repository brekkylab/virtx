//! A Linux host's readings of a machine's process, from `/proc/self`: each vCPU's run time and
//! the time it waited for a CPU, from its thread's `schedstat`, and the memory held, the resident
//! set and its peak, which `clear_refs` resets.

#[cfg(target_os = "linux")]
use std::path::PathBuf;

use super::measure::Memory;
#[cfg(target_os = "linux")]
use super::measure::{Ran, is_vcpu};

/// The guest's vCPUs, by their threads' directories under `/proc/self/task`, and the nanoseconds
/// in a clock tick of a thread's `stat`.
#[cfg(target_os = "linux")]
pub(super) struct Vcpus {
    threads: Vec<PathBuf>,
    ns_per_tick: u64,
}

#[cfg(target_os = "linux")]
impl Vcpus {
    /// Each of this process's threads that is one of the guest's vCPUs; every thread, where none
    /// is named as one.
    pub(super) fn find() -> Vcpus {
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
        Vcpus {
            threads: if vcpus.is_empty() { threads } else { vcpus },
            ns_per_tick: ns_per_tick(),
        }
    }

    /// What the vCPUs have run, summed: of each one's `schedstat`, the time it ran and the time it
    /// waited; or, where the kernel keeps no schedstat, of its `stat`, the time it ran in clock
    /// ticks, and then no time waited for any of them. A thread gone counts nothing.
    pub(super) fn ran(&self) -> Ran {
        let mut ran = Ran {
            ns: 0,
            waited_ns: Some(0),
        };
        for thread in &self.threads {
            let schedstat = std::fs::read_to_string(thread.join("schedstat")).ok();
            let (ns, waited_ns) = match schedstat.as_deref().and_then(schedstat_ns) {
                Some((ns, waited_ns)) => (ns, Some(waited_ns)),
                None => {
                    let stat = std::fs::read_to_string(thread.join("stat")).ok();
                    match stat.as_deref().and_then(stat_ticks) {
                        Some(ticks) => (ticks.saturating_mul(self.ns_per_tick), None),
                        None => continue,
                    }
                }
            };
            ran.ns = ran.ns.saturating_add(ns);
            ran.waited_ns = (ran.waited_ns.zip(waited_ns)).map(|(sum, ns)| sum.saturating_add(ns));
        }
        ran
    }
}

/// The nanoseconds in a clock tick of `stat`'s.
#[cfg(target_os = "linux")]
fn ns_per_tick() -> u64 {
    // SAFETY: sysconf reads a constant of the system's.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    match u64::try_from(hz) {
        Ok(hz) if hz > 0 => 1_000_000_000 / hz,
        _ => 10_000_000,
    }
}

/// This process's memory now.
#[cfg(target_os = "linux")]
pub(super) fn memory() -> Option<Memory> {
    memory_of(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// The most resident at once, reset to what is resident now (`clear_refs`'s `5`), so that the
/// next window's peak is its own. Where the kernel cannot, the peak goes on being the most since
/// the machine booted.
#[cfg(target_os = "linux")]
pub(super) fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

/// Of `/proc/self/status`: `VmRSS` and `VmHWM`, each with `HugetlbPages`, which neither counts.
/// `None` where it has no `VmRSS`.
fn memory_of(status: &str) -> Option<Memory> {
    let huge = status_kib(status, "HugetlbPages").unwrap_or(0);
    let resident = status_kib(status, "VmRSS")?;
    let peak = status_kib(status, "VmHWM").unwrap_or(resident);
    Some(Memory {
        resident: (resident + huge) * 1024,
        peak: (peak + huge) * 1024,
    })
}

/// The kibibytes `/proc/<pid>/status` gives `field`: a line `<field>:  <n> kB`.
fn status_kib(status: &str, field: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(field)?.strip_prefix(':')?;
        let mut words = rest.split_whitespace();
        let n = words.next()?.parse().ok()?;
        matches!(words.next(), Some("kB") | None).then_some(n)
    })
}

/// The time a thread has run and the time it was ready to run but waited for a CPU, in
/// nanoseconds, as `/proc/<pid>/task/<tid>/schedstat` gives them: its first two numbers.
fn schedstat_ns(schedstat: &str) -> Option<(u64, u64)> {
    let mut numbers = schedstat.split_whitespace().map(str::parse::<u64>);
    Some((numbers.next()?.ok()?, numbers.next()?.ok()?))
}

/// The clock ticks a thread has run, in user and system mode, as `/proc/<pid>/task/<tid>/stat`
/// gives them: its 14th and 15th fields, counted after its name, which is in parentheses and may
/// hold spaces and parentheses of its own -- `(fc_vcpu 0)` does.
fn stat_ticks(stat: &str) -> Option<u64> {
    let (_, after) = stat.rsplit_once(')')?;
    // After the name: state is the 3rd field, so utime, the 14th, is the 12th here.
    let mut fields = after.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some(user + system)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `/proc` says of a thread and of the process is read as the kernel writes it: a
    /// thread's run time and its wait, the first two numbers of its schedstat, or its run time as
    /// its user and system ticks after its name, parentheses in the name and all; and memory, the
    /// resident set and its peak with the huge pages neither counts, each field by its whole name,
    /// in bytes.
    #[test]
    fn proc_is_read_as_the_kernel_writes_it() {
        assert_eq!(schedstat_ns("12345678 900 42\n"), Some((12_345_678, 900)));
        assert_eq!(schedstat_ns("x 1 2"), None);
        assert_eq!(schedstat_ns("12345678"), None);
        let odd = "7 (a (b) c) R 1 7 7 0 -1 0 0 0 0 0 150 25 0 0 20 0 1 0";
        assert_eq!(stat_ticks(odd), Some(175));
        assert_eq!(stat_ticks("7 (short) R 1 2"), None);
        let status = "VmRSSx:\t9 kB\nVmHWM:\t3000 kB\nVmRSS:\t2000 kB\nHugetlbPages:\t1024 kB\n";
        assert_eq!(
            memory_of(status),
            Some(Memory {
                resident: 3024 * 1024,
                peak: 4024 * 1024,
            })
        );
        assert_eq!(memory_of("Name:\tvirtx\n"), None);
    }
}
