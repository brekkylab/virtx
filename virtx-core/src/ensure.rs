//! Fetching the server this client matches, when this host has none.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use crate::Error;

/// Where a release's assets hang, unless `$VIRTX_DIST_URL` says otherwise:
/// `<base>/v<version>/<asset>`.
const DIST_URL: &str = "https://github.com/brekkylab/virtx/releases/download";

/// How long a fetch waits before it gives up, so a release server that stops answering or
/// sends too slowly to finish, or another caller's fetch that does not end, fails the call
/// rather than holding it.
#[derive(Clone, Copy)]
struct Patience {
    /// For a connection to the release server.
    connect: Duration,
    /// For an answer: its head since the request, connecting and redirects included, and each
    /// next part of its body since the last.
    read: Duration,
    /// For an answer whole, from the request to the end of its body, however steadily the body
    /// comes.
    whole: Duration,
    /// For the lock another caller holds while it fetches the same version.
    lock: Duration,
    /// How many times a fetch is tried, the first included, while it fails for a reason that
    /// may pass.
    attempts: u32,
    /// The wait before the second try, doubled before each next one and each with up to half
    /// as much again at random.
    backoff: Duration,
    /// The longest any one wait between tries is, a server's `Retry-After` included, so the
    /// waits alone stay well within `lock`, which callers in other processes wait on meanwhile.
    longest_wait: Duration,
}

const PATIENCE: Patience = Patience {
    connect: Duration::from_secs(10),
    read: Duration::from_secs(30),
    // Enough for `virtx-stdio`'s linux-x86_64 archive, 31 MiB on 2026-11-17, at 150 kbit/s.
    whole: Duration::from_secs(30 * 60),
    lock: Duration::from_secs(300),
    // Waits of about 1 s, 2 s and 4 s; 90 s at most if the server asks for longer.
    attempts: 4,
    backoff: Duration::from_secs(1),
    longest_wait: Duration::from_secs(30),
};

/// The server's file name on this host.
fn server_file() -> String {
    format!("virtx-stdio{}", std::env::consts::EXE_SUFFIX)
}

/// The path of `virtx-stdio`, the server of this client's version, fetched into the cache if it
/// is not there yet.
///
/// The server and the client are released together, under one tag, so the server a client
/// matches is the one of its own version: `v<version>` of this crate, and `$VIRTX_STDIO_VERSION`
/// to name another. It is kept under [`cache_root`]`/virtx-stdio/<version>/bin/`, one directory
/// per version, so a client that is upgraded fetches its own server and never runs an older
/// one left behind. **Present is enough**: a version's `bin/` that has `virtx-stdio` is left
/// alone.
///
/// `$VIRTX_STDIO` names a server to use as it is, fetching nothing -- one built here, say.
///
/// # Release layout
///
/// One archive per platform among a release's assets, holding what `bin/` needs, and
/// `SHA256SUMS` over the archives, which the archive is checked against before anything is
/// placed:
///
/// ```text
/// <base>/v<version>/virtx-stdio-<os>-<arch>.tar.gz
/// <base>/v<version>/SHA256SUMS
/// ```
///
/// `<os>`/`<arch>` are as [`std::env::consts`] spells them. `<base>` is GitHub's releases
/// unless `$VIRTX_DIST_URL` says otherwise.
pub async fn ensure_virtx() -> Result<PathBuf, Error> {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if let Some(named) = env("VIRTX_STDIO") {
        let path = PathBuf::from(named);
        if !path.is_file() {
            return Err(Error::Client(format!(
                "$VIRTX_STDIO: {} is not a file",
                path.display()
            )));
        }
        return Ok(path);
    }
    let version = env("VIRTX_STDIO_VERSION").unwrap_or_else(|| env!("CARGO_PKG_VERSION").into());
    let base = env("VIRTX_DIST_URL").unwrap_or_else(|| DIST_URL.into());
    let root = cache_root().join("virtx-stdio").join(&version);
    ensure_in(&root, &base, &version, PATIENCE).await
}

/// [`ensure_virtx`] for the version `version`, kept under `root`, from the release at
/// `<base>/v<version>/`, waiting as long as `patience` allows.
///
/// Fetching is one process at a time, under a lock file in `root`, so concurrent callers --
/// threads of one process or processes -- fetch once between them and the rest find the
/// server placed. A fetch unpacks into a staging directory of its own in `root` and moves
/// each entry into `bin/` by rename, the server last: a reader of `bin/` sees whole files
/// only, and one that finds the server finds the rest.
///
/// Each file is fetched as [`fetch`] does, tried again while the release server fails in a way
/// that may pass: a short outage of its CDN costs the call seconds, not the call.
async fn ensure_in(
    root: &Path,
    base: &str,
    version: &str,
    patience: Patience,
) -> Result<PathBuf, Error> {
    let server = server_file();
    let bin = root.join("bin");
    let placed = bin.join(&server);
    if placed.is_file() {
        return Ok(placed);
    }

    fs::create_dir_all(root).map_err(here(format!("creating {}", root.display())))?;
    let lock_path = root.join(".lock");
    let Some(_lock) = lock(&lock_path, &placed, version, patience.lock).await? else {
        return Ok(placed);
    };
    // Another process may have placed it and let go since the first look.
    if placed.is_file() {
        return Ok(placed);
    }

    let client = reqwest::Client::builder()
        .connect_timeout(patience.connect)
        .read_timeout(patience.read)
        .timeout(patience.whole)
        .build()
        .map_err(|e| Error::Client(format!("making an HTTP client: {}", reason(e))))?;
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let asset = format!("virtx-stdio-{platform}.tar.gz");
    let release = format!("{}/v{version}", base.trim_end_matches('/'));
    let unpublished = || format!("no virtx-stdio release v{version} is published for {platform}");
    let sums = fetch(&client, &format!("{release}/SHA256SUMS"), patience, || {
        format!("no virtx-stdio release v{version} is published")
    })
    .await?;
    let expected = checksum_for(&sums, &asset)?.ok_or_else(|| Error::Client(unpublished()))?;
    let archive = fetch(
        &client,
        &format!("{release}/{asset}"),
        patience,
        unpublished,
    )
    .await?;
    let actual = format!("{:x}", Sha256::digest(&archive));
    if actual != expected {
        return Err(Error::Client(format!(
            "{asset} of v{version} does not match its SHA256SUMS: {actual} != {expected}"
        )));
    }

    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || unpack(&archive, &root, &server))
        .await
        .map_err(|e| Error::Client(format!("unpacking virtx-stdio: {e}")))??;
    Ok(placed)
}

/// The lock file at `path`, locked, waiting up to `deadline` for the caller fetching `version`
/// that holds it; or `None` if that caller places the server at `placed` before letting go.
async fn lock(
    path: &Path,
    placed: &Path,
    version: &str,
    deadline: Duration,
) -> Result<Option<fs::File>, Error> {
    let lock = fs::File::create(path).map_err(here(format!("creating {}", path.display())))?;
    let since = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(fs::TryLockError::WouldBlock) if placed.is_file() => return Ok(None),
            Err(fs::TryLockError::WouldBlock) if since.elapsed() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(Error::Client(format!(
                    "another fetch of virtx-stdio v{version} has held {} for {deadline:?}",
                    path.display()
                )));
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(here(format!("locking {}", path.display()))(e));
            }
        }
    }
}

/// GET `url` with `client`, whole, tried up to `patience.attempts` times while it fails in a way
/// that may pass: the request not sent or the answer not read, short of `whole` running out;
/// `408`, `429`, a `5xx`, or a status past the registered ones, such as the `618` GitHub's
/// release CDN has answered. Between tries it waits `patience.backoff`, doubled each time and
/// jittered, or what the answer's `Retry-After` says in seconds, either at most
/// `patience.longest_wait`.
///
/// Nothing there, a `404`, is [`Error::Client`] at once, starting with what `missing` says. Any
/// other failure is [`Error::Transport`]: at once for one a next try would only repeat, another
/// `4xx`, `whole` run out or a `url` that does not parse, and after the last try otherwise. Every
/// error names `url`, and a transport error how many tries were made.
async fn fetch(
    client: &reqwest::Client,
    url: &str,
    patience: Patience,
    missing: impl FnOnce() -> String,
) -> Result<Vec<u8>, Error> {
    let mut attempts = 0;
    let why = loop {
        attempts += 1;
        match fetch_once(client, url, patience.whole).await {
            Ok(body) => return Ok(body),
            Err(Failure::Missing(status)) => {
                return Err(Error::Client(format!(
                    "{}: fetching {url}: {status}",
                    missing()
                )));
            }
            Err(Failure::Passing { retry_after, .. }) if attempts < patience.attempts => {
                tokio::time::sleep(wait(patience, attempts, retry_after)).await;
            }
            Err(Failure::Passing { why, .. } | Failure::Lasting(why)) => break why,
        }
    };
    let s = if attempts == 1 { "" } else { "s" };
    Err(Error::Transport(format!(
        "{why}, after {attempts} attempt{s}"
    )))
}

/// Why one try of [`fetch`] failed.
enum Failure {
    /// The server has nothing at the URL.
    Missing(reqwest::StatusCode),
    /// A failure that may pass, and how long the server asked to be left before the next try.
    Passing {
        why: String,
        retry_after: Option<Duration>,
    },
    /// A failure a next try would only repeat.
    Lasting(String),
}

/// One GET of `url` with `client`, whole, which `client` gives up on once `whole` is spent.
async fn fetch_once(
    client: &reqwest::Client,
    url: &str,
    whole: Duration,
) -> Result<Vec<u8>, Failure> {
    let since = Instant::now();
    let failure = |doing: &str, e: reqwest::Error| {
        // A builder error is a request that could not be made, such as a URL that does not parse.
        let lasting = e.is_builder() || (e.is_timeout() && since.elapsed() >= whole);
        let why = format!("{doing} {url}: {}", reason(e));
        if lasting {
            Failure::Lasting(why)
        } else {
            Failure::Passing {
                why,
                retry_after: None,
            }
        }
    };
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| failure("fetching", e))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(Failure::Missing(status));
    }
    if !status.is_success() {
        let why = format!("fetching {url}: {status}");
        // `500..` takes in every status past the registered ones, which end at 599.
        return Err(match status.as_u16() {
            408 | 429 | 500.. => Failure::Passing {
                why,
                retry_after: retry_after(&response),
            },
            _ => Failure::Lasting(why),
        });
    }
    let body = response.bytes().await.map_err(|e| failure("reading", e))?;
    Ok(body.to_vec())
}

/// The wait `response`'s `Retry-After` asks for, if it gives one in seconds.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(reqwest::header::RETRY_AFTER)?;
    let seconds = value.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds))
}

/// The wait after `attempts` failed tries: `retry_after` if the server gave one, else
/// `patience.backoff` doubled for each try after the first, plus up to half of it again at
/// random, so callers that failed together do not try again together; either at most
/// `patience.longest_wait`.
fn wait(patience: Patience, attempts: u32, retry_after: Option<Duration>) -> Duration {
    use std::hash::BuildHasher as _;

    let wait = retry_after.unwrap_or_else(|| {
        let backoff = patience
            .backoff
            .saturating_mul(1 << attempts.saturating_sub(1).min(16));
        // A fresh `RandomState` is keyed apart from every other, which is random enough here.
        let random = std::collections::hash_map::RandomState::new().hash_one(attempts);
        let fraction = (random >> 11) as f64 / (1u64 << 53) as f64;
        backoff + backoff.mul_f64(fraction / 2.0)
    });
    wait.min(patience.longest_wait)
}

/// `error` and each error under it, joined by `: `. reqwest's own text says what it was doing,
/// `error sending request for url (…)`, and leaves why, `operation timed out` for one, to the
/// errors under it.
fn reason(error: reqwest::Error) -> String {
    format!("{:#}", anyhow::Error::new(error))
}

/// The checksum `sums`, a `SHA256SUMS` as `sha256sum` writes it, gives for `name`, if any.
fn checksum_for(sums: &[u8], name: &str) -> Result<Option<String>, Error> {
    let sums = std::str::from_utf8(sums)
        .map_err(|e| Error::Client(format!("SHA256SUMS is not UTF-8: {e}")))?;
    Ok(sums
        .lines()
        .filter_map(|line| {
            let (sum, file) = line.split_once(' ')?;
            (file.trim_start_matches([' ', '*']) == name).then(|| sum.to_string())
        })
        .next())
}

/// Unpack `archive` into a staging directory in `root` and move its entries into `bin/`, `server`
/// last. The staging directory is this process's own and on the same filesystem, so every move
/// is a rename.
fn unpack(archive: &[u8], root: &Path, server: &str) -> Result<(), Error> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let part = root.join(format!(".part-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&part).map_err(here(format!("creating {}", part.display())))?;
    let moved = (|| {
        tar::Archive::new(flate2::read::GzDecoder::new(archive))
            .unpack(&part)
            .map_err(here("unpacking the virtx-stdio archive"))?;
        if !part.join(server).is_file() {
            return Err(Error::Client(format!(
                "the virtx-stdio archive has no {server}"
            )));
        }

        let bin = root.join("bin");
        fs::create_dir_all(&bin).map_err(here(format!("creating {}", bin.display())))?;
        let reading = || here(format!("reading {}", part.display()));
        for entry in fs::read_dir(&part).map_err(reading())? {
            let entry = entry.map_err(reading())?;
            if entry.file_name() != server {
                replace(&entry.path(), &bin.join(entry.file_name()))?;
            }
        }
        replace(&part.join(server), &bin.join(server))
    })();
    let _ = fs::remove_dir_all(&part);
    moved
}

/// Rename `from` over `to`. A rename replaces a file but not a directory, so an old directory
/// is removed first.
fn replace(from: &Path, to: &Path) -> Result<(), Error> {
    if from.is_dir() && to.is_dir() {
        fs::remove_dir_all(to).map_err(here(format!("removing {}", to.display())))?;
    }
    fs::rename(from, to).map_err(here(format!(
        "moving {} to {}",
        from.display(),
        to.display()
    )))
}

/// Why `what`, on this machine, failed.
fn here(what: impl std::fmt::Display) -> impl FnOnce(io::Error) -> Error {
    move |e| Error::Client(format!("{what}: {e}"))
}

/// Where virtx keeps what it keeps on this host: `$VIRTX_HOME`, or a `virtx` directory in the
/// platform's cache directory -- `~/Library/Caches` on macOS, `%LOCALAPPDATA%` (else
/// `%USERPROFILE%\AppData\Local`) on Windows, `$XDG_CACHE_HOME` or `~/.cache` elsewhere.
pub fn cache_root() -> PathBuf {
    if let Some(named) = std::env::var_os("VIRTX_HOME") {
        return PathBuf::from(named);
    }
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default())
                .join("AppData")
                .join("Local")
        });
    #[cfg(target_os = "macos")]
    let base = PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join("Library")
        .join("Caches");
    #[cfg(not(any(windows, target_os = "macos")))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    base.join("virtx")
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        },
    };

    use axum::{
        Router,
        extract::State,
        http::StatusCode,
        response::{IntoResponse as _, Response},
        routing::get,
    };

    use super::*;
    use crate::Source;

    /// A release at `v1.2.3` of an archive holding `virtx-stdio`, `libkrunfw` and `abin/`, served
    /// over HTTP with its `SHA256SUMS`, counting the fetches of each.
    struct Release {
        base: String,
        fetches: Arc<AtomicUsize>,
        sums_fetches: Arc<AtomicUsize>,
    }

    /// What the release's `SHA256SUMS` answers its first `times` fetches in place of the sums:
    /// `status`, with `retry_after` as its `Retry-After` if any.
    struct Failing {
        status: StatusCode,
        times: usize,
        retry_after: Option<&'static str>,
    }

    async fn release(sums: Option<Vec<u8>>) -> Release {
        failing_release(sums, None).await
    }

    async fn failing_release(sums: Option<Vec<u8>>, failing: Option<Failing>) -> Release {
        let server = server_file();
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut file = |name: &str, data: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, name, data).unwrap();
        };
        file(&server, b"#!/bin/sh\necho server\n");
        file("libkrunfw.6.dylib", b"kernel");
        file("abin/index", b"index");
        let archive = tar.into_inner().unwrap().finish().unwrap();
        let asset = format!(
            "virtx-stdio-{}-{}.tar.gz",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        let sums = sums
            .unwrap_or_else(|| format!("{:x}  {asset}\n", Sha256::digest(&archive)).into_bytes());

        let fetches = Arc::new(AtomicUsize::new(0));
        let sums_fetches = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&fetches);
        let sums_counted = Arc::clone(&sums_fetches);
        let failing = Arc::new(failing);
        let app = Router::new()
            .route(
                "/v1.2.3/SHA256SUMS",
                get(async move || -> Response {
                    let fetched = sums_counted.fetch_add(1, SeqCst);
                    match &*failing {
                        Some(failing) if fetched < failing.times => {
                            let mut response = failing.status.into_response();
                            if let Some(after) = failing.retry_after {
                                response
                                    .headers_mut()
                                    .insert("retry-after", after.parse().unwrap());
                            }
                            response
                        }
                        _ => sums.clone().into_response(),
                    }
                }),
            )
            .route(
                &format!("/v1.2.3/{asset}"),
                get(async move |State(fetches): State<Arc<AtomicUsize>>| {
                    fetches.fetch_add(1, SeqCst);
                    archive.clone()
                }),
            )
            .with_state(counted);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app).into_future());
        Release {
            base: format!("http://{address}"),
            fetches,
            sums_fetches,
        }
    }

    fn fresh_root() -> PathBuf {
        std::env::temp_dir().join(format!("virtx-ensure-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn fetches_once_and_places_the_whole_set() {
        let release = release(None).await;
        let root = fresh_root();

        let placed = ensure_in(&root, &release.base, "1.2.3", PATIENCE)
            .await
            .unwrap();
        assert_eq!(placed, root.join("bin").join(server_file()));
        assert_eq!(fs::read(&placed).unwrap(), b"#!/bin/sh\necho server\n");
        assert_eq!(
            fs::read(root.join("bin/libkrunfw.6.dylib")).unwrap(),
            b"kernel"
        );
        assert_eq!(fs::read(root.join("bin/abin/index")).unwrap(), b"index");
        assert!(
            !fs::read_dir(&root).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".part")),
            "the staging directory is gone"
        );

        let again = ensure_in(&root, &release.base, "1.2.3", PATIENCE)
            .await
            .unwrap();
        assert_eq!(again, placed);
        assert_eq!(release.fetches.load(SeqCst), 1, "present is enough");
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn concurrent_calls_fetch_once_between_them() {
        let release = release(None).await;
        let root = fresh_root();

        let calls = (0..8).map(|_| {
            let (root, base) = (root.clone(), release.base.clone());
            tokio::spawn(async move { ensure_in(&root, &base, "1.2.3", PATIENCE).await })
        });
        let mut placed = Vec::new();
        for call in calls {
            placed.push(call.await.unwrap().unwrap());
        }
        assert!(placed.iter().all(|p| *p == placed[0]));
        assert!(placed[0].is_file());
        assert_eq!(release.fetches.load(SeqCst), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn an_archive_that_does_not_match_its_sum_places_nothing() {
        let wrong = format!(
            "{:064x}  virtx-stdio-{}-{}.tar.gz\n",
            0,
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        let release = release(Some(wrong.into_bytes())).await;
        let root = fresh_root();

        let error = ensure_in(&root, &release.base, "1.2.3", PATIENCE)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not match its SHA256SUMS"), "{error}");
        assert!(!root.join("bin").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_version_with_no_release_says_so() {
        let release = release(None).await;
        let root = fresh_root();

        let error = ensure_in(&root, &release.base, "9.9.9", PATIENCE)
            .await
            .unwrap_err();
        assert_eq!(error.source_kind(), Source::Client, "{error}");
        let error = error.to_string();
        assert!(
            error.contains("no virtx-stdio release v9.9.9 is published"),
            "{error}"
        );
        let url = format!("{}/v9.9.9/SHA256SUMS", release.base);
        assert!(error.contains(&url), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// [`PATIENCE`] cut short, so a test waits a fraction of a second.
    const SHORT: Patience = Patience {
        connect: Duration::from_secs(2),
        read: Duration::from_millis(300),
        whole: Duration::from_secs(2),
        lock: Duration::from_millis(300),
        attempts: 3,
        backoff: Duration::from_millis(10),
        longest_wait: Duration::from_millis(200),
    };

    #[test]
    fn the_wait_doubles_with_jitter_up_to_the_longest() {
        for (attempts, backoff) in [(1, 1), (2, 2), (3, 4)] {
            let backoff = Duration::from_secs(backoff);
            let waits: Vec<_> = (0..100).map(|_| wait(PATIENCE, attempts, None)).collect();
            assert!(
                waits.iter().all(|w| *w >= backoff && *w <= backoff * 3 / 2),
                "after {attempts}: {waits:?}"
            );
            assert!(
                waits.iter().any(|w| *w != waits[0]),
                "jittered after {attempts}: {waits:?}"
            );
        }
        // Doubled past `longest_wait`, the backoff is cut to it.
        assert_eq!(wait(PATIENCE, 10, None), PATIENCE.longest_wait);

        let asked = |seconds| Some(Duration::from_secs(seconds));
        assert_eq!(wait(PATIENCE, 1, asked(5)), Duration::from_secs(5));
        assert_eq!(wait(PATIENCE, 1, asked(3600)), PATIENCE.longest_wait);
    }

    #[tokio::test]
    async fn a_base_that_is_no_url_is_not_tried_again() {
        let root = fresh_root();

        let error = ensure_in(&root, "not-a-url", "1.2.3", SHORT)
            .await
            .unwrap_err();
        assert_eq!(error.source_kind(), Source::Transport, "{error}");
        let error = error.to_string();
        assert!(error.contains("not-a-url/v1.2.3/SHA256SUMS"), "{error}");
        assert!(error.contains("after 1 attempt"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_release_server_that_fails_for_a_while_is_tried_again() {
        // 618 is what GitHub's release CDN answered during an outage.
        for status in [618, 503, 429, 408] {
            let release = failing_release(
                None,
                Some(Failing {
                    status: StatusCode::from_u16(status).unwrap(),
                    times: 2,
                    retry_after: None,
                }),
            )
            .await;
            let root = fresh_root();

            let placed = ensure_in(&root, &release.base, "1.2.3", SHORT)
                .await
                .unwrap_or_else(|e| panic!("{status}: {e}"));
            assert_eq!(placed, root.join("bin").join(server_file()));
            assert!(placed.is_file());
            assert_eq!(release.sums_fetches.load(SeqCst), 3, "{status}");
            assert_eq!(release.fetches.load(SeqCst), 1, "{status}");
            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[tokio::test]
    async fn a_release_server_that_keeps_failing_fails_the_fetch_after_every_attempt() {
        let release = failing_release(
            None,
            Some(Failing {
                status: StatusCode::SERVICE_UNAVAILABLE,
                times: usize::MAX,
                retry_after: None,
            }),
        )
        .await;
        let root = fresh_root();

        let error = ensure_in(&root, &release.base, "1.2.3", SHORT)
            .await
            .unwrap_err();
        assert_eq!(error.source_kind(), Source::Transport, "{error}");
        let error = error.to_string();
        let url = format!("{}/v1.2.3/SHA256SUMS", release.base);
        assert!(
            error.contains(&format!("fetching {url}: 503 Service Unavailable")),
            "{error}"
        );
        assert!(error.contains("after 3 attempts"), "{error}");
        assert_eq!(release.sums_fetches.load(SeqCst), 3);
        assert_eq!(release.fetches.load(SeqCst), 0);
        assert!(!root.join("bin").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_missing_file_or_a_refusal_is_not_tried_again() {
        for (status, source) in [
            (StatusCode::NOT_FOUND, Source::Client),
            (StatusCode::FORBIDDEN, Source::Transport),
            (StatusCode::BAD_REQUEST, Source::Transport),
        ] {
            let release = failing_release(
                None,
                Some(Failing {
                    status,
                    times: usize::MAX,
                    retry_after: None,
                }),
            )
            .await;
            let root = fresh_root();

            let error = ensure_in(&root, &release.base, "1.2.3", SHORT)
                .await
                .unwrap_err();
            assert_eq!(error.source_kind(), source, "{error}");
            let error = error.to_string();
            let url = format!("{}/v1.2.3/SHA256SUMS", release.base);
            assert!(error.contains(&url), "{error}");
            assert_eq!(
                error.contains("no virtx-stdio release v1.2.3 is published"),
                status == StatusCode::NOT_FOUND,
                "{error}"
            );
            assert_eq!(release.sums_fetches.load(SeqCst), 1, "{status}");
            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[tokio::test]
    async fn a_retry_after_sets_the_wait_up_to_the_longest() {
        let failing = |after| {
            Some(Failing {
                status: StatusCode::SERVICE_UNAVAILABLE,
                times: 1,
                retry_after: Some(after),
            })
        };

        let release = failing_release(None, failing("1")).await;
        let root = fresh_root();
        let patience = Patience {
            longest_wait: Duration::from_secs(5),
            ..SHORT
        };
        let since = Instant::now();
        ensure_in(&root, &release.base, "1.2.3", patience)
            .await
            .unwrap();
        assert!(since.elapsed() >= Duration::from_secs(1), "waited as asked");
        assert_eq!(release.sums_fetches.load(SeqCst), 2);
        fs::remove_dir_all(&root).unwrap();

        // An hour asked for is `longest_wait`, 200 ms.
        let release = failing_release(None, failing("3600")).await;
        let root = fresh_root();
        tokio::time::timeout(
            Duration::from_secs(10),
            ensure_in(&root, &release.base, "1.2.3", SHORT),
        )
        .await
        .expect("the wait is cut to the longest")
        .unwrap();
        assert_eq!(release.sums_fetches.load(SeqCst), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn an_answer_cut_short_is_tried_again() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // The first connection's answer ends a byte into its body; every later one is a 404.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let first = counted.fetch_add(1, SeqCst) == 0;
                tokio::spawn(async move {
                    let _ = stream.read(&mut [0; 4096]).await;
                    let answer: &[u8] = if first {
                        b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\n0"
                    } else {
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"
                    };
                    let _ = stream.write_all(answer).await;
                });
            }
        });
        let root = fresh_root();

        let error = ensure_in(&root, &base, "1.2.3", SHORT).await.unwrap_err();
        assert_eq!(error.source_kind(), Source::Client, "{error}");
        assert!(
            error
                .to_string()
                .contains("no virtx-stdio release v1.2.3 is published"),
            "{error}"
        );
        assert_eq!(connections.load(SeqCst), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_release_server_that_never_answers_fails_the_fetch_naming_its_url() {
        // Accepts every connection and holds it open without a byte.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let root = fresh_root();

        let error = tokio::time::timeout(
            Duration::from_secs(10),
            ensure_in(&root, &base, "1.2.3", SHORT),
        )
        .await
        .expect("the fetch gives up")
        .unwrap_err();
        assert_eq!(error.source_kind(), Source::Transport, "{error}");
        let error = error.to_string();
        assert!(
            error.contains(&format!("fetching {base}/v1.2.3/SHA256SUMS")),
            "{error}"
        );
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("after 3 attempts"), "{error}");
        assert!(!error.contains("is published"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_release_server_that_sends_too_slowly_to_finish_fails_the_fetch() {
        use tokio::io::AsyncWriteExt as _;

        // Answers every connection with a long body, a byte every 50 ms, each well within `read`.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counted.fetch_add(1, SeqCst);
                tokio::spawn(async move {
                    let head = b"HTTP/1.1 200 OK\r\ncontent-length: 1000000\r\n\r\n";
                    if stream.write_all(head).await.is_err() {
                        return;
                    }
                    while stream.write_all(b"0").await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                });
            }
        });
        let root = fresh_root();

        let error = tokio::time::timeout(
            Duration::from_secs(10),
            ensure_in(&root, &base, "1.2.3", SHORT),
        )
        .await
        .expect("the fetch gives up")
        .unwrap_err();
        assert_eq!(error.source_kind(), Source::Transport, "{error}");
        let error = error.to_string();
        assert!(
            error.contains(&format!("reading {base}/v1.2.3/SHA256SUMS")),
            "{error}"
        );
        assert!(error.contains("timed out"), "{error}");
        // `whole` spent, a next try would only spend it again.
        assert!(error.contains("after 1 attempt"), "{error}");
        assert_eq!(connections.load(SeqCst), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_release_that_does_not_answer_is_a_transport_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let root = fresh_root();

        let error = ensure_in(&root, &closed, "1.2.3", SHORT).await.unwrap_err();
        assert_eq!(error.source_kind(), Source::Transport, "{error}");
        assert!(error.to_string().contains("after 3 attempts"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_lock_held_past_the_deadline_fails_the_call_saying_so() {
        let release = release(None).await;
        let root = fresh_root();
        fs::create_dir_all(&root).unwrap();
        let held = fs::File::create(root.join(".lock")).unwrap();
        held.lock().unwrap();

        let error = tokio::time::timeout(
            Duration::from_secs(10),
            ensure_in(&root, &release.base, "1.2.3", SHORT),
        )
        .await
        .expect("the wait for the lock gives up")
        .unwrap_err();
        assert_eq!(error.source_kind(), Source::Client, "{error}");
        let error = error.to_string();
        assert!(
            error.contains("another fetch of virtx-stdio v1.2.3 has held"),
            "{error}"
        );
        assert_eq!(release.fetches.load(SeqCst), 0);

        // Released, the lock is taken and the fetch goes ahead.
        drop(held);
        let placed = ensure_in(&root, &release.base, "1.2.3", SHORT)
            .await
            .unwrap();
        assert!(placed.is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_caller_waiting_on_the_lock_takes_the_server_once_it_is_placed() {
        let release = release(None).await;
        let root = fresh_root();
        fs::create_dir_all(root.join("bin")).unwrap();
        let held = fs::File::create(root.join(".lock")).unwrap();
        held.lock().unwrap();

        let waiting = tokio::spawn({
            let (root, base) = (root.clone(), release.base.clone());
            let patience = Patience {
                lock: Duration::from_secs(60),
                ..SHORT
            };
            async move { ensure_in(&root, &base, "1.2.3", patience).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        // The holder places the server and has not let go yet.
        let server = root.join("bin").join(server_file());
        fs::write(&server, b"placed").unwrap();

        let placed = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the waiting caller returns before the lock's deadline")
            .unwrap()
            .unwrap();
        assert_eq!(placed, server);
        assert_eq!(release.fetches.load(SeqCst), 0);
        drop(held);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sum_is_found_by_its_file_name() {
        let sums = b"aa  virtx-stdio-a.tar.gz\nbb *virtx-stdio-b.tar.gz\n";
        assert_eq!(
            checksum_for(sums, "virtx-stdio-a.tar.gz")
                .unwrap()
                .as_deref(),
            Some("aa")
        );
        assert_eq!(
            checksum_for(sums, "virtx-stdio-b.tar.gz")
                .unwrap()
                .as_deref(),
            Some("bb")
        );
        assert_eq!(checksum_for(sums, "virtx-stdio-c.tar.gz").unwrap(), None);
    }
}
