//! The X server: Xvfb, the image's own when it has one and else one built into this program,
//! its screen in a file.

use std::{
    ffi::OsStr,
    fs::File,
    io::Write as _,
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{fs::PermissionsExt as _, process::CommandExt as _},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// How long the X server has to put up its socket and its screen.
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
/// distribution builds with GLX, is run in its place when there is one.
const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/Xvfb"));

/// Where the image's Xvfb is looked for when nothing sets `PATH`.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// A running X server.
pub struct Server {
    child: Child,
    framebuffer: PathBuf,
    /// The image's Xvfb, when it is the one running; `None` for the one built in.
    image_xvfb: Option<PathBuf>,
}

impl Server {
    /// Start `:display` with one `width`×`height` screen at 24 bits, and wait for it to be up.
    pub fn start(display: u16, width: u16, height: u16) -> Result<Self, String> {
        let dir = dir(display);
        std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        let framebuffer = framebuffer_path(display);
        let _ = std::fs::remove_file(&framebuffer);
        let log_path = dir.join("Xvfb.log");
        let log = std::fs::File::create(&log_path)
            .map_err(|e| format!("creating {}: {e}", log_path.display()))?;

        let image_xvfb = find("Xvfb", &env_path());
        let what = match &image_xvfb {
            Some(path) => format!("the image's X server, {}", path.display()),
            None => "the X server".to_owned(),
        };
        let (mut command, _program) = command(image_xvfb.as_deref())?;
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
        let mut server = Self {
            child,
            framebuffer,
            image_xvfb,
        };

        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
        let deadline = Instant::now() + START_TIMEOUT;
        while !(socket.exists() && server.framebuffer.exists()) {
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

    /// The image's Xvfb, when it is the one running, which has GLX; `None` when it is the one
    /// built into this program, which has not.
    pub fn image_xvfb(&self) -> Option<&Path> {
        self.image_xvfb.as_deref()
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
}
