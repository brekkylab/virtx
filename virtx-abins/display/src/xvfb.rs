//! The X server: Xvfb, the image's own when it has one that starts and else one built into this
//! program, its screen in a file.

use std::{
    ffi::OsStr,
    fs::File,
    io::{Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::{fs::PermissionsExt as _, process::CommandExt as _},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// How long the X server has to start: to say it takes connections, and put up its screen.
const START_TIMEOUT: Duration = Duration::from_secs(15);

/// The directory a display's screen file and log are in.
fn dir(display: u16) -> PathBuf {
    PathBuf::from(format!("/tmp/display-{display}"))
}

/// The file Xvfb maps screen 0 of `display` to, an XWD image it draws into.
pub fn framebuffer_path(display: u16) -> PathBuf {
    dir(display).join("Xvfb_screen0")
}

/// The Xvfb built into this program, as `build.rs` fetched it: static, with its keymaps and fonts
/// inside it, so it needs nothing of the image. It has no GLX, so the image's own Xvfb, which a
/// distribution builds with GLX, is run in its place when there is one that starts.
const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/Xvfb"));

/// Where the image's Xvfb is looked for when nothing sets `PATH`.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// A running X server.
pub struct Server {
    child: Child,
    framebuffer: PathBuf,
    running: Running,
}

/// Which Xvfb a [`Server`] runs.
#[derive(Debug)]
pub enum Running {
    /// The image's, which has GLX.
    Image,
    /// The one built into this program, which has no GLX: the image has none.
    Own,
    /// The one built in, in place of the image's, which did not start, for the reason given.
    OwnForImage(String),
}

impl Server {
    /// Start `:display` with one `width`×`height` screen at 24 bits, and wait for it to be up: on
    /// the image's Xvfb when it has one that starts, and else on the one built in.
    pub fn start(display: u16, width: u16, height: u16) -> Result<Self, String> {
        Self::start_on(display, width, height, &env_path())
    }

    /// [`start`](Self::start), with the image's Xvfb looked for in the directories of `path`.
    fn start_on(display: u16, width: u16, height: u16, path: &OsStr) -> Result<Self, String> {
        let Some(image_xvfb) = find("Xvfb", path) else {
            return Self::start_with(display, width, height, None);
        };
        Self::start_with(display, width, height, Some(&image_xvfb)).or_else(|why| {
            let mut server = Self::start_with(display, width, height, None)
                .map_err(|own| format!("{why}\n{own}"))?;
            server.running = Running::OwnForImage(why);
            Ok(server)
        })
    }

    /// Start `:display` on the image's Xvfb at `image_xvfb`, or on the one built in.
    fn start_with(
        display: u16,
        width: u16,
        height: u16,
        image_xvfb: Option<&Path>,
    ) -> Result<Self, String> {
        let dir = dir(display);
        std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        let framebuffer = framebuffer_path(display);
        let _ = std::fs::remove_file(&framebuffer);
        let log_path = dir.join("Xvfb.log");
        let log = std::fs::File::create(&log_path)
            .map_err(|e| format!("creating {}: {e}", log_path.display()))?;

        let what = match image_xvfb {
            Some(path) => format!("the image's X server at {}", path.display()),
            None => format!("{}'s own X server", crate::NAME),
        };
        let (mut command, _program) = command(image_xvfb)?;
        // The X server writes its display's number here once it takes connections, its start done.
        // Its socket and screen are up early in that start, before a keymap it cannot compile ends
        // it, so they do not say it started. With -displayfd it writes no /tmp/.X<n>-lock; another
        // server on the display still fails, at its socket.
        let (mut said, saying) = pipe()?;
        let saying_fd = saying.as_raw_fd();
        command.arg("-displayfd").arg(saying_fd.to_string());
        // SAFETY: `fcntl` is async-signal-safe, and clears close-on-exec in the child alone.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(saying_fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
            .arg(format!(":{display}"))
            .args(["-screen", "0", &format!("{width}x{height}x24")])
            .arg("-fbdir")
            .arg(&dir)
            .args(["-nolisten", "tcp"])
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log);
        crate::die_with_parent(&mut command);
        let child = command
            .spawn()
            .map_err(|e| format!("starting {what}: {e}"))?;
        drop(saying);
        let mut server = Self {
            child,
            framebuffer,
            running: match image_xvfb {
                Some(_) => Running::Image,
                None => Running::Own,
            },
        };

        let deadline = Instant::now() + START_TIMEOUT;
        let mut up = false;
        loop {
            // Read before the check, so that the pass which hears the number ends the wait.
            up |= said.read(&mut [0; 8]).is_ok_and(|n| n > 0);
            if up && server.framebuffer.exists() {
                break;
            }
            if let Ok(Some(status)) = server.child.try_wait() {
                return Err(format!(
                    "{what} ended as it started ({status}):\n{}",
                    tail(&log_path)
                ));
            }
            if Instant::now() > deadline {
                server.stop();
                return Err(format!(
                    "{what} was not up after {}s:\n{}",
                    START_TIMEOUT.as_secs(),
                    tail(&log_path)
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(server)
    }

    pub fn framebuffer(&self) -> &Path {
        &self.framebuffer
    }

    /// Which Xvfb runs: only the image's has GLX.
    pub fn running(&self) -> &Running {
        &self.running
    }

    /// Wait for the X server to end, which is an error: nothing here ends it but [`stop`].
    ///
    /// [`stop`]: Self::stop
    pub fn wait(&mut self) -> Result<(), String> {
        let status = self.child.wait().map_err(|e| e.to_string())?;
        Err(format!("the X server ended ({status})"))
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What runs the X server: the image's Xvfb at `image_xvfb`, or else the one built in, from a
/// memfd, which is answered too, to be kept open until the server has started. A memfd writes
/// nothing where the image keeps its files, and a `noexec` /tmp stops nothing. It is closed on
/// exec, which the kernel does only once it has the program open.
fn command(image_xvfb: Option<&Path>) -> Result<(Command, Option<File>), String> {
    if let Some(path) = image_xvfb {
        return Ok((Command::new(path), None));
    }
    // SAFETY: a name with its NUL, and flags.
    let fd = unsafe { libc::memfd_create(c"Xvfb".as_ptr(), libc::MFD_CLOEXEC) };
    if fd == -1 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: a fd just opened, which nothing else owns.
    let mut program = unsafe { File::from_raw_fd(fd) };
    program
        .write_all(PROGRAM)
        .map_err(|e| format!("writing Xvfb: {e}"))?;
    let mut command = Command::new(format!("/proc/self/fd/{}", program.as_raw_fd()));
    command.arg0("Xvfb");
    Ok((command, Some(program)))
}

/// A pipe for `-displayfd`, whose ends neither block nor stay open across an exec.
fn pipe() -> Result<(File, OwnedFd), String> {
    let mut fds = [0; 2];
    // SAFETY: room for the two fds it writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == -1 {
        return Err(format!("pipe2: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: two fds just opened, which nothing else owns.
    Ok(unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// `PATH`, or [`DEFAULT_PATH`] when nothing sets it.
fn env_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_else(|| DEFAULT_PATH.into())
}

/// The first file named `name` in the directories of `path` that may be run. A directory named
/// relatively is passed over, so that what runs does not depend on where this was started.
fn find(name: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| {
            std::fs::metadata(file)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// The last lines of the X server's log, for an error that says why it did not start.
fn tail(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(15)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own under the system's temporary one, with `files` in it, each made
    /// with its mode.
    fn dir_with(name: &str, files: &[(&str, u32)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("display-find-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, mode) in files {
            let file = dir.join(file);
            std::fs::write(&file, "").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(*mode)).unwrap();
        }
        dir
    }

    #[test]
    fn the_first_xvfb_on_the_path_that_may_be_run_is_found() {
        let none = dir_with("none", &[]);
        let unrunnable = dir_with("unrunnable", &[("Xvfb", 0o644)]);
        let first = dir_with("first", &[("Xvfb", 0o755)]);
        let second = dir_with("second", &[("Xvfb", 0o755)]);
        let path = std::env::join_paths([&none, &unrunnable, &first, &second]).unwrap();
        assert_eq!(find("Xvfb", &path), Some(first.join("Xvfb")));
        for dir in [none, unrunnable, first, second] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn no_xvfb_is_found_where_there_is_none_or_only_a_directory_of_that_name() {
        let dir = dir_with("dir", &[]);
        std::fs::create_dir(dir.join("Xvfb")).unwrap();
        let path = std::env::join_paths([&dir]).unwrap();
        assert_eq!(find("Xvfb", &path), None);
        assert_eq!(find("Xvfb", OsStr::new("")), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_directory_the_path_names_relatively_is_passed_over() {
        let dir = dir_with("relative", &[("Xvfb", 0o755)]);
        // The directory as named from the working directory: up to the root, then down to it.
        let up: PathBuf = std::env::current_dir()
            .unwrap()
            .components()
            .skip(1)
            .map(|_| "..")
            .collect();
        let relative = up.join(dir.strip_prefix("/").unwrap());
        assert!(relative.join("Xvfb").is_file(), "{relative:?}");
        let path = std::env::join_paths([&relative]).unwrap();
        assert_eq!(find("Xvfb", &path), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_xvfb_built_in_runs_in_place_of_an_images_that_does_not_start() {
        let dir = dir_with("failing", &[("Xvfb", 0o755)]);
        let xvfb = dir.join("Xvfb");
        // Its socket and screen are up before it ends, as an Xvfb's are before it compiles its
        // keymap.
        let script = "#!/bin/sh\n\
            mkdir -p -m 1777 /tmp/.X11-unix && rm -f /tmp/.X11-unix/X197\n\
            : > /tmp/.X11-unix/X197 && : > /tmp/display-197/Xvfb_screen0\n\
            sleep 0.2\n\
            echo no screen here >&2\n\
            exit 1\n";
        std::fs::write(&xvfb, script).unwrap();
        let path = std::env::join_paths([&dir]).unwrap();

        let mut server = Server::start_on(197, 64, 48, &path).unwrap();
        let Running::OwnForImage(why) = server.running() else {
            panic!("{:?}", server.running());
        };
        let said = format!(
            "the image's X server at {} ended as it started",
            xvfb.display()
        );
        assert!(why.contains(&said), "{why}");
        assert!(why.contains("no screen here"), "{why}");
        assert!(server.framebuffer().exists());
        server.stop();
        std::fs::remove_dir_all(dir).unwrap();
        // What the server, killed, leaves behind.
        let _ = std::fs::remove_dir_all("/tmp/display-197");
        let _ = std::fs::remove_file("/tmp/.X11-unix/X197");
    }
}
