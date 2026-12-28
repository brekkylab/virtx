//! What every test file stands on, as Python's `conftest.py` is: the library, opened once when
//! it is not this crate's, and the servers `cargo xtask fixture` serves, as it names them in
//! the environment; and the steps tests share. Each file uses what it needs of it.

#![allow(dead_code)]

use std::{
    env,
    future::Future,
    pin::pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    task::{Context, Poll, Wake},
    thread::{self, Thread},
};

use virtx::{Auth, Client, Event, Events, Sandbox, SandboxExecArgs, SandboxJobEntry};

/// The image every test that boots a sandbox pulls first.
pub const ALPINE: &str = "alpine:3.20";

/// Make the library the clients are made by ready: nothing with `embedded`, or else
/// [`library`] opened.
pub fn open() {
    #[cfg(not(feature = "embedded"))]
    virtx::load(library()).unwrap();
}

/// `$VIRTX_CORE_LIB`, or else `libvirtx_core` built now, from `virtx-cabi`.
#[cfg(not(feature = "embedded"))]
pub fn library() -> std::path::PathBuf {
    use std::{path::PathBuf, process::Command};

    static LIBRARY: OnceLock<PathBuf> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            if let Some(path) = env::var_os(virtx::LIBRARY_ENV) {
                return path.into();
            }
            // This binary is in `target/<profile>/deps`.
            let exe = env::current_exe().unwrap();
            let profile = exe.parent().unwrap().parent().unwrap();
            let mut build = Command::new(env!("CARGO"));
            build.args(["build", "-p", "virtx-cabi"]);
            if profile.ends_with("release") {
                build.arg("--release");
            }
            assert!(build.status().unwrap().success(), "building virtx-cabi");
            profile.join(format!(
                "{}virtx_core{}",
                env::consts::DLL_PREFIX,
                env::consts::DLL_SUFFIX
            ))
        })
        .clone()
}

/// The servers `cargo xtask fixture` serves, as it names them in the environment.
pub struct Fixture {
    pub stdio: String,
    pub url: String,
    pub token: String,
    pub project: String,
}

pub fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let var = |name: &str| {
            env::var(name).unwrap_or_else(|_| {
                panic!("{name} is not set: run these as `cargo xtask test -p virtx`")
            })
        };
        Fixture {
            stdio: var("VIRTX_TEST_STDIO"),
            url: var("VIRTX_TEST_URL"),
            token: var("VIRTX_TEST_TOKEN"),
            project: var("VIRTX_TEST_PROJECT"),
        }
    })
}

/// A client of a `virtx-stdio` of its own, the library opened first.
pub fn client() -> Client {
    open();
    Client::spawn(&fixture().stdio, [] as [&str; 0]).unwrap()
}

/// A client of the fixture's `virtx-server-tcp`, with its token and project, the library
/// opened first.
pub fn tcp_client() -> Client {
    open();
    let Fixture {
        url,
        token,
        project,
        ..
    } = fixture();
    let token = Auth::Bearer {
        token: token.clone(),
    };
    Client::connect(url, token, Some(project)).unwrap()
}

/// What `cmd` wrote in `sandbox`, a line at a time, stdout and stderr alike, and its exit code.
pub fn run(sandbox: &Sandbox, cmd: &[&str]) -> (Vec<String>, i32) {
    let job = sandbox
        .exec(&SandboxExecArgs::new(cmd.iter().copied()))
        .wait()
        .unwrap();
    let mut lines = Vec::new();
    for entry in entries(job.log(None)) {
        match entry.entry {
            SandboxJobEntry::Stdout(line) | SandboxJobEntry::Stderr(line) => lines.push(line),
            SandboxJobEntry::End(end) => return (lines, end.code),
            _ => {}
        }
    }
    panic!("a job's log ends with its end")
}

/// A name no other test gives, of this file or another: each file is a process of its own.
pub fn unique(what: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("test-{what}-{}-{n}", std::process::id())
}

/// The digest the tag `reference` points at, if it is there. A server may answer a reference
/// in full, as `docker.io/library/alpine:3.20` for `alpine:3.20`: each is read as named here.
pub fn tagged(client: &Client, reference: &str) -> Option<String> {
    let familiar = |listed: &str| {
        let Some(rest) = listed.strip_prefix("docker.io/") else {
            return listed.to_owned();
        };
        match rest.strip_prefix("library/") {
            Some(name) if !name.contains('/') => name.to_owned(),
            _ => rest.to_owned(),
        }
    };
    let images = client.list_image().wait().unwrap();
    images
        .into_iter()
        .find(|image| familiar(&image.reference) == reference)
        .map(|image| image.digest)
}

/// [`ALPINE`] on the server, pulled unless it is there already, and its digest. Docker Hub
/// limits the pulls an address makes, so a test that only needs the image takes the one there.
pub fn alpine(client: &Client) -> String {
    // One pull at a time: the second finds the first's, and Docker Hub counts one.
    static PULL: Mutex<()> = Mutex::new(());
    let _pull = PULL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(digest) = tagged(client, ALPINE) {
        return digest;
    }
    client
        .pull_image(ALPINE, None)
        .complete(false)
        .wait()
        .unwrap_or_else(|error| panic!("pulling {ALPINE} failed: {error}"))
}

/// Each entry of `log`, to its end.
pub fn entries<E: serde::de::DeserializeOwned>(
    mut log: Events<virtx::LogEntry<E>>,
) -> Vec<virtx::LogEntry<E>> {
    let mut entries = Vec::new();
    while let Some(entry) = log.wait_next() {
        entries.push(entry.unwrap());
    }
    entries
}

/// Each entry of a failed job's `log` before the error it ends with, and that error.
pub fn failure<E: serde::de::DeserializeOwned + std::fmt::Debug>(
    mut log: Events<virtx::LogEntry<E>>,
) -> (Vec<virtx::LogEntry<E>>, virtx::Error) {
    let mut entries = Vec::new();
    while let Some(entry) = log.wait_next() {
        match entry {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                assert!(log.wait_next().is_none(), "an entry after the error");
                return (entries, error);
            }
        }
    }
    panic!("a failed job's log ends with its error: {entries:?}")
}

/// What a stream of the client's own, such as a download, gave last.
pub fn output<T: serde::de::DeserializeOwned>(mut events: Events<Event<T, String>>) -> T {
    while let Some(event) = events.wait_next() {
        if let Event::Output(output) = event.unwrap() {
            return output;
        }
    }
    panic!("a stream ended without its output")
}

/// Polls `future` on this thread until it is ready, parking between wakes.
pub fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Arc::new(Unpark(thread::current())).into();
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

/// Whether a process of this host has `named` on its command line.
pub fn process_running(named: &str) -> bool {
    use std::process::{Command, Stdio};

    #[cfg(unix)]
    let mut find = Command::new("pgrep");
    #[cfg(unix)]
    find.args(["-f", named]);
    // Given in the environment, so that PowerShell's own command line does not have it.
    #[cfg(windows)]
    let mut find = Command::new("powershell");
    #[cfg(windows)]
    find.env("NAMED", named).args([
        "-NoProfile",
        "-Command",
        "$ErrorActionPreference = 'Stop'; \
         $found = Get-CimInstance Win32_Process | \
         Where-Object { $_.CommandLine -and $_.CommandLine.Contains($env:NAMED) }; \
         if ($found) { exit 0 } else { exit 1 }",
    ]);
    find.stdout(Stdio::null()).status().unwrap().success()
}
