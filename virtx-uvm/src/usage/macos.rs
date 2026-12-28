//! A macOS host's readings of a machine's process, from libproc: each vCPU's run time from its
//! thread's info, which counts the time Hypervisor.framework ran the guest on it, and the memory
//! held, the process's physical footprint, which Activity Monitor shows. A thread's info has no
//! time it waited for a CPU, so a macOS host counts none.

use std::ffi::c_int;
use std::sync::atomic::{AtomicU64, Ordering};

use super::measure::{Memory, Ran, is_vcpu};

/// `PROC_PIDLISTTHREADS` of `<sys/proc_info.h>`, which libc does not have: the process's
/// threads, each by the handle `PROC_PIDTHREADINFO` takes.
const PROC_PIDLISTTHREADS: c_int = 6;

/// The guest's vCPUs, by their threads' handles.
pub(super) struct Vcpus(Vec<u64>);

impl Vcpus {
    /// Each of this process's threads that is one of the guest's vCPUs. `None` where any thread's
    /// name cannot be read, or none is one's.
    pub(super) fn find() -> Option<Vcpus> {
        let mut vcpus = Vec::new();
        for thread in threads() {
            if is_vcpu(&name(&info(thread)?)) {
                vcpus.push(thread);
            }
        }
        (!vcpus.is_empty()).then_some(Vcpus(vcpus))
    }

    /// What each vCPU has run, in the order they were found: its user and system time, and no
    /// time waited. `None` where the info of any one of them cannot be read.
    pub(super) fn read(&self) -> Option<Vec<Ran>> {
        (self.0.iter())
            .map(|&thread| {
                info(thread).map(|info| Ran {
                    ns: info.pth_user_time.saturating_add(info.pth_system_time),
                    waited_ns: None,
                })
            })
            .collect()
    }
}

/// This process's threads, by handle.
fn threads() -> Vec<u64> {
    let mut threads = vec![0u64; 64];
    loop {
        let room = c_int::try_from(threads.len() * size_of::<u64>()).unwrap_or(c_int::MAX);
        // SAFETY: proc_pidinfo writes at most `room` bytes to the buffer it is given.
        let written = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                PROC_PIDLISTTHREADS,
                0,
                threads.as_mut_ptr().cast(),
                room,
            )
        };
        let listed = usize::try_from(written).unwrap_or(0) / size_of::<u64>();
        // A full buffer may have left some out.
        if listed < threads.len() {
            threads.truncate(listed);
            return threads;
        }
        threads.resize(threads.len() * 2, 0);
    }
}

/// What the kernel keeps of `thread`; `None` where it is gone.
fn info(thread: u64) -> Option<libc::proc_threadinfo> {
    // SAFETY: proc_threadinfo is integers and an array of them, for which zero is a value.
    let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
    let size = c_int::try_from(size_of::<libc::proc_threadinfo>()).ok()?;
    // SAFETY: proc_pidinfo writes at most `size` bytes to the proc_threadinfo it is given.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTHREADINFO,
            thread,
            (&raw mut info).cast(),
            size,
        )
    };
    (written == size).then_some(info)
}

/// A thread's name, up to its terminating nul.
fn name(info: &libc::proc_threadinfo) -> String {
    let name: Vec<u8> = (info.pth_name.iter())
        .map(|&c| c as u8)
        .take_while(|&b| b != 0)
        .collect();
    String::from_utf8_lossy(&name).into_owned()
}

/// The most the process had held when [`reset_peak`] was last called, as the kernel keeps it
/// over the process's whole life.
static MOST_BEFORE: AtomicU64 = AtomicU64::new(0);

/// This process's memory now: its physical footprint, and the most it has held since
/// [`reset_peak`] where that is more than it ever held before, or what it holds now where it is
/// not, a window's peak then the most of its ticks. The kernel keeps the most of the process's
/// whole life, and the most of an interval it resets only by a call macOS keeps private.
pub(super) fn memory() -> Option<Memory> {
    let usage = usage()?;
    let most = usage.ri_lifetime_max_phys_footprint;
    Some(Memory {
        resident: usage.ri_phys_footprint,
        peak: match most > MOST_BEFORE.load(Ordering::Relaxed) {
            true => most,
            false => usage.ri_phys_footprint,
        },
    })
}

/// Has [`memory`]'s peak start anew: from the most the process has held so far.
pub(super) fn reset_peak() {
    if let Some(usage) = usage() {
        MOST_BEFORE.store(usage.ri_lifetime_max_phys_footprint, Ordering::Relaxed);
    }
}

/// What the kernel counts of this process's use of its host.
fn usage() -> Option<libc::rusage_info_v4> {
    // SAFETY: rusage_info_v4 is integers, for which zero is a value.
    let mut usage: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: proc_pid_rusage writes the rusage_info_v4 RUSAGE_INFO_V4 asks for.
    let read = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            (&raw mut usage).cast(),
        )
    };
    (read == 0).then_some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Memory held and given back between two readings is the peak where it is the most the
    /// process has held yet.
    #[test]
    fn a_peak_between_two_readings_is_counted_where_it_is_the_most_yet() {
        reset_peak();
        let most = usage().unwrap().ri_lifetime_max_phys_footprint;
        let spike = usize::try_from(most).unwrap() + (64 << 20);
        // Mapped and unmapped by hand: malloc keeps a large block it frees.
        // SAFETY: a new private mapping of the process's own, touched page by page and unmapped.
        unsafe {
            let held = libc::mmap(
                std::ptr::null_mut(),
                spike,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            );
            assert_ne!(held, libc::MAP_FAILED);
            for page in (0..spike).step_by(4096) {
                held.cast::<u8>().add(page).write_volatile(1);
            }
            libc::munmap(held, spike);
        }
        let memory = memory().unwrap();
        assert!(memory.peak >= spike as u64, "{memory:?} of {spike}");
        assert!(memory.resident < memory.peak, "{memory:?}");
    }
}
