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
    /// Each of this process's threads that is one of the guest's vCPUs. `None` where any thread's
    /// name cannot be read, or none is one's.
    pub(super) fn find() -> Option<Vcpus> {
        let mut threads = Vec::new();
        for entry in std::fs::read_dir("/proc/self/task").ok()? {
            let thread = entry.ok()?.path();
            if is_vcpu(&text(thread.join("comm"))?) {
                threads.push(thread);
            }
        }
        (!threads.is_empty()).then(|| Vcpus {
            threads,
            ns_per_tick: ns_per_tick(),
        })
    }

    /// What each vCPU has run, in the order they were found: of its `schedstat`, the time it ran
    /// and the time it waited; or, where the kernel keeps no schedstat, of its `stat`, the time it
    /// ran in clock ticks and no time waited. `None` where any one of them cannot be read.
    pub(super) fn read(&self) -> Option<Vec<Ran>> {
        (self.threads.iter())
            .map(|thread| {
                match std::fs::read_to_string(thread.join("schedstat")) {
                    Ok(schedstat) => {
                        return schedstat_ns(&schedstat).map(|(ns, waited_ns)| Ran {
                            ns,
                            waited_ns: Some(waited_ns),
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                stat_ticks(&text(thread.join("stat"))?).map(|ticks| Ran {
                    ns: ticks.saturating_mul(self.ns_per_tick),
                    waited_ns: None,
                })
            })
            .collect()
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
    memory_of(&text("/proc/self/status")?)
}

/// What the file at `path` says, where it can be read: a thread's name in it is cut at 15 bytes,
/// which may be inside a character, and so is no reason not to read the rest.
#[cfg(target_os = "linux")]
fn text(path: impl AsRef<std::path::Path>) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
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

    /// The memory held is read whatever the process is called: a name cut inside a character, as
    /// the kernel cuts a long one, is in the same file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_cut_inside_a_character_keeps_no_memory_from_being_read() {
        let name = std::fs::read("/proc/self/comm").unwrap();
        std::fs::write("/proc/self/comm", "server-가나다라").unwrap();
        let cut = std::fs::read("/proc/self/comm").unwrap();
        let memory = memory();
        std::fs::write("/proc/self/comm", name).unwrap();
        assert!(String::from_utf8(cut).is_err(), "a name cut whole");
        assert!(memory.is_some_and(|memory| memory.resident > 0));
    }
}
