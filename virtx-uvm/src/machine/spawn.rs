//! A machine's process started with `posix_spawn`, which glibc makes with `vfork`: the starter's
//! memory is not copied, nor its page tables, nor faulted back in page by page as it writes
//! after a `fork`. std's `Command` forks instead whenever its child needs a descriptor past its
//! stdio, as a machine needs its four channels' ends.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

/// The descriptor the first channel's end is at in the process; the others follow it.
pub(super) const FIRST: RawFd = 3;

/// A process [`spawn`] started: killed and waited for as std's `Child` is.
pub(super) struct Spawned {
    pid: libc::pid_t,
    status: Option<ExitStatus>,
}

impl Spawned {
    pub(super) fn id(&self) -> u32 {
        self.pid as u32
    }

    /// Killed, unless it has been waited for already: its pid may be another's by then.
    pub(super) fn kill(&mut self) -> io::Result<()> {
        if self.status.is_none() && unsafe { libc::kill(self.pid, libc::SIGKILL) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn wait(&mut self) -> io::Result<ExitStatus> {
        self.reap(0)
            .map(|status| status.expect("a blocking wait answers"))
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.reap(libc::WNOHANG)
    }

    fn reap(&mut self, flags: libc::c_int) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let mut status = 0;
        loop {
            // SAFETY: waits for this process's own child.
            match unsafe { libc::waitpid(self.pid, &mut status, flags) } {
                0 => return Ok(None),
                -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                -1 => return Err(io::Error::last_os_error()),
                _ => {
                    self.status = Some(ExitStatus::from_raw(status));
                    return Ok(self.status);
                }
            }
        }
    }
}

/// `program` with `args`, this process's environment with `env` set, its stdio `/dev/null`,
/// `ends` at [`FIRST`] on and nothing else of this one's open, in a process group of its own.
pub(super) fn spawn(
    program: &OsStr,
    args: &[&OsStr],
    env: Option<(&str, &str)>,
    ends: [RawFd; 4],
) -> io::Result<Spawned> {
    let c = |s: &[u8]| CString::new(s).map_err(io::Error::other);
    let program = c(program.as_bytes())?;
    let mut argv = vec![program.clone()];
    for arg in args {
        argv.push(c(arg.as_bytes())?);
    }
    let mut envp = Vec::new();
    for (key, value) in std::env::vars_os() {
        if env.is_some_and(|(k, _)| key == OsStr::new(k)) {
            continue;
        }
        let mut pair = key;
        pair.push("=");
        pair.push(value);
        envp.push(c(pair.as_bytes())?);
    }
    if let Some((key, value)) = env {
        envp.push(c(format!("{key}={value}").as_bytes())?);
    }
    let argv_p: Vec<*mut libc::c_char> = argv
        .iter()
        .map(|a| a.as_ptr().cast_mut())
        .chain([std::ptr::null_mut()])
        .collect();
    let envp_p: Vec<*mut libc::c_char> = envp
        .iter()
        .map(|a| a.as_ptr().cast_mut())
        .chain([std::ptr::null_mut()])
        .collect();

    // Each end copied above where the ends go first, so no copy into place overwrites an end
    // not yet copied; closed again once the process has them.
    let mut above = Vec::with_capacity(ends.len());
    for end in ends {
        // SAFETY: duplicates a descriptor this process holds open.
        let fd = unsafe { libc::fcntl(end, libc::F_DUPFD_CLOEXEC, FIRST + ends.len() as RawFd) };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just made, and this process's alone.
        above.push(unsafe { OwnedFd::from_raw_fd(fd) });
    }

    let null = c(b"/dev/null")?;
    // SAFETY: the actions and attributes are made, used and destroyed here, with every string
    // and descriptor they name alive until `posix_spawnp` answers.
    unsafe {
        let mut actions = std::mem::zeroed::<libc::posix_spawn_file_actions_t>();
        let mut attr = std::mem::zeroed::<libc::posix_spawnattr_t>();
        check(libc::posix_spawn_file_actions_init(&mut actions))?;
        check(libc::posix_spawnattr_init(&mut attr))?;
        let made = (|| {
            check(libc::posix_spawn_file_actions_addopen(
                &mut actions,
                0,
                null.as_ptr(),
                libc::O_RDONLY,
                0,
            ))?;
            for fd in [1, 2] {
                check(libc::posix_spawn_file_actions_addopen(
                    &mut actions,
                    fd,
                    null.as_ptr(),
                    libc::O_WRONLY,
                    0,
                ))?;
            }
            for (i, end) in above.iter().enumerate() {
                check(libc::posix_spawn_file_actions_adddup2(
                    &mut actions,
                    end.as_raw_fd(),
                    FIRST + i as RawFd,
                ))?;
            }
            check(libc::posix_spawn_file_actions_addclosefrom_np(
                &mut actions,
                FIRST + ends.len() as RawFd,
            ))?;
            // A process group of its own, every signal unblocked, and SIGPIPE, which std
            // ignores in this one, as it is by default.
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            check(libc::posix_spawnattr_setsigmask(&mut attr, &set))?;
            libc::sigaddset(&mut set, libc::SIGPIPE);
            check(libc::posix_spawnattr_setsigdefault(&mut attr, &set))?;
            check(libc::posix_spawnattr_setpgroup(&mut attr, 0))?;
            check(libc::posix_spawnattr_setflags(
                &mut attr,
                (libc::POSIX_SPAWN_SETPGROUP
                    | libc::POSIX_SPAWN_SETSIGMASK
                    | libc::POSIX_SPAWN_SETSIGDEF) as libc::c_short,
            ))?;
            let mut pid = 0;
            check(libc::posix_spawnp(
                &mut pid,
                program.as_ptr(),
                &actions,
                &attr,
                argv_p.as_ptr(),
                envp_p.as_ptr(),
            ))?;
            Ok(Spawned { pid, status: None })
        })();
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attr);
        made
    }
}

fn check(error: libc::c_int) -> io::Result<()> {
    match error {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_spawned_process_has_its_ends_where_they_go_and_nothing_else() {
        let (r0, w0) = io::pipe().unwrap();
        let (r1, w1) = io::pipe().unwrap();
        let (r2, w2) = io::pipe().unwrap();
        let (r3, w3) = io::pipe().unwrap();
        let (_keep, stray) = io::pipe().unwrap();
        // Inheritable, as a descriptor some library opened without close-on-exec would be.
        unsafe { libc::fcntl(stray.as_raw_fd(), libc::F_SETFD, 0) };
        let script = "ls /proc/self/fd | sort -n | tr '\\n' ' ' >&4; echo \"$VIRTX_SPAWN_TEST\" >&4; \
                      read line <&3; echo \"$line\" >&4";
        let mut child = spawn(
            OsStr::new("sh"),
            &[OsStr::new("-c"), OsStr::new(script)],
            Some(("VIRTX_SPAWN_TEST", "set")),
            [
                r0.as_raw_fd(),
                w1.as_raw_fd(),
                r2.as_raw_fd(),
                w3.as_raw_fd(),
            ],
        )
        .unwrap();
        drop((r0, w1, r2, w3, stray));
        let mut w0 = w0;
        w0.write_all(b"through\n").unwrap();
        drop(w0);
        let mut said = String::new();
        let mut r1 = r1;
        r1.read_to_string(&mut said).unwrap();
        assert!(child.wait().unwrap().success());
        // The shell's own descriptor for listing /proc/self/fd is the one past the ends.
        assert_eq!(said, "0 1 2 3 4 5 6 7 set\nthrough\n");
        assert!(child.try_wait().unwrap().is_some());
        child.kill().unwrap();
        drop((w2, r3));
    }
}
