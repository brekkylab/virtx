//! A file locked for as long as a value lives.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A file locked with [`File::lock`] or one of its kin, let go of as this drops, not only closed.
///
/// A lock belongs to the open file, which a child forked meanwhile shares until it execs, and
/// machines are spawned so: closed alone, it would stay held, and whatever takes it next be
/// refused, for as long as another machine being spawned has not exec'd.
#[derive(Debug)]
pub(crate) struct Locked(File);

impl Locked {
    /// `file`, which the caller has locked.
    pub(crate) fn new(file: File) -> Locked {
        Locked(file)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Separate from the server's lock: a machine may still be flushing its disk
/// after the server dies. Windows locks would prevent I/O on the disk itself.
pub(crate) fn machine_path(disk: &Path) -> PathBuf {
    disk.with_extension("ext4.vm")
}

/// Wait for the last machine to finish writing, then hold off the next one.
pub(crate) fn machine(disk: &Path) -> io::Result<Locked> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(machine_path(disk))?;
    let began = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Locked(file)),
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock)
                if began.elapsed() >= crate::machine::SHUTDOWN_TIMEOUT =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "machine still holds the disk",
                ));
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Whether anything holds `file`'s lock, found by taking it alone and letting it go again.
pub(crate) fn held(file: File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => {
            drop(Locked(file));
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// A child forked from this process and stopped before it execs, holding a copy of every
/// descriptor open as it forked, until this drops.
#[cfg(all(test, unix))]
pub(crate) struct Forked {
    tell_exec: std::io::PipeWriter,
    child: Option<std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>>>,
}

#[cfg(all(test, unix))]
impl Forked {
    pub(crate) fn new() -> Forked {
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;

        let (mut forked, said_forked) = std::io::pipe().unwrap();
        let (told_exec, tell_exec) = std::io::pipe().unwrap();
        let mut command = std::process::Command::new("true");
        // SAFETY: what runs between `fork` and `exec` makes system calls alone.
        unsafe {
            command.pre_exec(move || {
                let mut byte = 0u8;
                libc::write(said_forked.as_raw_fd(), (&raw const byte).cast(), 1);
                libc::read(told_exec.as_raw_fd(), (&raw mut byte).cast(), 1);
                Ok(())
            });
        }
        let child = std::thread::spawn(move || command.status());
        forked.read_exact(&mut [0u8]).unwrap();
        Forked {
            tell_exec,
            child: Some(child),
        }
    }
}

#[cfg(all(test, unix))]
impl Drop for Forked {
    fn drop(&mut self) {
        use std::io::Write as _;
        let _ = self.tell_exec.write_all(b"x");
        let status = self.child.take().unwrap().join().unwrap().unwrap();
        if !std::thread::panicking() {
            assert!(status.success());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_lock_dropped_is_let_go_of_while_a_child_forked_before_has_not_execd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let file = File::create(&path).unwrap();
        file.lock().unwrap();
        let locked = Locked::new(file);
        let forked = Forked::new();
        drop(locked);
        let again = File::open(&path).unwrap().try_lock();
        drop(forked);
        assert!(again.is_ok(), "the forked child held it");
    }
}
