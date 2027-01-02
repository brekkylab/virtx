//! The tests that boot machines: sandboxes over `virtx-uvm` itself, with no server in front.
//!
//! A machine is a process its binary spawns of itself (see `machine/`), so this test has a
//! `main` of its own: spawned with `vm`, it becomes the machine; otherwise it runs each test,
//! those that look at the whole process one at a time, then the rest several at once
//! ([`at_once`]). `cargo xtask test -p virtx-uvm` signs it and puts the guest kernel beside it,
//! which a machine needs. The images are pulled once, into a store every test shares; each test
//! keeps its sandboxes' upper disks and its volumes under a home of its own.

use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    sync::{Arc, Mutex},
    task::Poll,
    time::{Duration, Instant},
};

use axum::body::Body;
use futures_util::{
    StreamExt as _,
    future::{BoxFuture, join_all},
};
use http::{HeaderMap, Method, Request, StatusCode, header};
use virtx_core::{
    EgressPolicy, EgressTarget, ImageName, PortSide, PortSpec, SandboxCreateArgs, SandboxExecArgs,
    SandboxJobEnd, SandboxJobEndReason, SandboxJobEntry, SandboxPort, SandboxResizeArgs,
    SandboxState, Step, VolumeMount,
};
use virtx_uvm::backend::{Backing, Held, Refusal, Stored, Wanted};
use virtx_uvm::disks::imago::{
    self, Storage as _,
    io_buffers::{IoVector, IoVectorMut},
};
use virtx_uvm::disks::{Disks, DynStorage, Held as DiskHeld, MachineDisk, set_disks};
use virtx_uvm::outward::{self, Outward};
use virtx_uvm::runs::{self, Ran};
use virtx_uvm::{
    Admission, BuildError, DEFAULT_DISK_GIB, Files, ImageStore, Machine, MachineConfig,
    MachineError, MachineSpec, MachineVolume, NoRoom, Reference, RegistryClient, Room, Sandbox,
    SandboxError, SandboxJob, StorageBackend, VolumeError, VolumeStore, build_step,
};

/// What this binary is spawned with to be a machine.
const MACHINE: &str = "vm";

/// What it is spawned with to be a machine whose guest is taken to have stopped once it has
/// answered nothing for 10 s (`VIRTX_GUEST_SILENCE`), not a minute: what a test of that waits on.
const MACHINE_HEARD_BRIEFLY: &str = "vm-heard-briefly";

/// The image every sandbox here is made of.
const ALPINE: &str = "alpine:3.20";

/// An image on glibc and bash, as most are: the base of Python's.
const DEBIAN: &str = "debian:bookworm-slim";

/// The image a GPU sandbox is made of: edge, the one Alpine whose repositories carry venus's
/// guest driver (`mesa-vulkan-virtio`); no stable branch does yet. Pulled only for the GPU's
/// test.
const GPU_IMAGE: &str = "alpine:edge";

/// How long a test waits on what should come before it fails, rather than holding the suite:
/// a guard against a hang, not a time anything is held to.
const HANG: Duration = Duration::from_secs(60);

/// A sandbox of [`ALPINE`] with 1 GiB of memory: enough for what these tests run in it, and little
/// enough that the suite's machines, booting at once, fit a host that commits each one's memory as
/// it boots, as Windows does, where 4 GiB each does not.
fn small() -> SandboxCreateArgs {
    let mut args = SandboxCreateArgs::new(ALPINE);
    args.memory_mib = Some(1024);
    args
}

/// The stores a test makes its sandboxes of: the images every test shares, and the upper disks
/// its sandboxes make and its volumes under a home of its own, removed when this drops.
struct Home {
    root: PathBuf,
    images: ImageStore,
    volumes: VolumeStore,
}

impl Home {
    fn new(images: &ImageStore, scratch: &Path, name: &str) -> Home {
        let root = scratch.join(name);
        std::fs::create_dir_all(&root).unwrap();
        Home {
            images: images.clone(),
            volumes: VolumeStore::new(&root).unwrap(),
            root,
        }
    }

    /// A sandbox as `args` asks, its machine stopped once it has been idle for `park_after`.
    async fn sandbox(
        &self,
        args: &SandboxCreateArgs,
        park_after: Option<Duration>,
    ) -> Arc<Sandbox> {
        self.making(args, park_after, false).await.unwrap()
    }

    /// Making a sandbox as `args` asks, kept past this process if `kept`.
    async fn making(
        &self,
        args: &SandboxCreateArgs,
        park_after: Option<Duration>,
        kept: bool,
    ) -> Result<Arc<Sandbox>, SandboxError> {
        Sandbox::create(
            &self.images,
            &self.root,
            &self.volumes,
            args,
            vm(),
            park_after,
            None,
            kept,
            &Backing::default(),
        )
        .await
    }

    /// The sandboxes kept here, as a server started again over this home knows them.
    fn kept(&self) -> Vec<Arc<Sandbox>> {
        let backing = Backing::default();
        Sandbox::kept(
            &self.images,
            &self.root,
            &self.volumes,
            vm(),
            None,
            &backing,
        )
        .known
    }

    /// The names under `sandbox/` of what sandboxes keep there.
    fn left(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.root.join("sandbox")) else {
            return Vec::new();
        };
        let mut left: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        left
    }
}

/// This binary, as a machine is spawned of it.
fn vm() -> Vec<OsString> {
    vec![env::current_exe().unwrap().into(), OsString::from(MACHINE)]
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// What `cmd` wrote in `sandbox`, a line at a time, stdout and stderr alike, and its exit code;
/// or why it did not start.
async fn run(
    sandbox: &Arc<Sandbox>,
    cmd: &[&str],
    timeout: Option<Duration>,
) -> Result<(Vec<String>, i32), SandboxError> {
    let cmd: Vec<String> = cmd.iter().map(|arg| arg.to_string()).collect();
    let mut args = SandboxExecArgs::new(cmd);
    args.timeout_ms = timeout.map(|timeout| timeout.as_millis() as u64);
    let job = sandbox.exec(args).await?;
    let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
    let mut lines = Vec::new();
    while let Some(Ok(event)) = events.next().await {
        match entry(&event) {
            SandboxJobEntry::Stdout(line) | SandboxJobEntry::Stderr(line) => lines.push(line),
            SandboxJobEntry::End(end) => return Ok((lines, end.code)),
            _ => {}
        }
    }
    panic!("a job's log ends with its end")
}

/// The entry an event of a job's log carries.
fn entry(event: &[u8]) -> SandboxJobEntry {
    let event = std::str::from_utf8(event).unwrap();
    let data = event.lines().find_map(|line| line.strip_prefix("data: "));
    serde_json::from_str(data.expect("an event carries its entry")).unwrap()
}

/// Room for as many machines as a test says ([`Limit::to`]), and for every one otherwise: this
/// process's [`Admission`].
struct Limit;

/// How many machines may be up at once, if a test holds them to some; and how many are.
static LIMIT: std::sync::Mutex<(Option<usize>, usize)> = std::sync::Mutex::new((None, 0));

/// A machine's room, given back as it drops.
struct Taken;

impl Drop for Taken {
    fn drop(&mut self) {
        LIMIT.lock().unwrap().1 -= 1;
    }
}

impl Admission for Limit {
    fn admit(&self, _spec: &MachineSpec) -> Result<Room, NoRoom> {
        let mut limit = LIMIT.lock().unwrap();
        if limit.0.is_some_and(|most| limit.1 >= most) {
            return Err(NoRoom(format!("{} machines are up", limit.1)));
        }
        limit.1 += 1;
        Ok(Box::new(Taken))
    }
}

impl Limit {
    /// Machines held to `most` at once, until what this answers drops.
    fn to(most: usize) -> impl Drop {
        struct Lifted;
        impl Drop for Lifted {
            fn drop(&mut self) {
                LIMIT.lock().unwrap().0 = None;
            }
        }
        LIMIT.lock().unwrap().0 = Some(most);
        Lifted
    }

    /// How many machines are up, each holding its room.
    fn taken() -> usize {
        LIMIT.lock().unwrap().1
    }
}

/// Sandboxes' disks as an embedder's: each read and written through storage of its own -- the
/// file, opened as libkrun would -- and served only under a test's home with a `serve` file in
/// it, as an embedder serves some disks and not others. What each is served from and when its
/// machine booted noted in `marks/` beside the test's `sandbox/`, how many are served counted,
/// and those served, made whole and forgotten noted; made whole or forgotten refused under a
/// test's home with a `whole-fails` or `forget-fails` file in it.
struct Embedded;

/// The sandbox disks served now, each while its machine is up: once for each time it is, so a
/// test counts its own disk's, whatever the tests beside it serve.
static SERVING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
/// The disks asked to be forgotten, as their sandboxes went or as each was grown.
static FORGOTTEN: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
/// The disks served, each with how long its file was then.
static SERVED: std::sync::Mutex<Vec<(PathBuf, u64)>> = std::sync::Mutex::new(Vec::new());
/// The disks made whole, each with how long its file was then.
static WHOLE: std::sync::Mutex<Vec<(PathBuf, u64)>> = std::sync::Mutex::new(Vec::new());

/// A disk served, until it drops.
struct Serving(PathBuf);

impl Drop for Serving {
    fn drop(&mut self) {
        let mut serving = SERVING.lock().unwrap();
        if let Some(at) = serving.iter().position(|disk| *disk == self.0) {
            serving.remove(at);
        }
    }
}

/// Where what happens to the sandbox disk at `disk` is noted: `<home>/marks/<id>.<what>`.
fn mark(disk: &Path, what: &str) -> PathBuf {
    let home = disk.parent().unwrap().parent().unwrap();
    let id = disk.file_stem().unwrap().to_str().unwrap();
    home.join("marks").join(format!("{id}.{what}"))
}

/// A disk opened in its machine's process, through its file.
struct Opened(PathBuf);

impl MachineDisk for Opened {
    fn storage(&self) -> Box<dyn DynStorage> {
        let options = imago::StorageOpenOptions::new()
            .write(true)
            .filename(&self.0);
        let file = imago::file::File::open(options).unwrap();
        let home = self.0.parent().unwrap().parent().unwrap();
        if home.join("slow-flush").exists() {
            return Box::new(SlowFlush(file, home.to_owned()));
        }
        Box::new(file)
    }

    fn booted(&self) {
        std::fs::write(mark(&self.0, "booted"), "").unwrap();
    }
}

/// A real disk whose next flush, once asked, takes longer than the machine's exit timeout.
#[derive(Debug)]
struct SlowFlush(imago::file::File, PathBuf);

impl std::fmt::Display for SlowFlush {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl imago::Storage for SlowFlush {
    fn size(&self) -> std::io::Result<u64> {
        self.0.size()
    }

    fn mem_align(&self) -> usize {
        self.0.mem_align()
    }

    fn req_align(&self) -> usize {
        self.0.req_align()
    }

    unsafe fn pure_readv(&self, buf: IoVectorMut<'_>, offset: u64) -> std::io::Result<()> {
        // SAFETY: the same buffer and offset, with the file's alignment.
        unsafe { self.0.pure_readv(buf, offset) }
    }

    unsafe fn pure_writev(&self, buf: IoVector<'_>, offset: u64) -> std::io::Result<()> {
        // SAFETY: as for pure_readv.
        unsafe { self.0.pure_writev(buf, offset) }
    }

    unsafe fn invalidate_cache(&self) -> std::io::Result<()> {
        // SAFETY: the caller guarantees the file's on-disk state is consistent.
        unsafe { self.0.invalidate_cache() }
    }

    fn get_storage_helper(&self) -> &imago::storage::drivers::CommonStorageHelper {
        self.0.get_storage_helper()
    }

    fn flush(&self) -> std::io::Result<()> {
        self.0.flush()
    }

    fn sync(&self) -> std::io::Result<()> {
        if std::fs::remove_file(self.1.join("delay")).is_ok() {
            std::thread::sleep(Duration::from_secs(12));
            self.0.sync()?;
            return std::fs::write(self.1.join("flushed"), "");
        }
        self.0.sync()
    }
}

impl Disks for Embedded {
    fn serve(&self, disk: &Path) -> std::io::Result<Option<(PathBuf, DiskHeld)>> {
        if !disk
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("serve")
            .exists()
        {
            return Ok(None);
        }
        let len = std::fs::metadata(disk)?.len();
        SERVED.lock().unwrap().push((disk.to_owned(), len));
        SERVING.lock().unwrap().push(disk.to_owned());
        Ok(Some((
            mark(disk, "source"),
            Box::new(Serving(disk.to_owned())),
        )))
    }

    fn open(
        &self,
        disk: &Path,
        source: Option<&Path>,
    ) -> std::io::Result<Option<Arc<dyn MachineDisk>>> {
        std::fs::create_dir_all(mark(disk, "").parent().unwrap())?;
        let source = source.map(|source| source.to_str().unwrap().to_owned());
        std::fs::write(mark(disk, "opened"), source.unwrap_or_default())?;
        Ok(Some(Arc::new(Opened(disk.to_owned()))))
    }

    fn whole(&self, disk: &Path) -> std::io::Result<()> {
        let len = std::fs::metadata(disk)?.len();
        WHOLE.lock().unwrap().push((disk.to_owned(), len));
        let home = disk.parent().unwrap().parent().unwrap();
        if home.join("whole-fails").exists() {
            return Err(std::io::Error::other("not made whole"));
        }
        Ok(())
    }

    fn forget(&self, disk: &Path) -> std::io::Result<()> {
        FORGOTTEN.lock().unwrap().push(disk.to_owned());
        let home = disk.parent().unwrap().parent().unwrap();
        if home.join("forget-fails").exists() {
            return Err(std::io::Error::other("not forgotten"));
        }
        Ok(())
    }
}

/// Close `sandbox` as a server removes one: it blocks while the guest syncs.
async fn close(sandbox: Arc<Sandbox>) {
    tokio::task::spawn_blocking(move || sandbox.close())
        .await
        .unwrap();
}

/// Wait until `holds`, failing past [`HANG`]: for what a machine does in its own time, such as
/// stopping once idle, which a slow host takes longer over.
async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let began = Instant::now();
    while !holds() {
        assert!(began.elapsed() < HANG, "not {what} in {HANG:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Let go of `sandbox` as a server that ends does: it blocks while the guest syncs.
async fn leave(sandbox: Arc<Sandbox>) {
    tokio::task::spawn_blocking(move || sandbox.leave())
        .await
        .unwrap();
}

async fn a_kept_sandbox_is_known_again_past_its_server_parked_with_what_it_wrote(home: Home) {
    let kept = home.making(&small(), None, true).await;
    let kept = kept.unwrap();
    let gone = home.sandbox(&small(), None).await;
    let write = ["sh", "-c", "echo kept > /root/kept"];
    assert_eq!(run(&kept, &write, None).await.unwrap().1, 0);
    let running = kept.exec(SandboxExecArgs::new(["sleep", "600"])).await;
    let running = running.unwrap();
    let sleeping = running.get().id;
    let deleted = gone.exec(SandboxExecArgs::new(["sleep", "600"])).await;
    let deleted = deleted.unwrap();
    assert!(
        home.kept().is_empty(),
        "one this process knows is no other's"
    );

    let id = kept.id().to_owned();
    tokio::join!(leave(Arc::clone(&kept)), leave(gone));
    // A later close on the old handle cannot undo the leave.
    close(kept).await;
    // This server ends each job as the next one knows it: restarted where its sandbox is kept,
    // its sandbox deleted where it is deleted.
    let restarted = Some(SandboxJobEndReason::Restarted);
    assert_eq!(running.get().reason, restarted);
    let sandbox_deleted = Some(SandboxJobEndReason::SandboxDeleted);
    assert_eq!(deleted.get().reason, sandbox_deleted);
    let known = home.kept();
    assert_eq!(known.len(), 1, "the one not made to be kept goes");
    let again = &known[0];
    assert_eq!(again.id(), id);
    assert_eq!(again.answer().state, SandboxState::Parked);
    // Its jobs are kept, the one that ran then ended by the restart, each log its end alone.
    let ended: Vec<_> = again
        .jobs()
        .into_iter()
        .map(|job| (job.id == sleeping, job.running, job.code, job.reason))
        .collect();
    assert!(ended.contains(&(false, false, Some(0), None)), "{ended:?}");
    assert!(
        ended.contains(&(true, false, Some(137), restarted)),
        "{ended:?}"
    );
    let log = again.job(&sleeping).unwrap();
    let log = std::pin::pin!(Arc::clone(log.log()).events(&HeaderMap::new()));
    let log: Vec<_> = log.collect().await;
    let log: Vec<_> = log
        .into_iter()
        .map(|event| String::from_utf8(event.unwrap().to_vec()).unwrap())
        .collect();
    assert_eq!(
        log,
        ["id: 1\ndata: {\"end\":{\"code\":137,\"reason\":\"restarted\"}}\n\n"]
    );
    let (lines, _) = run(again, &["cat", "/root/kept"], None).await.unwrap();
    assert_eq!(lines, ["kept"]);

    // A leave after a close cannot bring the disk or its record back.
    close(Arc::clone(again)).await;
    leave(Arc::clone(again)).await;
    assert_eq!(home.left(), Vec::<String>::new());
}

async fn a_kept_sandbox_whose_machine_ends_on_its_own_has_exited_past_its_server(home: Home) {
    let sandbox = home.making(&small(), None, true).await;
    let sandbox = sandbox.unwrap();
    // A reset, which ends a machine on every arch.
    let reset = run(&sandbox, &["sh", "-c", "sync; reboot -f"], None);
    let ended = tokio::time::timeout(Duration::from_secs(60), reset).await;
    assert_eq!(ended.expect("its machine ended").unwrap().1, 137);
    assert_eq!(sandbox.answer().state, SandboxState::Exited);

    leave(sandbox).await;
    let known = home.kept();
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].answer().state, SandboxState::Exited);
    let after = run(&known[0], &["true"], None).await;
    assert!(matches!(after, Err(SandboxError::Ended)), "{after:?}");
    close(Arc::clone(&known[0])).await;
    assert_eq!(home.left(), Vec::<String>::new());
}

async fn a_kept_sandbox_whose_making_is_cut_short_leaves_nothing(home: Home) {
    // Cut short at each point of its making, from its disk to its boot.
    let args = small();
    for after in [20, 100, 300, 1000] {
        let making = home.making(&args, None, true);
        let made = tokio::time::timeout(Duration::from_millis(after), making).await;
        if let Ok(made) = made {
            close(made.unwrap()).await;
            continue;
        }
        assert!(home.kept().is_empty(), "cut after {after} ms");
        // What it made goes once its machine has, as the next server's sweep finds it.
        let mut left = home.left();
        for _ in 0..300 {
            Sandbox::sweep(&home.root);
            left = home.left();
            if left.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(left, Vec::<String>::new(), "cut after {after} ms");
    }
}

/// A sandbox made under an id given it has that id, and is kept and known again by it. Another is refused that id while it is here and once it is let go of, its disk and
/// record left; an id that is not one is refused, and neither refusal makes anything.
async fn a_sandbox_is_made_under_an_id_given_it(home: Home) {
    let making = async |id: &str, kept: bool| {
        Sandbox::create(
            &home.images,
            &home.root,
            &home.volumes,
            &small(),
            vm(),
            None,
            Some(id),
            kept,
            &Backing::default(),
        )
        .await
    };
    let made = making("sbx_given-1", true).await.unwrap();
    assert_eq!(made.id(), "sbx_given-1");
    assert_eq!(made.answer().id, "sbx_given-1");
    let left = home.left();
    assert!(
        left.contains(&"sbx_given-1.ext4".to_owned())
            && left.contains(&"sbx_given-1.json".to_owned()),
        "{left:?}"
    );

    let again = making("sbx_given-1", true).await.err();
    assert!(matches!(again, Some(SandboxError::Exists(_))), "{again:?}");
    for id in [
        "",
        "../x",
        "a/b",
        "_x",
        "-x",
        "a.ext4",
        "a b",
        &"a".repeat(65),
    ] {
        let refused = making(id, false).await.err();
        assert!(
            matches!(refused, Some(SandboxError::Invalid(_))),
            "{id:?}: {refused:?}"
        );
    }
    assert_eq!(home.left(), left, "nothing made by a refusal");

    leave(made).await;
    let again = making("sbx_given-1", false).await.err();
    assert!(matches!(again, Some(SandboxError::Exists(_))), "{again:?}");
    let known = home.kept();
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].id(), "sbx_given-1");
    close(Arc::clone(&known[0])).await;
    assert_eq!(home.left(), Vec::<String>::new());
}

/// A storage backend that keeps nothing and says what it is asked, a line each, as what it is
/// asked to let be written is let go too, a disk with no file under `root` let go of "over
/// nothing"; and refuses a disk while `refusing`.
#[derive(Default)]
struct Told {
    root: PathBuf,
    said: Arc<Mutex<Vec<String>>>,
    refusing: AtomicBool,
}

impl Told {
    fn say(&self, said: String) {
        self.said.lock().unwrap().push(said);
    }

    /// What it was asked since it was last read.
    fn read(&self) -> Vec<String> {
        std::mem::take(&mut *self.said.lock().unwrap())
    }
}

/// Says it is let go of as it drops, and whether over nothing where it holds a file.
struct LetGo(Arc<Mutex<Vec<String>>>, String, Option<PathBuf>);

impl Drop for LetGo {
    fn drop(&mut self) {
        let mut said = std::mem::take(&mut self.1);
        if self.2.as_ref().is_some_and(|file| !file.exists()) {
            said.push_str(" over nothing");
        }
        self.0.lock().unwrap().push(said);
    }
}

impl StorageBackend for Told {
    fn made<'a>(&'a self, what: Stored<'a>, size: u64) -> BoxFuture<'a, Result<(), Refusal>> {
        self.say(format!("made {what:?} {size}"));
        Box::pin(async { Ok(()) })
    }

    fn take<'a>(&'a self, what: Stored<'a>) -> BoxFuture<'a, Result<Held, Refusal>> {
        Box::pin(async move {
            if matches!(what, Stored::Disk(_)) && self.refusing.load(Ordering::SeqCst) {
                return Err(Refusal::InUse(format!("{what:?} is held elsewhere")));
            }
            self.say(format!("take {what:?}"));
            let said = Arc::clone(&self.said);
            let file = match what {
                Stored::Disk(id) => Some(self.root.join("sandbox").join(format!("{id}.ext4"))),
                Stored::Volume(_) => None,
            };
            Ok(Box::new(LetGo(said, format!("let go {what:?}"), file)) as Held)
        })
    }

    fn bring_up<'a>(&'a self, what: Stored<'a>) -> BoxFuture<'a, Result<(), Refusal>> {
        self.say(format!("bring up {what:?}"));
        Box::pin(async { Ok(()) })
    }

    fn want<'a>(&'a self, wanted: Wanted<'a>) -> BoxFuture<'a, anyhow::Result<()>> {
        self.say(match wanted {
            Wanted::Tag(tag) => format!("want {tag}"),
            Wanted::Image(digest) => format!("want {digest}"),
        });
        Box::pin(async { Ok(()) })
    }
}

/// What a backend is asked as a sandbox is made, booted, parked, let go of and taken in again
/// over it: its image wanted, its volumes brought up, and its disk made there; its disk and the
/// volume it writes taken as its machine boots, and let go of once it is parked, the one it
/// reads brought up. Refused, its machine does not boot.
async fn a_sandbox_kept_beyond_its_machine_takes_its_disk_and_volumes_while_it_runs(home: Home) {
    for name in ["rw", "ro"] {
        home.volumes.create(name).unwrap();
    }
    let told = Arc::new(Told {
        root: home.root.clone(),
        ..Told::default()
    });
    let backing = Backing::default();
    assert!(backing.set(Arc::clone(&told) as Arc<dyn StorageBackend>));
    let mut args = small();
    args.volumes = vec![
        VolumeMount {
            volume: Some("rw".into()),
            path: "/rw".into(),
            readonly: false,
        },
        VolumeMount {
            volume: Some("ro".into()),
            path: "/ro".into(),
            readonly: true,
        },
    ];
    let park = Some(Duration::from_millis(500));
    let sandbox = Sandbox::create(
        &home.images,
        &home.root,
        &home.volumes,
        &args,
        vm(),
        park,
        None,
        true,
        &backing,
    );
    let sandbox = sandbox.await.unwrap();
    assert_eq!(backing.writing_volumes(), ["rw"]);
    let disk = format!("{:?}", Stored::Disk(sandbox.id()));
    let tag: Reference = ALPINE.parse().unwrap();
    assert_eq!(
        told.read(),
        [
            format!("want {tag}"),
            "bring up Volume(\"rw\")".into(),
            "bring up Volume(\"ro\")".into(),
            format!("made {disk} {}", u64::from(DEFAULT_DISK_GIB) << 30),
            format!("take {disk}"),
            "take Volume(\"rw\")".into(),
            "bring up Volume(\"ro\")".into(),
        ]
    );
    let write = ["sh", "-c", "echo kept > /root/kept && echo kept > /rw/kept"];
    assert_eq!(run(&sandbox, &write, None).await.unwrap().1, 0);

    // Parked, what it took is let go of.
    let let_go = [format!("let go {disk}"), "let go Volume(\"rw\")".into()];
    until("parked", || sandbox.up_since().is_none()).await;
    let mut said = Vec::new();
    until("let go", || {
        said.extend(told.read());
        said.len() >= let_go.len()
    })
    .await;
    until("volume released", || backing.writing_volumes().is_empty()).await;
    assert_eq!(said, let_go);

    // Refused its disk, it does not boot; let, it does.
    told.refusing.store(true, Ordering::SeqCst);
    let refused = run(&sandbox, &["true"], None).await;
    assert!(
        matches!(refused, Err(SandboxError::Backend(Refusal::InUse(_)))),
        "{refused:?}"
    );
    assert_eq!(told.read(), Vec::<String>::new());
    told.refusing.store(false, Ordering::SeqCst);

    // Let go of while it runs, and taken in again: its image wanted by its digest, its volumes
    // brought up; parked, with what it wrote.
    let id = sandbox.id().to_owned();
    let image = sandbox.answer().image;
    assert_eq!(run(&sandbox, &["true"], None).await.unwrap().1, 0);
    assert_eq!(told.read().len(), 3, "taken again as it boots");
    leave(sandbox).await;
    assert_eq!(told.read(), let_go);
    let take_in = || {
        Sandbox::take_in(
            &home.images,
            &home.root,
            &home.volumes,
            vm(),
            None,
            &backing,
            &id,
        )
    };
    let again = take_in().await.unwrap();
    assert_eq!(again.id(), id);
    assert_eq!(again.answer().state, SandboxState::Parked);
    assert_eq!(
        told.read(),
        [
            format!("want {image}"),
            "bring up Volume(\"rw\")".into(),
            "bring up Volume(\"ro\")".into(),
        ]
    );
    let read = ["cat", "/root/kept", "/rw/kept"];
    let (lines, _) = run(&again, &read, None).await.unwrap();
    assert_eq!(lines, ["kept", "kept"]);
    assert_eq!(told.read().len(), 3, "taken again as it boots");
    let refused = take_in().await;
    assert!(
        matches!(refused, Err(SandboxError::NotFound(_))),
        "one this process knows is taken in once: {:?}",
        refused.err()
    );
    // Closed, what it took is let go of while its disk is still here.
    close(again).await;
    assert_eq!(told.read(), let_go);
    assert_eq!(home.left(), Vec::<String>::new());
}

async fn a_job_writes_its_output_and_ends_with_its_code_or_its_timeout(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let (mut lines, code) = run(
        &sandbox,
        &["sh", "-c", "echo one; echo two >&2; exit 3"],
        None,
    )
    .await
    .unwrap();
    // stdout and stderr are read apart, so one's lines may come before the other's.
    lines.sort();
    assert_eq!((lines, code), (vec!["one".into(), "two".into()], 3));
    let started = run(&sandbox, &["no-such-program"], None).await;
    assert!(
        matches!(started, Err(SandboxError::NotStarted(_))),
        "{started:?}"
    );
    // Its timeout ends the child it left in the background too, which would run on otherwise.
    let forks = ["sh", "-c", "sleep 10 & sleep 10"];
    let timed = run(&sandbox, &forks, Some(Duration::from_secs(1)));
    let timed = tokio::time::timeout(Duration::from_secs(5), timed).await;
    assert_eq!(timed.expect("its timeout ends it").unwrap().1, 137);
    let left = ["sh", "-c", "ps | grep -c '[s]leep 10'"];
    assert_eq!(run(&sandbox, &left, None).await.unwrap().0, ["0"]);
    // A line past what a frame carries comes in pieces, and the machine goes on.
    let long = ["sh", "-c", "head -c 20000000 /dev/zero | tr '\\0' '\\1'"];
    let (lines, code) = run(&sandbox, &long, None).await.unwrap();
    assert_eq!((lines.concat().len(), code), (20_000_000, 0));
    close(sandbox).await;
}

async fn a_job_runs_with_the_variables_and_in_the_directory_it_is_given(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    // Its variables over the guest's, `HOME` among them, in a directory made first.
    let script = r#"echo "$GREETING $HOME"; pwd"#;
    let args = SandboxExecArgs::new(["sh", "-c", script])
        .env("GREETING", "hi there")
        .env("HOME", "/work")
        .cwd("/work/a/b");
    let job = sandbox.exec(args).await.unwrap();
    let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
    let mut said = Vec::new();
    while let Some(Ok(event)) = events.next().await {
        match entry(&event) {
            SandboxJobEntry::Stdout(line) => said.push(line),
            SandboxJobEntry::End(end) => {
                assert_eq!(end.code, 0);
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(said, ["hi there /work", "/work/a/b"]);
    // The next job has the guest's own again.
    let unset = ["sh", "-c", r#"echo "[$GREETING]"; pwd"#];
    let (lines, code) = run(&sandbox, &unset, None).await.unwrap();
    assert_eq!((&lines[0][..], code), ("[]", 0));
    assert_ne!(lines[1], "/work/a/b");
    // A directory that cannot be made is why it did not start.
    let args = SandboxExecArgs::new(["true"]).cwd("/proc/version/x");
    let started = sandbox.exec(args).await;
    assert!(
        matches!(started, Err(SandboxError::NotStarted(_))),
        "{:?}",
        started.err()
    );
    close(sandbox).await;
}

async fn a_removed_job_is_killed_and_its_sandbox_kept(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    // It says `started` once its child in the background is there.
    let cmd = ["sh", "-c", "sleep 30 & echo started; sleep 30"]
        .map(String::from)
        .to_vec();
    let job = sandbox.exec(SandboxExecArgs::new(cmd)).await.unwrap();
    let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
    let first = events.next().await.unwrap().unwrap();
    assert_eq!(entry(&first), SandboxJobEntry::Stdout("started".into()));
    assert!(job.get().running);
    sandbox.remove_job(&job.get().id).unwrap();
    assert!(sandbox.job(&job.get().id).is_err());
    assert!(sandbox.jobs().is_empty());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (lines, _) = run(&sandbox, &["sh", "-c", "ps | grep -c '[s]leep 30'"], None)
        .await
        .unwrap();
    assert_eq!(lines, ["0"]);
    close(sandbox).await;
}

async fn a_fork_bomb_leaves_the_sandbox_answering(home: Home) {
    // Large enough for more threads than the kernel's pids, as most are.
    answered_beside_a_bomb(&home, 2048, "f(){ f & f & wait; }; f").await;
}

async fn a_fork_bomb_out_of_memory_leaves_the_sandbox_answering(home: Home) {
    // Each of its processes holding 600 KB of its own: the memory runs out long before the
    // pids do, in a machine of any size.
    let bomb = r#"s=$(head -c 300000 /dev/zero | tr "\0" x); f(){ y="$s$s"; f & f & wait; }; f"#;
    answered_beside_a_bomb(&home, 1024, bomb).await;
}

/// A command run in a sandbox of `memory_mib` answered beside `bomb`, a script forking without
/// end, as it goes on.
async fn answered_beside_a_bomb(home: &Home, memory_mib: u32, bomb: &str) {
    let mut args = small();
    args.memory_mib = Some(memory_mib);
    let sandbox = home.sandbox(&args, None).await;
    let started = format!("sh -c '{bomb}' >/dev/null 2>&1 </dev/null & echo started");
    let (lines, _) = run(&sandbox, &["sh", "-c", &started], None).await.unwrap();
    assert_eq!(lines, ["started"]);
    tokio::time::sleep(Duration::from_secs(5)).await;
    // Answered while the bomb goes on: how soon is not what is tried, and the timeout only
    // keeps a sandbox that never answers from holding the suite. The processes are counted by a
    // pipeline, which forks: the bomb holds all but a share of them, which another command has.
    // A process gone between the glob and `ls` is no error of the count's.
    let counted = [
        "sh",
        "-c",
        "echo alive; ls -d /proc/[0-9]* 2>/dev/null | wc -l",
    ];
    let answered = tokio::time::timeout(Duration::from_secs(120), run(&sandbox, &counted, None));
    let (lines, _) = answered
        .await
        .expect("a command answered beside the bomb")
        .unwrap();
    assert_eq!(lines[0], "alive", "{lines:?}");
    let processes: u32 = lines[1].trim().parse().unwrap_or(0);
    assert!(processes > 100, "the bomb went on beside it: {lines:?}");
    close(sandbox).await;
}

async fn a_job_ends_with_its_process_not_with_what_it_left_running(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    // A program left running with the job's own output: the job ends with its shell, and the
    // program runs on.
    let left = ["sh", "-c", "sleep 300 & echo started; printf 'no newline'"];
    let ended = tokio::time::timeout(HANG, run(&sandbox, &left, None));
    let (lines, code) = ended.await.expect("the job ends with its shell").unwrap();
    assert_eq!(
        (lines, code),
        (vec!["started".into(), "no newline".into()], 0)
    );
    // By the program's name, which the shell asking is not.
    let still = ["sh", "-c", "pgrep -x sleep >/dev/null && echo running"];
    assert_eq!(run(&sandbox, &still, None).await.unwrap().0, ["running"]);

    // One that writes on: what the job wrote is its log, whole, and what is left running is
    // never held up by a pipe nothing reads any more. It writes to stderr in lines of x.
    let writer = "(while true; do head -c 8000 /dev/zero | tr '\\0' x; echo; date >> /tmp/w; \
                  sleep 0.01; done) >&2 & seq 1 20000; echo done";
    let writes = ["sh", "-c", writer];
    let ended = tokio::time::timeout(HANG, run(&sandbox, &writes, None));
    let (lines, code) = ended.await.expect("the job ends with its shell").unwrap();
    // Its own lines are seq's and `done`; the rest are the writer's, of x alone.
    let own: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| line.is_empty() || line.bytes().any(|b| b != b'x'))
        .collect();
    let seq: Vec<String> = (1..=20_000).map(|n| n.to_string()).collect();
    assert!(
        own.len() == 20_001 && own[..20_000] == seq && own[20_000] == "done",
        "{} lines, not seq's: {:?}",
        own.len(),
        own.iter()
            .filter(|l| l.parse::<u32>().is_err())
            .collect::<Vec<_>>()
    );
    assert_eq!(code, 0);
    let moving = "sleep 1; a=$(wc -l < /tmp/w); sleep 2; b=$(wc -l < /tmp/w); \
                  [ $b -gt $((a + 20)) ] && echo moving";
    let (lines, _) = run(&sandbox, &["sh", "-c", moving], None).await.unwrap();
    assert_eq!(lines, ["moving"], "what the job left running was held up");
    close(sandbox).await;
}

async fn a_job_s_stdin_is_written_until_it_is_closed(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let cmd = ["sh", "-c", "tr a-z A-Z; echo done"]
        .map(String::from)
        .to_vec();
    let job = sandbox
        .exec(SandboxExecArgs::new(cmd).stdin(true))
        .await
        .unwrap();
    let id = job.get().id;
    sandbox
        .write_stdin(&id, "hello\n".into(), false)
        .await
        .unwrap();
    sandbox
        .write_stdin(&id, "world\n".into(), true)
        .await
        .unwrap();
    let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
    let mut lines = Vec::new();
    while let Some(Ok(event)) = events.next().await {
        let event = String::from_utf8(event.to_vec()).unwrap();
        let data = event
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        if let SandboxJobEntry::Stdout(line) = serde_json::from_str(data).unwrap() {
            lines.push(line);
        }
    }
    assert_eq!(lines, ["HELLO", "WORLD", "done"]);
    // Closed, and ended: refused.
    let refused = sandbox.write_stdin(&id, "x".into(), false).await;
    assert!(
        matches!(refused, Err(SandboxError::JobEnded(_))),
        "{refused:?}"
    );

    // Started without one: its stdin is empty, and a write is refused.
    let cmd = ["sh", "-c", "sleep 1; cat; echo eof"]
        .map(String::from)
        .to_vec();
    let job = sandbox.exec(SandboxExecArgs::new(cmd)).await.unwrap();
    let refused = sandbox.write_stdin(&job.get().id, "x".into(), false).await;
    assert!(
        matches!(refused, Err(SandboxError::JobEnded(_))),
        "{refused:?}"
    );
    let (lines, code) = run(&sandbox, &["sh", "-c", "cat; echo eof"], None)
        .await
        .unwrap();
    assert_eq!((lines, code), (vec!["eof".into()], 0));
    close(sandbox).await;
}

async fn stdin_a_job_does_not_read_holds_back_its_writer_and_nothing_else(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let cmd = ["sleep", "600"].map(String::from).to_vec();
    let sleeper = sandbox
        .exec(SandboxExecArgs::new(cmd).stdin(true))
        .await
        .unwrap();
    let id = sleeper.get().id;
    // Far past what its pipe holds: not written while nothing reads it.
    let writing = {
        let (sandbox, id) = (Arc::clone(&sandbox), id.clone());
        tokio::spawn(async move { sandbox.write_stdin(&id, "x".repeat(1 << 20), false).await })
    };
    // A command beside it is answered meanwhile.
    let beside = tokio::time::timeout(HANG, run(&sandbox, &["echo", "beside"], None));
    let (lines, _) = beside.await.expect("answered beside").unwrap();
    assert_eq!(lines, ["beside"]);
    assert!(
        !writing.is_finished(),
        "written to a process that does not read"
    );
    // Once it ends, so does the write: refused as ended, or as cut with what its pipe took in,
    // whichever the guest says first.
    sandbox.remove_job(&id).unwrap();
    let written = tokio::time::timeout(HANG, writing)
        .await
        .expect("the write ends")
        .unwrap();
    assert!(
        matches!(
            written,
            Err(SandboxError::JobEnded(_) | SandboxError::StdinCut { .. })
        ),
        "{written:?}"
    );
    close(sandbox).await;
}

async fn a_stdin_its_process_closes_refuses_writes_and_says_how_much_went_in(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let ended = |r: &Result<(), SandboxError>| matches!(r, Err(SandboxError::JobEnded(_)));

    // An empty write asks whether the stdin still has a reader.
    let cmd = ["sh", "-c", "cat >/dev/null"].map(String::from).to_vec();
    let reading = sandbox
        .exec(SandboxExecArgs::new(cmd).stdin(true))
        .await
        .unwrap();
    let id = reading.get().id;
    sandbox
        .write_stdin(&id, String::new(), false)
        .await
        .unwrap();
    sandbox.remove_job(&id).unwrap();

    // Closed by its process, which runs on: an empty write and a write both refused. It says
    // `closed` once its stdin is closed.
    let cmd = ["sh", "-c", "exec 0<&-; echo closed; sleep 300"]
        .map(String::from)
        .to_vec();
    let closed = sandbox
        .exec(SandboxExecArgs::new(cmd).stdin(true))
        .await
        .unwrap();
    let id = closed.get().id;
    let mut events = std::pin::pin!(Arc::clone(closed.log()).events(&HeaderMap::new()));
    let first = events.next().await.unwrap().unwrap();
    assert_eq!(entry(&first), SandboxJobEntry::Stdout("closed".into()));
    let refused = sandbox.write_stdin(&id, String::new(), false).await;
    assert!(ended(&refused), "{refused:?}");
    assert!(closed.get().running);
    sandbox.remove_job(&id).unwrap();

    // Closed under a write: refused saying how much of it went in, and refused after.
    let cmd = ["sh", "-c", "head -c 1 >/dev/null; exec 0<&-; sleep 300"]
        .map(String::from)
        .to_vec();
    let cut = sandbox
        .exec(SandboxExecArgs::new(cmd).stdin(true))
        .await
        .unwrap();
    let id = cut.get().id;
    let of = 1u64 << 20;
    let refused = sandbox
        .write_stdin(&id, "x".repeat(of as usize), false)
        .await;
    let Err(SandboxError::StdinCut { bytes, of: asked }) = refused else {
        panic!("{refused:?}");
    };
    assert!(bytes > 0 && bytes < of && asked == of, "{bytes} of {asked}");
    let refused = sandbox.write_stdin(&id, "x".into(), false).await;
    assert!(ended(&refused), "{refused:?}");
    assert!(cut.get().running);
    close(sandbox).await;
}

async fn writes_past_what_the_guest_holds_are_turned_away_and_leave_its_stdin_open(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    // Reads nothing until it is told to, then counts what it reads to its stdin's end.
    let cmd = [
        "sh",
        "-c",
        "until [ -e /tmp/go ]; do sleep 0.1; done; exec wc -c",
    ]
    .map(String::from)
    .to_vec();
    let counter = sandbox
        .exec(SandboxExecArgs::new(cmd).stdin(true))
        .await
        .unwrap();
    let id = counter.get().id;
    // Writes given up on unanswered: the first past what its pipe holds, the rest held in the
    // guest behind it, until one finds no room.
    let mut given_up = Vec::new();
    let refused = loop {
        let size = if given_up.is_empty() { 1 << 20 } else { 1 };
        let write = sandbox.write_stdin(&id, "x".repeat(size), false);
        match tokio::time::timeout(Duration::from_millis(500), write).await {
            Err(_) => given_up.push(size),
            Ok(answered) => break answered,
        }
        assert!(given_up.len() <= 16, "never turned away");
    };
    assert!(
        matches!(refused, Err(SandboxError::StdinFull)),
        "{refused:?}"
    );
    // Its eof, with no room either, is turned away too, and closes nothing.
    let eof = sandbox.write_stdin(&id, String::new(), true).await;
    assert!(matches!(eof, Err(SandboxError::StdinFull)), "{eof:?}");
    assert!(counter.get().running);

    // Once it reads, what was given up on goes in, and its eof, sent again until there is room
    // for it, ends it, having read those and none that was turned away.
    assert_eq!(
        run(&sandbox, &["touch", "/tmp/go"], None).await.unwrap().1,
        0
    );
    let mut eof = sandbox.write_stdin(&id, String::new(), true).await;
    let since = Instant::now();
    while matches!(eof, Err(SandboxError::StdinFull)) && since.elapsed() < HANG {
        tokio::time::sleep(Duration::from_millis(100)).await;
        eof = sandbox.write_stdin(&id, String::new(), true).await;
    }
    eof.unwrap();
    let mut events = std::pin::pin!(Arc::clone(counter.log()).events(&HeaderMap::new()));
    let mut said = Vec::new();
    while let Some(Ok(event)) = tokio::time::timeout(HANG, events.next()).await.unwrap() {
        let event = String::from_utf8(event.to_vec()).unwrap();
        let data = event.lines().find_map(|line| line.strip_prefix("data: "));
        said.push(serde_json::from_str(data.unwrap()).unwrap());
    }
    let read = given_up.iter().sum::<usize>().to_string();
    assert!(
        matches!(&said[..], [SandboxJobEntry::Stdout(count), SandboxJobEntry::End(end)]
            if count.trim() == read && end.code == 0),
        "{said:?}, {} given up",
        given_up.len()
    );
    close(sandbox).await;
}

async fn a_job_s_end_says_why_the_server_ended_it_and_only_then(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let start = async |cmd: &[&str], timeout: Option<Duration>| {
        let cmd: Vec<String> = cmd.iter().map(|arg| arg.to_string()).collect();
        let mut args = SandboxExecArgs::new(cmd);
        args.timeout_ms = timeout.map(|timeout| timeout.as_millis() as u64);
        sandbox.exec(args).await.unwrap()
    };
    // The last entry of `job`'s log, read to its end.
    let end = async |job: &SandboxJob| {
        let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
        let mut last = None;
        while let Some(Ok(event)) = events.next().await {
            let event = String::from_utf8(event.to_vec()).unwrap();
            let data = event.lines().find_map(|line| line.strip_prefix("data: "));
            last = Some(serde_json::from_str(data.unwrap()).unwrap());
        }
        match last {
            Some(SandboxJobEntry::End(end)) => end,
            other => panic!("a log ends with its end, not {other:?}"),
        }
    };

    // Its own exit, 137 too: no reason.
    for code in [0, 137] {
        let job = start(&["sh", "-c", &format!("exit {code}")], None).await;
        assert_eq!(end(&job).await, SandboxJobEnd::exited(code));
        assert_eq!(job.get().reason, None);
    }
    // `SIGKILL` sent it: its own end, as the signal made it.
    let job = start(&["sleep", "300"], None).await;
    sandbox.signal(&job.get().id, 9).unwrap();
    assert_eq!(end(&job).await, SandboxJobEnd::exited(137));
    // Past its timeout: killed, for its timeout.
    let job = start(&["sleep", "300"], Some(Duration::from_millis(200))).await;
    let timed_out = SandboxJobEnd {
        code: 137,
        reason: Some(SandboxJobEndReason::Timeout),
    };
    assert_eq!(end(&job).await, timed_out);
    assert_eq!(job.get().reason, Some(SandboxJobEndReason::Timeout));
    // Removed while it runs: its log, read from before, reads on to its end, cancelled.
    let job = start(&["sleep", "300"], None).await;
    let reading = tokio::spawn({
        let job = Arc::clone(&job);
        async move { end(&job).await }
    });
    sandbox.remove_job(&job.get().id).unwrap();
    let read = tokio::time::timeout(HANG, reading)
        .await
        .expect("its log ends");
    let cancelled = SandboxJobEnd {
        code: 137,
        reason: Some(SandboxJobEndReason::Cancelled),
    };
    assert_eq!(read.unwrap(), cancelled);
    // Its machine ended under it -- reset, which every arch takes: killed with it.
    let job = start(&["sh", "-c", "sleep 1; sync; reboot -f"], None).await;
    let ended = tokio::time::timeout(HANG, end(&job))
        .await
        .expect("the machine ends");
    let exited = SandboxJobEnd {
        code: 137,
        reason: Some(SandboxJobEndReason::VmExited),
    };
    assert_eq!(ended, exited);
    assert_eq!(sandbox.answer().state, SandboxState::Exited);
    close(sandbox).await;
    // Its sandbox deleted under it: its log, read from before, reads on to its end, which says
    // so, apart from its own removal.
    let deleting = home.sandbox(&small(), None).await;
    let cmd = ["sleep", "300"].map(String::from).to_vec();
    let job = deleting.exec(SandboxExecArgs::new(cmd)).await.unwrap();
    let reading = tokio::spawn({
        let job = Arc::clone(&job);
        async move { end(&job).await }
    });
    close(deleting).await;
    let read = tokio::time::timeout(HANG, reading)
        .await
        .expect("its log ends");
    let deleted = SandboxJobEnd {
        code: 137,
        reason: Some(SandboxJobEndReason::SandboxDeleted),
    };
    assert_eq!(read.unwrap(), deleted);
    assert_eq!(job.get().reason, Some(SandboxJobEndReason::SandboxDeleted));
}

async fn a_command_its_memory_runs_out_of_ends_oom_and_one_killed_otherwise_does_not(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    // How `cmd` ended, read from its log to its end.
    let ended = async |cmd: &[&str]| {
        let cmd: Vec<String> = cmd.iter().map(|arg| arg.to_string()).collect();
        let job = sandbox.exec(SandboxExecArgs::new(cmd)).await.unwrap();
        let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
        let mut last = None;
        while let Some(Ok(event)) = events.next().await {
            let event = String::from_utf8(event.to_vec()).unwrap();
            let data = event.lines().find_map(|line| line.strip_prefix("data: "));
            last = Some(serde_json::from_str(data.unwrap()).unwrap());
        }
        match last {
            Some(SandboxJobEntry::End(end)) => (end, job.get().reason),
            other => panic!("a log ends with its end, not {other:?}"),
        }
    };

    // Holding more than one command may, 64 KiB at a time: killed for its memory, by the kernel,
    // or by the agent where its program's pages are read back again and again instead.
    let hungry = [
        "awk",
        r#"BEGIN { while (1) held[i++] = sprintf("%65536s", "") }"#,
    ];
    let Ok((end, reason)) = tokio::time::timeout(HANG, ended(&hungry)).await else {
        // What its cgroup held, said with the failure.
        let held = "cd /sys/fs/cgroup/jobs; for c in */; do echo $c; \
            cat $c/memory.max $c/memory.current $c/memory.events; done; free -m";
        let held = run(&sandbox, &["sh", "-c", held], None).await;
        panic!("its memory never ran out: {held:?}");
    };
    let oom = SandboxJobEnd {
        code: 137,
        reason: Some(SandboxJobEndReason::Oom),
    };
    assert_eq!((end, reason), (oom, Some(SandboxJobEndReason::Oom)));
    // `SIGKILL` from itself, within its memory: its own end, as before.
    let (end, reason) = ended(&["sh", "-c", "kill -9 $$"]).await;
    assert_eq!((end, reason), (SandboxJobEnd::exited(137), None));
    // The sandbox answers on.
    assert_eq!(
        run(&sandbox, &["echo", "on"], None).await.unwrap().0,
        ["on"]
    );
    close(sandbox).await;
}

async fn a_command_reading_a_file_past_its_memory_again_and_again_is_not_killed(home: Home) {
    // Half of `small()`'s memory, so the file past it is half as large to write and read.
    let sandbox = home.sandbox(&small().memory_mib(512), None).await;
    // A file half as large again as one command's memory, out of the page cache.
    let write = "own=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup); \
        mib=$(( $(cat $own/memory.max) * 3 / 2 >> 20 )); \
        dd if=/dev/zero of=/root/big bs=1M count=$mib 2>/dev/null && \
        [ $(( $(stat -c %s /root/big) >> 20 )) -eq $mib ] && \
        sync && echo 3 > /proc/sys/vm/drop_caches";
    assert_eq!(
        run(&sandbox, &["sh", "-c", write], None).await.unwrap().1,
        0
    );
    // Read whole four times: each pass hits its limit and reads back what the last let go of,
    // holding next to nothing of its own.
    let read = [
        "sh",
        "-c",
        "for i in 1 2 3 4; do sha256sum /root/big >/dev/null || exit; done",
    ];
    // A guard against a hang: four passes over its file take a while on a slow disk.
    let ended = tokio::time::timeout(HANG * 5, run(&sandbox, &read, None));
    let (lines, code) = ended.await.expect("the reads end").unwrap();
    assert_eq!((lines, code), (vec![], 0));
    close(sandbox).await;
}

/// A machine's process leads a process group of its own, so what is sent its starter's group --
/// a terminal's ctrl-c -- reaches its starter alone, which stops it.
#[cfg(unix)]
async fn a_machine_s_process_leads_a_process_group_of_its_own(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    assert_eq!(run(&sandbox, &["true"], None).await.unwrap().1, 0);
    let (pid, group) = machine();
    assert_eq!(group, pid);
    close(sandbox).await;
}

/// The one machine this process started: its pid and its process group.
#[cfg(unix)]
fn machine() -> (String, String) {
    let ps = std::process::Command::new("ps")
        .args(["-A", "-ww", "-o", "pid=,ppid=,pgid=,args="])
        .output()
        .unwrap();
    let ps = String::from_utf8(ps.stdout).unwrap();
    let ours = std::process::id().to_string();
    let machines: Vec<_> = ps
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|fields| fields.get(1) == Some(&ours.as_str()) && fields.get(4) == Some(&MACHINE))
        .map(|fields| (fields[0].to_owned(), fields[2].to_owned()))
        .collect();
    assert_eq!(machines.len(), 1, "{ps}");
    machines.into_iter().next().unwrap()
}

/// A machine's process holds a descriptor for none of a volume's files its guest is done
/// with: not one for each file the guest has made or listed, of which a package manager makes
/// tens of thousands, not one for an entry of a listing the guest was never sent, and not one
/// for each directory it listed.
#[cfg(unix)]
async fn a_machine_holds_no_descriptor_for_a_volume_s_file_its_guest_is_done_with(home: Home) {
    home.volumes.create("data").unwrap();
    let args = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("data".to_owned()),
            path: "/data".to_owned(),
            readonly: false,
        }],
        ..small()
    };
    let sandbox = home.sandbox(&args, None).await;
    let (pid, _) = machine();
    // What the process holds open: on Linux its descriptors, and on macOS what `lsof` lists.
    let open = || match std::fs::read_dir(format!("/proc/{pid}/fd")) {
        Ok(fds) => fds.count(),
        Err(_) => {
            let lsof = std::process::Command::new("lsof")
                .args(["-n", "-P", "-p", pid.as_str()])
                .output()
                .unwrap();
            String::from_utf8(lsof.stdout).unwrap().lines().count()
        }
    };
    let before = open();
    // `find` stats each entry as it reads a directory, so the kernel asks for each part of
    // the listing with the entries' attributes, and lists each directory it finds.
    let many = "mkdir /data/many && cd /data/many && seq 20000 | xargs touch \
        && seq 2000 | sed s/^/d/ | xargs mkdir \
        && for i in 1 2 3; do find /data/many > /dev/null; done";
    assert_eq!(run(&sandbox, &["sh", "-c", many], None).await.unwrap().1, 0);
    let after = open();
    close(sandbox).await;
    assert!(
        after < before + 100,
        "{before} open before 20000 files and 2000 directories were made and listed, {after} after"
    );
}

/// A machine's process holds what it was handed and none of its starter's other descriptors:
/// not one left inheritable, as one another thread is making is for a moment on macOS, which
/// held there would stay open for as long as the machine runs.
#[cfg(unix)]
async fn a_machine_s_process_holds_none_of_its_starter_s_descriptors(home: Home) {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    let (mut reader, writer) = std::io::pipe().unwrap();
    // SAFETY: a descriptor this test holds open.
    assert_ne!(
        unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) },
        -1
    );
    let sandbox = home.sandbox(&small(), None).await;
    drop(writer);
    // On a thread of its own, which a read held open does not keep this process past its end.
    let (read, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || read.send(reader.read(&mut [0; 1]).unwrap()));
    let got = tokio::task::spawn_blocking(move || got.recv_timeout(HANG))
        .await
        .unwrap();
    close(sandbox).await;
    assert_eq!(got.expect("no machine holds the pipe open"), 0);
}

async fn an_idle_sandbox_s_machine_stops_and_boots_again_with_what_it_wrote(home: Home) {
    let park = Some(Duration::from_millis(500));
    let sandbox = home.sandbox(&small(), park).await;
    // What runs past its job ends with the machine, so seeing it gone is seeing it stopped.
    let behind = ["sh", "-c", "sleep 1000 >/dev/null 2>&1 &"];
    let hashed = "sha256sum /root/a /root/b";
    let still = format!("{hashed}; ps | grep -c '[s]leep 1000'");

    // Written whole, over in scattered blocks, zeroed in place, and cut short.
    let write = "dd if=/dev/urandom of=/root/a bs=1M count=64 2>/dev/null \
                 && dd if=/dev/urandom of=/root/b bs=1M count=8 2>/dev/null \
                 && for at in 3 97 512 1500 2047; do \
                 dd if=/dev/urandom of=/root/b bs=4k count=1 seek=$at conv=notrunc 2>/dev/null; \
                 done \
                 && dd if=/dev/zero of=/root/a bs=1M count=4 seek=10 conv=notrunc 2>/dev/null \
                 && truncate -s 50M /root/a";
    let wrote = run(&sandbox, &["sh", "-c", write], None).await.unwrap();
    assert_eq!(wrote.1, 0);
    let (written, _) = run(&sandbox, &["sh", "-c", hashed], None).await.unwrap();
    run(&sandbox, &behind, None).await.unwrap();
    // A job that runs keeps it up, however long.
    let held = ["sh", "-c", "sleep 2; ps | grep -c '[s]leep 1000'"];
    assert_eq!(
        run(&sandbox, &held, None).await.unwrap(),
        (vec!["1".into()], 0)
    );

    // Idle, it stops; a job boots it again, over what it wrote, whole.
    until("parked", || sandbox.up_since().is_none()).await;
    let (lines, _) = run(&sandbox, &["sh", "-c", still.as_str()], None)
        .await
        .unwrap();
    assert_eq!(lines, [written, vec!["0".into()]].concat());

    // Its own upper disk goes with it.
    close(sandbox).await;
    let left = std::fs::read_dir(home.root.join("sandbox"))
        .unwrap()
        .count();
    assert_eq!(left, 0);
}

async fn each_machine_s_coming_up_and_going_down_is_told_in_order_with_when(home: Home) {
    let _woken = runs::subscribe();
    let before = runs::since(0, usize::MAX).last;
    let sandbox = home
        .sandbox(&small(), Some(Duration::from_millis(500)))
        .await;
    let first = sandbox.up_since().expect("up as it is made");
    run(&sandbox, &["true"], None).await.unwrap();
    // Idle, it is parked; a job boots it again; closed, it is down for good.
    until("parked", || sandbox.up_since().is_none()).await;
    run(&sandbox, &["true"], None).await.unwrap();
    let second = sandbox.up_since().expect("up again");
    assert!(second > first);
    let id = sandbox.id().to_owned();
    close(Arc::clone(&sandbox)).await;
    assert_eq!(sandbox.up_since(), None, "closed");

    let told = runs::since(before, usize::MAX);
    assert!(told.all);
    assert_eq!(told.runs.last().map(|run| run.seq), Some(told.last));
    let ours: Vec<_> = (told.runs.into_iter())
        .filter(|run| run.root == home.root)
        .collect();
    assert!(ours.iter().all(|run| run.sandbox == id));
    assert!(ours.windows(2).all(|two| two[0].seq < two[1].seq));
    let ran: Vec<_> = ours.into_iter().map(|run| run.ran).collect();
    let [
        Ran::Up { at: up },
        Ran::Down {
            started,
            ended,
            took,
        },
        Ran::Up { at: again },
        Ran::Down {
            started: started_again,
            ended: ended_again,
            took: took_again,
        },
    ] = ran[..]
    else {
        panic!("up, down, up and down, not {ran:?}");
    };
    assert_eq!((up, started), (first, first));
    assert_eq!((again, started_again), (second, second));
    assert!(started < ended && ended <= again && again < ended_again);
    // How long each was up, by the clock no one sets, is about what the wall clock says.
    for (took, started, ended) in [(took, started, ended), (took_again, again, ended_again)] {
        let wall = ended.duration_since(started).unwrap();
        assert!(
            took.abs_diff(wall) < Duration::from_millis(100),
            "{took:?} by {wall:?}"
        );
    }
}

async fn a_machine_boots_only_with_room_given_back_as_it_goes_down(home: Home) {
    let _limit = Limit::to(1);
    let disks = || {
        let dir = std::fs::read_dir(home.root.join("sandbox")).unwrap();
        let names = dir.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        names.filter(|name| name.ends_with(".ext4")).count()
    };
    let first = home
        .sandbox(&small(), Some(Duration::from_millis(500)))
        .await;
    assert_eq!(Limit::taken(), 1);

    // No room for a second's machine: it is refused, and leaves no disk.
    let vm = vec![env::current_exe().unwrap().into(), OsString::from(MACHINE)];
    let args = small();
    let second = Sandbox::create(
        &home.images,
        &home.root,
        &home.volumes,
        &args,
        vm,
        None,
        None,
        false,
        &Backing::default(),
    )
    .await;
    match second {
        Err(SandboxError::NoRoom(NoRoom(why))) => assert_eq!(why, "1 machines are up"),
        other => panic!("expected no room, got {:?}", other.map(|_| ())),
    }
    assert_eq!(disks(), 1);

    // Parked, the first gives its room back, which a second boots in.
    until("its room given back", || Limit::taken() == 0).await;
    let second = home.sandbox(&small(), None).await;
    assert_eq!(Limit::taken(), 1);

    // The first's next job finds no room to boot it again in, until the second is closed.
    let refused = run(&first, &["true"], None).await;
    assert!(
        matches!(refused, Err(SandboxError::NoRoom(_))),
        "{refused:?}"
    );
    close(second).await;
    assert_eq!(Limit::taken(), 0);
    let (lines, _) = run(&first, &["echo", "up"], None).await.unwrap();
    assert_eq!(lines, ["up"]);
    assert_eq!(Limit::taken(), 1);
    close(first).await;
    assert_eq!(Limit::taken(), 0);
}

/// A sandbox answers where its machine is -- up as it is made, parked, up again for a job, and
/// exited once closed -- with its size, when it was made, and the tag it was made by, which one
/// made by digest has none of.
async fn a_sandbox_answers_where_its_machine_is_and_how_it_was_made(home: Home) {
    let rfc3339 = |at: &str| chrono::DateTime::parse_from_rfc3339(at).unwrap().to_utc();
    // Written to the millisecond, so a time written is up to one under the one it was.
    let before = chrono::Utc::now() - chrono::TimeDelta::milliseconds(1);
    let sandbox = home.sandbox(&small(), None).await;
    let made = sandbox.answer();
    assert_eq!(made.state, SandboxState::Up);
    assert_eq!(made.tag.as_deref(), Some(ALPINE));
    assert!(made.image.starts_with("sha256:"), "{}", made.image);
    assert!(made.running);
    let size = (made.vcpus, made.memory_mib, made.disk_gib);
    assert_eq!(size, (Some(4), Some(1024), Some(2)));
    let created_at = made.created_at.clone().expect("when it was made");
    assert!(created_at.ends_with('Z'), "{created_at}");
    let created_at = rfc3339(&created_at);
    assert!(before <= created_at && created_at <= chrono::Utc::now());

    sandbox.park().await.unwrap();
    assert_eq!(sandbox.answer().state, SandboxState::Parked);
    run(&sandbox, &["true"], None).await.unwrap();
    let again = sandbox.answer();
    assert_eq!(again.state, SandboxState::Up);
    assert_eq!(again.created_at, made.created_at, "made once");

    let mut by_digest = small();
    by_digest.image = ImageName::Digest {
        digest: made.image.clone(),
    };
    let other = home.sandbox(&by_digest, None).await;
    let answered = other.answer();
    assert_eq!((answered.tag, answered.image), (None, made.image));

    close(Arc::clone(&sandbox)).await;
    let closed = sandbox.answer();
    assert_eq!(
        (closed.state, closed.running),
        (SandboxState::Exited, false)
    );
    close(other).await;
}

async fn a_sandbox_is_parked_when_asked_unless_in_use_or_parked_anyway(home: Home) {
    // Never parked by itself: only as it is asked.
    let sandbox = home.sandbox(&small(), None).await;
    run(&sandbox, &["sh", "-c", "echo kept > /root/kept"], None)
        .await
        .unwrap();
    let used = sandbox.last_used();
    assert!(used <= std::time::SystemTime::now());

    // Unused, it is parked; parked, asked again, nothing is done.
    assert!(sandbox.is_up());
    sandbox.park().await.unwrap();
    assert!(!sandbox.is_up());
    sandbox.park().await.unwrap();

    // A job boots it again, over what it wrote; while one runs, it is refused.
    let cmd = ["sleep", "30"].map(String::from).to_vec();
    let job = sandbox.exec(SandboxExecArgs::new(cmd)).await.unwrap();
    assert!(sandbox.is_up());
    assert!(matches!(sandbox.park().await, Err(SandboxError::InUse(_))));
    assert!(sandbox.is_up());
    assert!(job.get().running);

    // Parked anyway, what ran in it ends, killed.
    sandbox.park_anyway().await;
    assert!(!sandbox.is_up());
    // Its end is read off its log, which the machine's going down ends.
    let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
    let ended = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(Ok(event)) = events.next().await {
            let event = String::from_utf8(event.to_vec()).unwrap();
            if let Some(data) = event.lines().find_map(|line| line.strip_prefix("data: "))
                && let Ok(SandboxJobEntry::End(end)) = serde_json::from_str(data)
            {
                return end.code;
            }
        }
        panic!("a job's log ends with its end")
    });
    assert_eq!(ended.await.expect("the job went on"), 128 + 9);
    assert!(!job.get().running);
    let (lines, _) = run(&sandbox, &["cat", "/root/kept"], None).await.unwrap();
    assert_eq!(lines, ["kept"]);
    assert!(sandbox.last_used() >= used);
    close(Arc::clone(&sandbox)).await;
    // Closed, it is ended.
    assert!(matches!(sandbox.park().await, Err(SandboxError::Ended)));
}

async fn a_sandbox_s_disk_is_the_embedder_s_served_while_its_machine_runs(home: Home) {
    std::fs::write(home.root.join("serve"), "").unwrap();
    let sandbox = home
        .sandbox(&small(), Some(Duration::from_millis(500)))
        .await;
    let disk = home
        .root
        .join("sandbox")
        .join(format!("{}.ext4", sandbox.id()));
    let serving = || {
        SERVING
            .lock()
            .unwrap()
            .iter()
            .filter(|d| **d == disk)
            .count()
    };
    // Served no more once its machine's process has ended, a moment after it is stopped.
    let served_down = async || {
        for _ in 0..100 {
            if serving() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("its disk is still served with its machine down");
    };
    // Opened in its machine's process through the embedder's storage, given what it is served
    // from, and told once its machine booted; served while its machine runs.
    let opened = std::fs::read_to_string(mark(&disk, "opened")).unwrap();
    assert_eq!(Path::new(&opened), mark(&disk, "source"));
    assert!(mark(&disk, "booted").is_file());
    assert_eq!(serving(), 1);
    // Its disk is the embedder's to copy, running or parked.
    let copy = home.root.join("copy.ext4");
    let refused = sandbox.copy_disk(&copy).await;
    assert!(
        matches!(refused, Err(SandboxError::Unsupported(_))),
        "{refused:?}"
    );
    // What the guest writes goes through it, and is there as it boots again over it.
    run(&sandbox, &["sh", "-c", "echo kept > /root/kept"], None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    served_down().await;
    let refused = sandbox.copy_disk(&copy).await;
    assert!(
        matches!(refused, Err(SandboxError::Unsupported(_))),
        "{refused:?}"
    );
    assert!(!copy.exists());
    std::fs::remove_file(mark(&disk, "booted")).unwrap();
    let (lines, _) = run(&sandbox, &["cat", "/root/kept"], None).await.unwrap();
    assert_eq!(lines, ["kept"]);
    assert!(mark(&disk, "booted").is_file(), "booted again through it");
    assert_eq!(serving(), 1);
    // Closed, its disk is forgotten as it is removed.
    close(sandbox).await;
    served_down().await;
    assert!(FORGOTTEN.lock().unwrap().contains(&disk));
    assert!(!disk.exists());
}

/// A running sandbox synced has what its guest wrote in its disk's file, before the guest would
/// have put it there of itself. Parked, it has already; closed, it is refused.
async fn a_sandbox_synced_has_what_its_guest_wrote_in_its_disk_s_file(home: Home) {
    let sandbox = home
        .sandbox(&small(), Some(Duration::from_millis(500)))
        .await;
    let disk = home
        .root
        .join("sandbox")
        .join(format!("{}.ext4", sandbox.id()));
    // Named and filled in the guest, so that only what the guest wrote holds them: the name in
    // its directory, which its journal keeps for a few seconds before it writes it.
    let write =
        "printf 'virtx-content-%s' $((7919 * 104729)) > /root/virtx-name-$((123457 * 8191))";
    assert_eq!(
        run(&sandbox, &["sh", "-c", write], None).await.unwrap().1,
        0
    );
    assert!(sandbox.sync().await.unwrap(), "the guest says it synced");
    let name = format!("virtx-name-{}", 123457 * 8191);
    let content = format!("virtx-content-{}", 7919 * 104729);
    let held = holds(&disk, &[name.as_bytes(), content.as_bytes()]);
    assert_eq!(
        held,
        [true, true],
        "the disk's file has its name and what is in it"
    );

    // Parked, it has it already; closed, there is nothing to sync.
    tokio::time::sleep(Duration::from_secs(3)).await;
    std::fs::remove_file(mark(&disk, "booted")).unwrap();
    assert!(sandbox.sync().await.unwrap());
    assert!(!mark(&disk, "booted").exists(), "not booted to sync");
    close(Arc::clone(&sandbox)).await;
    let refused = sandbox.sync().await;
    assert!(matches!(refused, Err(SandboxError::Ended)), "{refused:?}");
}

async fn a_park_waits_for_a_slow_disk_before_ending_the_machine(home: Home) {
    std::fs::write(home.root.join("slow-flush"), "").unwrap();
    let sandbox = home.sandbox(&small(), None).await;
    let write = ["sh", "-c", "echo kept > /root/kept"];
    assert_eq!(run(&sandbox, &write, None).await.unwrap().1, 0);
    std::fs::write(home.root.join("delay"), "").unwrap();
    tokio::time::timeout(HANG, sandbox.park())
        .await
        .unwrap()
        .unwrap();
    assert!(home.root.join("flushed").exists());
    let read = ["cat", "/root/kept"];
    assert_eq!(
        run(&sandbox, &read, None).await.unwrap(),
        (vec!["kept".to_owned()], 0)
    );
    close(sandbox).await;
}

/// A sandbox closed while its guest syncs hears the guest say it synced, and is closed once it
/// has, not once the sync has waited out its 5 s.
async fn a_sandbox_closed_while_it_syncs_hears_its_guest_sync(home: Home) {
    let sandbox = home.sandbox(&small().memory_mib(2048), None).await;
    // Written and left dirty, held back from writeback, so the guest's sync has it to write.
    let dirty = "echo 90 > /proc/sys/vm/dirty_ratio \
        && echo 80 > /proc/sys/vm/dirty_background_ratio \
        && echo 360000 > /proc/sys/vm/dirty_expire_centisecs \
        && dd if=/dev/urandom of=/root/dirty bs=1M count=128 2>/dev/null";
    let (lines, code) = run(&sandbox, &["sh", "-c", dirty], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    let began = Instant::now();
    // Unconstrained, its first poll is not cut short by the task's budget: it takes the
    // sandbox's turn, asks the guest to sync and waits for the answer.
    let mut syncing = std::pin::pin!(tokio::task::unconstrained(sandbox.sync()));
    let polled = std::future::poll_fn(|cx| Poll::Ready(syncing.as_mut().poll(cx))).await;
    assert!(polled.is_pending(), "{polled:?}");
    // Closed as the guest writes what was left dirty.
    let (synced, ()) = tokio::join!(syncing, close(Arc::clone(&sandbox)));
    let took = began.elapsed();
    assert!(matches!(synced, Ok(true)), "{synced:?} after {took:?}");
}

/// Whether the file at `path` holds each of `whats` anywhere in it.
fn holds(path: &Path, whats: &[&[u8]]) -> Vec<bool> {
    use std::io::Read as _;
    const ZEROS: [u8; 4096] = [0; 4096];
    let longest = whats.iter().map(|what| what.len()).max().unwrap_or(0);
    let mut file = std::fs::File::open(path).unwrap();
    let mut held = vec![false; whats.len()];
    let mut window = Vec::new();
    let mut chunk = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut chunk).unwrap();
        if read == 0 {
            return held;
        }
        // The end of the chunk before, for what lies across the two.
        window.drain(..window.len().saturating_sub(longest));
        window.extend_from_slice(&chunk[..read]);
        if chunk[..read]
            .chunks(ZEROS.len())
            .all(|page| page == &ZEROS[..page.len()])
        {
            continue;
        }
        for (what, held) in whats.iter().zip(&mut held) {
            *held |= window.windows(what.len()).any(|at| at == *what);
        }
    }
}

/// A running sandbox's disk copied while its guest writes all along is a whole filesystem, with
/// what the guest wrote before the copy and had not yet put on the disk; the machine runs on. A
/// parked one's is copied as its machine left it, and a closed one's is not.
async fn a_sandbox_s_disk_copied_as_it_writes_or_parked_is_whole_with_what_was_written(home: Home) {
    let sandbox = home
        .sandbox(&small(), Some(Duration::from_millis(500)))
        .await;
    let disk = home
        .root
        .join("sandbox")
        .join(format!("{}.ext4", sandbox.id()));
    let writes =
        "i=0; while :; do i=$((i+1)); head -c 65536 /dev/urandom > /root/w.$((i % 64)); done";
    let writing = sandbox
        .exec(SandboxExecArgs::new(["sh", "-c", writes]))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    // In the guest's cache, not yet on its disk, as the copy is asked for.
    let kept = ["sh", "-c", "echo kept > /root/kept"];
    assert_eq!(run(&sandbox, &kept, None).await.unwrap().1, 0);
    let copies = home.volumes.create("copies").unwrap();
    let copy = |name: &str| copies.path().join("files").join(name);
    sandbox.copy_disk(&copy("running.ext4")).await.unwrap();
    // Its machine runs on, and what ran in it.
    assert!(writing.get().running, "{:?}", writing.get());
    let (lines, code) = run(&sandbox, &["cat", "/root/kept"], None).await.unwrap();
    assert_eq!((lines, code), (vec!["kept".to_owned()], 0));

    // Parked, its disk is copied with no machine to wake: it boots again only for a job.
    let parked = ["sh", "-c", "echo parked > /root/parked"];
    assert_eq!(run(&sandbox, &parked, None).await.unwrap().1, 0);
    sandbox.remove_job(&writing.get().id).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    std::fs::remove_file(mark(&disk, "booted")).unwrap();
    sandbox.copy_disk(&copy("parked.ext4")).await.unwrap();
    assert!(!mark(&disk, "booted").exists());
    assert_eq!(run(&sandbox, &["true"], None).await.unwrap().1, 0);
    assert!(mark(&disk, "booted").is_file(), "it was parked");
    // Closed, it has no disk to copy.
    close(Arc::clone(&sandbox)).await;
    let refused = sandbox.copy_disk(&copy("closed.ext4")).await;
    assert!(matches!(refused, Err(SandboxError::Ended)), "{refused:?}");

    // Each copy, as another machine reads it: its journal replayed as a mount does, and then
    // clean, with what was written before it.
    let checking = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("copies".into()),
            path: "/copies".into(),
            readonly: false,
        }],
        ..small()
    };
    let checker = home.sandbox(&checking, None).await;
    apk_add(&checker, &["e2fsprogs", "e2fsprogs-extra"]).await;
    for (name, written) in [("running", "kept"), ("parked", "parked")] {
        let copy = format!("/copies/{name}.ext4");
        let replay = ["e2fsck", "-y", "-E", "journal_only", &copy];
        let (lines, code) = run(&checker, &replay, None).await.unwrap();
        assert!(code <= 1, "{name}: {code}: {lines:#?}");
        let check = ["e2fsck", "-f", "-n", &copy];
        let (lines, code) = run(&checker, &check, None).await.unwrap();
        assert_eq!(code, 0, "{name}: {lines:#?}");
        let cat = format!("cat /upper/root/{written}");
        let (lines, _) = run(&checker, &["debugfs", "-R", &cat, &copy], None)
            .await
            .unwrap();
        assert!(lines.contains(&written.to_owned()), "{name}: {lines:#?}");
    }
    close(checker).await;
}

/// A machine paused for longer than its guest may be silent, as one is while its disk is copied,
/// runs on once it is resumed, with what ran in it.
async fn a_machine_paused_past_the_silence_bound_runs_on(home: Home) {
    let vm = vec![
        env::current_exe().unwrap().into(),
        OsString::from(MACHINE_HEARD_BRIEFLY),
    ];
    let args = small();
    let sandbox = Sandbox::create(
        &home.images,
        &home.root,
        &home.volumes,
        &args,
        vm,
        None,
        None,
        false,
        &Backing::default(),
    )
    .await
    .unwrap();
    let waiting = sandbox
        .exec(SandboxExecArgs::new(["sleep", "120"]))
        .await
        .unwrap();
    let machine = sandbox.machine().await.unwrap();
    tokio::task::spawn_blocking(move || {
        let _paused = machine.pause().unwrap();
        std::thread::sleep(Duration::from_secs(15));
    })
    .await
    .unwrap();
    // Past a few of the silence's checks, and pings.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(waiting.get().running, "{:?}", waiting.get());
    assert_eq!(run(&sandbox, &["true"], None).await.unwrap().1, 0);
    close(sandbox).await;
}

async fn a_guest_that_powers_itself_off_ends_its_machine_and_its_jobs(home: Home) {
    let sandbox = home
        .sandbox(&small(), Some(Duration::from_millis(500)))
        .await;
    let off = ["sh", "-c", "sleep 1; poweroff -f"];
    let ended = tokio::time::timeout(Duration::from_secs(60), run(&sandbox, &off, None)).await;
    // Its job never says it ended: it ends as killed, with the machine.
    assert_eq!(ended.expect("the machine ends").unwrap().1, 137);
    assert!(sandbox.idle().is_some());
    let after = run(&sandbox, &["true"], None).await;
    assert!(matches!(after, Err(SandboxError::Ended)), "{after:?}");
    close(sandbox).await;
}

/// A guest that halts rather than powering off, as `halt -f` does, leaves the machine's
/// process running and answers nothing: once it has been silent past the bound, its machine is
/// ended and its jobs with it, as on a power-off. One that is up answers, however long its
/// job runs quietly and however busy it keeps it.
async fn a_guest_that_halts_ends_its_machine_and_its_jobs(home: Home) {
    let vm = vec![
        env::current_exe().unwrap().into(),
        OsString::from(MACHINE_HEARD_BRIEFLY),
    ];
    let park_after = Some(Duration::from_millis(500));
    let args = small();
    let sandbox = Sandbox::create(
        &home.images,
        &home.root,
        &home.volumes,
        &args,
        vm,
        park_after,
        None,
        false,
        &Backing::default(),
    )
    .await
    .unwrap();
    // Busy for 13 s, saying nothing of its own: past the 10 s after which one that answered no
    // ping would have been ended, by a margin.
    let busy = [
        "sh",
        "-c",
        "for i in 1 2; do timeout 13 sh -c 'while :; do :; done' & done; wait; true",
    ];
    let lived = run(&sandbox, &busy, None).await;
    assert_eq!(lived.unwrap().1, 0, "a busy guest is ended");
    let halt = ["sh", "-c", "sleep 1; halt -f"];
    let ended = tokio::time::timeout(Duration::from_secs(60), run(&sandbox, &halt, None)).await;
    assert_eq!(ended.expect("the machine ends").unwrap().1, 137);
    assert!(sandbox.idle().is_some());
    let after = run(&sandbox, &["true"], None).await;
    assert!(matches!(after, Err(SandboxError::Ended)), "{after:?}");
    close(sandbox).await;
}

async fn a_sandbox_closed_while_its_machine_stops_leaves_nothing(home: Home) {
    // The machine is parked about 500 ms after its last job ends, and syncs for a hundred or
    // so: one close per delay across that.
    for delay in (450..=700).step_by(50) {
        let args = small();
        let sandbox = home.sandbox(&args, Some(Duration::from_millis(500))).await;
        // Left in the guest's page cache, so stopping the machine takes the while it syncs.
        let big = ["dd", "if=/dev/zero", "of=/root/big", "bs=1M", "count=256"];
        run(&sandbox, &big, None).await.unwrap();

        tokio::time::sleep(Duration::from_millis(delay)).await;
        close(sandbox).await;
        let left = std::fs::read_dir(home.root.join("sandbox"))
            .unwrap()
            .count();
        assert_eq!(left, 0, "closed after {delay} ms");
    }
}

async fn a_sandbox_s_writable_layer_is_as_large_as_asked(home: Home) {
    let asked = [(DEFAULT_DISK_GIB, small()), (8, small().disk_gib(8))];
    for (gib, args) in asked {
        let sandbox = home.sandbox(&args, None).await;
        // The root is the overlay, whose size is its writable layer's.
        let df = ["sh", "-c", "df -k / | tail -n 1 | awk '{print $2}'"];
        let (lines, _) = run(&sandbox, &df, None).await.unwrap();
        let kib: u64 = lines[0].parse().unwrap();
        // Less what ext4 keeps for itself.
        let size = u64::from(gib) << 20;
        assert!(
            kib <= size && kib > size * 9 / 10,
            "{kib} KiB for {gib} GiB"
        );
        close(sandbox).await;
    }
}

async fn a_resized_sandbox_boots_so_with_its_disk_grown_and_is_kept_so(home: Home) {
    let mut args = small();
    args.vcpus = Some(2);
    args.disk_gib = Some(1);
    let sandbox = home.making(&args, None, true).await;
    let sandbox = sandbox.unwrap();
    let said = async |sandbox: &Arc<Sandbox>, cmd: &str| -> String {
        let (lines, _) = run(sandbox, &["sh", "-c", cmd], None).await.unwrap();
        lines.join("\n")
    };
    // `df -k /`'s size, in GiB, rounded: the overlay's, whose size is its writable layer's.
    let disk = async |sandbox: &Arc<Sandbox>| -> u64 {
        let kib: u64 = said(sandbox, "df -k / | awk 'NR==2 {print $2}'")
            .await
            .parse()
            .unwrap();
        (kib + (1 << 19)) >> 20
    };
    let resize = |vcpus, memory_mib, disk_gib| SandboxResizeArgs {
        vcpus,
        memory_mib,
        disk_gib,
    };
    assert_eq!(said(&sandbox, "nproc").await, "2");
    assert_eq!(disk(&sandbox).await, 1);
    let before = sandbox.answer();
    let huge = resize(None, Some(u32::MAX), Some(2));
    let refused = sandbox.resize(&huge).await;
    assert!(
        matches!(refused, Err(SandboxError::Invalid(_))),
        "{refused:?}"
    );
    assert_eq!(sandbox.answer(), before);
    assert!(sandbox.is_up());
    // Written over its image, and taken from it: both as they were once it is grown.
    let write = "echo kept > /root/kept && chmod 700 /root/kept && rm /etc/alpine-release";
    said(&sandbox, write).await;

    // In use: its vCPUs and memory refused, and its disk grown at its next boot, left up.
    let sleeping = sandbox.exec(SandboxExecArgs::new(["sleep", "600"]));
    let sleeping = sleeping.await.unwrap().get().id;
    let refused = sandbox.resize(&resize(Some(3), None, None)).await;
    assert!(
        matches!(refused, Err(SandboxError::InUse(_))),
        "{refused:?}"
    );
    let grown = sandbox.resize(&resize(None, None, Some(3))).await.unwrap();
    let size = |sandbox: virtx_core::Sandbox| {
        let virtx_core::Sandbox {
            vcpus,
            memory_mib,
            disk_gib,
            state,
            ..
        } = sandbox;
        (vcpus, memory_mib, disk_gib, state)
    };
    assert_eq!(
        size(grown),
        (Some(2), Some(1024), Some(3), SandboxState::Up)
    );
    assert!(sandbox.is_up(), "not parked for its disk");
    assert_eq!(disk(&sandbox).await, 1, "the size it booted with");

    // Parked, and booted again with its disk grown.
    sandbox.remove_job(&sleeping).unwrap();
    sandbox.park().await.unwrap();
    assert_eq!(disk(&sandbox).await, 3);
    assert_eq!(said(&sandbox, "cat /root/kept").await, "kept");
    assert_eq!(said(&sandbox, "stat -c %a /root/kept").await, "700");
    let release = "test -e /etc/alpine-release && echo there || echo gone";
    assert_eq!(said(&sandbox, release).await, "gone");

    // Unused: parked for its vCPUs and memory, and booted so.
    let resized = sandbox.resize(&resize(Some(3), Some(1536), None)).await;
    let resized = resized.unwrap();
    assert_eq!(resized, sandbox.answer(), "answered as it is now");
    assert_eq!(
        size(resized),
        (Some(3), Some(1536), Some(3), SandboxState::Parked)
    );
    assert_eq!(said(&sandbox, "nproc").await, "3");
    let meminfo = "awk '/MemTotal/ {print $2}' /proc/meminfo";
    let kib: u64 = said(&sandbox, meminfo).await.parse().unwrap();
    assert!((1300 << 10..=1536 << 10).contains(&kib), "{kib} KiB");
    assert_eq!(disk(&sandbox).await, 3);

    // Never shrunk, and no size a sandbox is not made with.
    for refused in [
        resize(None, None, Some(2)),
        resize(Some(0), None, None),
        resize(None, Some(32), None),
        resize(None, None, Some(1025)),
    ] {
        let answered = sandbox.resize(&refused).await;
        assert!(
            matches!(answered, Err(SandboxError::Invalid(_))),
            "{refused:?}: {answered:?}"
        );
    }

    // Kept so past its server, and grown again there.
    leave(sandbox).await;
    let known = home.kept();
    let again = &known[0];
    assert_eq!(said(again, "nproc").await, "3");
    let grown = again.resize(&resize(None, None, Some(4))).await.unwrap();
    assert_eq!(
        (grown.disk_gib, grown.state),
        (Some(4), SandboxState::Up),
        "left up for its disk"
    );
    leave(Arc::clone(again)).await;
    let known = home.kept();
    let again = &known[0];
    assert_eq!(disk(again).await, 4);
    assert_eq!(said(again, "cat /root/kept").await, "kept");
    close(Arc::clone(again)).await;
    assert_eq!(home.left(), Vec::<String>::new());
}

/// A sandbox's args are what it was made with, its image by the digest it boots and its size as
/// last resized to, and the same once it is known again past its server.
async fn a_sandbox_s_args_are_what_it_was_made_with_as_last_resized(home: Home) {
    home.volumes.create("data").unwrap();
    let asked = SandboxCreateArgs {
        name: Some("named".to_owned()),
        volumes: vec![VolumeMount {
            volume: Some("data".to_owned()),
            path: "/data".to_owned(),
            readonly: true,
        }],
        disk_gib: Some(1),
        ..small()
    };
    let sandbox = home.making(&asked, None, true).await;
    let sandbox = sandbox.unwrap();
    let mut made = asked.clone();
    made.image = ImageName::Digest {
        digest: sandbox.answer().image,
    };
    assert_eq!(sandbox.args(), made);

    let resize = SandboxResizeArgs {
        memory_mib: Some(1536),
        disk_gib: Some(2),
        ..SandboxResizeArgs::default()
    };
    let now = sandbox.resize(&resize).await.unwrap();
    let mut resized = made.clone();
    resized.vcpus = now.vcpus;
    resized.memory_mib = now.memory_mib;
    resized.disk_gib = Some(2);
    assert_eq!(sandbox.args(), resized);

    leave(sandbox).await;
    let known = home.kept();
    assert_eq!(known[0].args(), resized);
    close(Arc::clone(&known[0])).await;
}

async fn a_sandbox_whose_disk_fails_to_grow_boots_on_it_as_it_was(home: Home) {
    let mut args = small();
    args.disk_gib = Some(1);
    let sandbox = home.sandbox(&args, None).await;
    let said = async |sandbox: &Arc<Sandbox>, cmd: &str| -> String {
        let (lines, _) = run(sandbox, &["sh", "-c", cmd], None).await.unwrap();
        lines.join("\n")
    };
    let disk = async |sandbox: &Arc<Sandbox>| -> u64 {
        let kib: u64 = said(sandbox, "df -k / | awk 'NR==2 {print $2}'")
            .await
            .parse()
            .unwrap();
        (kib + (1 << 19)) >> 20
    };
    let resize = |disk_gib| SandboxResizeArgs {
        disk_gib: Some(disk_gib),
        ..SandboxResizeArgs::default()
    };
    // A file with holes larger than the disk, which a grow reads whole and refuses.
    said(&sandbox, "truncate -s 2G /root/f && echo kept > /root/kept").await;
    let grown = sandbox.resize(&resize(3)).await.unwrap();
    assert_eq!((grown.disk_gib, grown.state), (Some(3), SandboxState::Up));

    // Its grow fails, and it boots on its disk as it was, which the embedder's disks still know.
    sandbox.park().await.unwrap();
    assert_eq!(said(&sandbox, "cat /root/kept").await, "kept");
    assert_eq!(disk(&sandbox).await, 1);
    let file = home
        .root
        .join("sandbox")
        .join(format!("{}.ext4", sandbox.id()));
    assert!(!FORGOTTEN.lock().unwrap().contains(&file));

    // Taken down to the size it has, not under it; and grown at a later boot once it can be.
    let back = sandbox.resize(&resize(2)).await.unwrap();
    assert_eq!(back.disk_gib, Some(2));
    said(&sandbox, "rm /root/f").await;
    sandbox.park().await.unwrap();
    assert_eq!(disk(&sandbox).await, 2);
    let refused = sandbox.resize(&resize(1)).await;
    assert!(
        matches!(refused, Err(SandboxError::Invalid(_))),
        "{refused:?}"
    );
    assert_eq!(sandbox.resize(&resize(2)).await.unwrap().disk_gib, Some(2));
    close(sandbox).await;
}

/// A sandbox's disk is made all its file by the embedder's disks before it is grown, forgotten
/// by them once the grown disk is written, and served as grown; one they fail to make whole or
/// to forget is left as it was.
async fn a_sandbox_s_disk_is_made_whole_by_the_embedder_before_it_is_grown(home: Home) {
    std::fs::write(home.root.join("serve"), "").unwrap();
    let mut args = small();
    args.disk_gib = Some(1);
    let sandbox = home.sandbox(&args, None).await;
    let disk = home
        .root
        .join("sandbox")
        .join(format!("{}.ext4", sandbox.id()));
    let made_whole = || -> Vec<u64> {
        let whole = WHOLE.lock().unwrap();
        whole
            .iter()
            .filter(|(d, _)| *d == disk)
            .map(|(_, len)| *len)
            .collect()
    };
    let forgotten = || {
        FORGOTTEN
            .lock()
            .unwrap()
            .iter()
            .filter(|d| **d == disk)
            .count()
    };
    let served_last = || -> u64 {
        let served = SERVED.lock().unwrap();
        served.iter().rev().find(|(d, _)| *d == disk).unwrap().1
    };
    let len = || std::fs::metadata(&disk).unwrap().len();
    let resize = |disk_gib| SandboxResizeArgs {
        disk_gib: Some(disk_gib),
        ..SandboxResizeArgs::default()
    };
    run(&sandbox, &["sh", "-c", "echo kept > /root/kept"], None)
        .await
        .unwrap();

    // Booted again with nothing to grow: nothing asked of the embedder.
    sandbox.park().await.unwrap();
    run(&sandbox, &["true"], None).await.unwrap();
    assert_eq!(made_whole(), Vec::<u64>::new());

    // Not made whole: not grown, and booted on as it was.
    std::fs::write(home.root.join("whole-fails"), "").unwrap();
    sandbox.resize(&resize(2)).await.unwrap();
    sandbox.park().await.unwrap();
    let (lines, _) = run(&sandbox, &["cat", "/root/kept"], None).await.unwrap();
    assert_eq!(lines, ["kept"]);
    assert_eq!(made_whole(), [1 << 30]);
    assert_eq!((len(), forgotten()), (1 << 30, 0));

    // Made whole and not forgotten: not grown, and booted on as it was.
    std::fs::remove_file(home.root.join("whole-fails")).unwrap();
    std::fs::write(home.root.join("forget-fails"), "").unwrap();
    sandbox.park().await.unwrap();
    let (lines, _) = run(&sandbox, &["cat", "/root/kept"], None).await.unwrap();
    assert_eq!(lines, ["kept"]);
    assert_eq!(made_whole(), [1 << 30, 1 << 30]);
    assert_eq!((len(), forgotten()), (1 << 30, 1));

    // Made whole as it was, then grown and forgotten.
    std::fs::remove_file(home.root.join("forget-fails")).unwrap();
    sandbox.park().await.unwrap();
    let (lines, _) = run(&sandbox, &["cat", "/root/kept"], None).await.unwrap();
    assert_eq!(lines, ["kept"]);
    assert_eq!(made_whole(), [1 << 30, 1 << 30, 1 << 30]);
    assert_eq!((len().div_ceil(1 << 30), forgotten()), (2, 2));
    assert_eq!(served_last(), len(), "served as grown");
    close(sandbox).await;
}

async fn a_sandbox_without_a_network_reaches_nothing_off_its_machine(home: Home) {
    // A public address by number, so no name has to resolve: Google's DNS, over HTTPS.
    let out = ["nc", "-z", "-w", "5", "8.8.8.8", "443"];
    let with = home.sandbox(&small(), None).await;
    assert_eq!(run(&with, &out, None).await.unwrap().1, 0);
    let named = ["nc", "-z", "-w", "5", "dns.google", "443"];
    let (lines, code) = run(&with, &named, None).await.unwrap();
    assert_eq!(code, 0, "reached no name: {lines:?}");
    // The nameserver at its v6 address: the guest's v6 is up, though a host without v6 reaches
    // nothing on it beyond.
    let over_v6 = ["nslookup", "dns.google", "fd00::3"];
    let (lines, code) = run(&with, &over_v6, None).await.unwrap();
    assert_eq!(code, 0, "resolved nothing over v6: {lines:?}");
    close(with).await;
    // A published port gives the machine its network device, and still no way out.
    for ports in [vec![], vec![8080.into()]] {
        let args = SandboxCreateArgs {
            network: false,
            ports: ports.clone(),
            ..small()
        };
        let without = home.sandbox(&args, None).await;
        let (lines, code) = run(&without, &out, None).await.unwrap();
        assert_ne!(code, 0, "reached out with ports {ports:?}: {lines:?}");
        close(without).await;
    }
}

/// Each flow a sandbox opens to the internet is put to the embedder's `Outward` in its machine's
/// process, with what the server gave it: a flow refused there is refused in the guest, and what
/// it tells reaches the server with the sandbox it came from.
async fn the_embedder_decides_and_hears_of_each_flow_to_the_internet(home: Home) {
    let root = home.root.clone();
    outward::set_given(move |at| {
        (at == root).then(|| serde_json::json!({ "refuse": ["1.1.1.1"] }))
    });
    let heard = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&heard);
    outward::set_told(move |sandbox, root, message| {
        kept.lock()
            .unwrap()
            .push((sandbox.to_owned(), root.to_owned(), message));
    });
    let sandbox = home.sandbox(&small(), None).await;
    let script = "nc -z -w 5 8.8.8.8 443; echo $?; nc -z -w 5 1.1.1.1 443; echo $?; \
        nslookup -timeout=1 example.com 8.8.8.8 >/dev/null 2>&1; true";
    let (lines, _) = run(&sandbox, &["sh", "-c", script], None).await.unwrap();
    assert_eq!(lines[0], "0", "a flow let through is reached: {lines:?}");
    assert_ne!(lines[1], "0", "a flow refused is refused: {lines:?}");
    let id = sandbox.id().to_owned();
    close(sandbox).await;

    let told: Vec<_> = (heard.lock().unwrap().iter())
        .filter(|(_, root, _)| *root == home.root)
        .inspect(|(sandbox, _, _)| assert_eq!(*sandbox, id))
        .map(|(_, _, message)| message.clone())
        .collect();
    assert!(told.len() >= 2, "told too little: {told:?}");
    assert_eq!(
        told[..2],
        [
            serde_json::json!({ "to": "8.8.8.8:443", "refused": false }),
            serde_json::json!({ "to": "1.1.1.1:443", "refused": true }),
        ]
    );
    assert!(
        told[2..]
            .iter()
            .any(|m| m == &serde_json::json!({ "to": "8.8.8.8:53", "refused": false })),
        "a datagram's destination is put to it too: {told:?}"
    );
}

/// A sandbox's machine booted where the server watches usage measures itself once it is up:
/// each window, the time its vCPUs ran -- most of the window while a command spins on one of
/// them -- the memory its process holds, its peak no less, and the memory the guest used as its
/// agent says it, of all the guest has, which the server hears with the sandbox they came from,
/// and the sandbox keeps the last of while it is up.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn a_sandbox_s_machine_measures_itself_where_the_server_watches(home: Home) {
    use virtx_uvm::usage::{self, Sample};

    // Windows of 5 s, not virtx cloud's 10: the server's to choose.
    let mut watch = usage::watch(Duration::from_secs(5), 1000);
    let sandbox = home.sandbox(&small(), None).await;
    // One vCPU spun for two windows and more.
    let spin = "timeout 13 sh -c 'while :; do :; done'; true";
    let (lines, code) = run(&sandbox, &["sh", "-c", spin], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    let last = sandbox.usage();
    let id = sandbox.id().to_owned();
    close(sandbox).await;

    let measured: Vec<Sample> = std::iter::from_fn(|| watch.try_recv())
        .filter(|measured| measured.root == home.root)
        .inspect(|measured| assert_eq!(measured.sandbox, id))
        .map(|measured| measured.sample)
        .collect();
    assert!(measured.len() >= 2, "measured too little: {measured:?}");
    assert!(
        last.is_some_and(|last| measured.contains(&last)),
        "the last kept: {last:?} of {measured:?}"
    );
    for sample in &measured {
        assert!(
            (5_000..10_000).contains(&sample.window_ms),
            "a window of its own length: {sample:?}"
        );
        assert!(sample.memory >= 16 << 20, "its memory held: {sample:?}");
        assert!(sample.memory_peak >= sample.memory, "{sample:?}");
    }
    // A window ending two seconds past the agent's last saying, as while the machine shuts down,
    // has none.
    let guests: Vec<_> = measured.iter().filter_map(|sample| sample.guest).collect();
    assert!(guests.len() >= 2, "the guest's memory said: {measured:?}");
    for guest in &guests {
        // All of the 1 GiB the guest has but what its kernel keeps for itself.
        assert!(
            (512 << 20..=1 << 30).contains(&guest.total),
            "the guest's all: {guest:?}"
        );
        assert!(
            0 < guest.used && guest.used <= guest.used_peak && guest.used_peak <= guest.total,
            "{guest:?}"
        );
    }
    let busiest = measured.iter().max_by_key(|sample| sample.cpu_ns).unwrap();
    assert!(
        busiest.cpu_ns >= busiest.window_ms * 1_000_000 * 3 / 4,
        "a vCPU spun for the whole window: {busiest:?}"
    );
    assert!(
        busiest.cpu_peak_ns >= 750_000_000,
        "a second of it spun whole: {busiest:?}"
    );
}

/// A sandbox's egress policy is held at its machine's gateway: a name it allows resolves and what
/// it resolved to is reached, a name it does not is no name, and an address goes only where a
/// rule or a lookup lets it.
async fn a_sandbox_s_egress_policy_is_held_at_its_gateway(home: Home) {
    let policy = EgressPolicy::new()
        .allow(EgressTarget::Host("dns.google".into()))
        .allow(EgressTarget::Cidr("1.1.1.0/24".into()));
    let args = small().egress_policy(policy);
    let sandbox = home.sandbox(&args, None).await;
    // Public addresses by number first, before any lookup pins one: Quad9's is no rule's.
    let script = "nc -z -w 5 9.9.9.9 443; echo $?; nc -z -w 5 1.1.1.1 443; echo $?; \
        nc -z -w 5 dns.google 443; echo $?; nc -z -w 5 example.com 443; echo $?";
    let (lines, _) = run(&sandbox, &["sh", "-c", script], None).await.unwrap();
    let codes: Vec<_> = lines
        .iter()
        .filter(|line| line.parse::<i32>().is_ok())
        .collect();
    assert_eq!(codes.len(), 4, "{lines:?}");
    assert_ne!(
        codes[0], "0",
        "an address no rule allows is reached: {lines:?}"
    );
    assert_eq!(
        codes[1], "0",
        "an address a CIDR allows is not reached: {lines:?}"
    );
    assert_eq!(codes[2], "0", "an allowed name is not reached: {lines:?}");
    assert_ne!(codes[3], "0", "a name no rule allows is reached: {lines:?}");
    close(sandbox).await;
}

/// Each way through a port, the guest's listener on its loopback alone for the way in.
async fn a_sandbox_s_published_ports_carry_megabytes_each_way(home: Home) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const SIZE: usize = 4 << 20;
    let args = SandboxCreateArgs {
        network: false,
        ports: vec![8080.into(), 8081.into()],
        ..small()
    };
    let sandbox = home.sandbox(&args, None).await;
    let listening = |port: u16| format!("until netstat -ltn | grep -q :{port}; do sleep 0.1; done");

    let counting = tokio::spawn({
        let sandbox = Arc::clone(&sandbox);
        async move {
            run(
                &sandbox,
                &["sh", "-c", "nc -l -s 127.0.0.1 -p 8080 | wc -c"],
                None,
            )
            .await
        }
    });
    run(&sandbox, &["sh", "-c", &listening(8080)], None)
        .await
        .unwrap();
    let mut stream = sandbox.connect(8080).await.unwrap();
    stream.write_all(&vec![7; SIZE]).await.unwrap();
    stream.shutdown().await.unwrap();
    let (lines, code) = counting.await.unwrap().unwrap();
    assert_eq!((lines, code), (vec![SIZE.to_string()], 0));

    let serving = tokio::spawn({
        let sandbox = Arc::clone(&sandbox);
        let serve = format!("head -c {SIZE} /dev/zero | nc -l -p 8081");
        async move { run(&sandbox, &["sh", "-c", &serve], None).await }
    });
    run(&sandbox, &["sh", "-c", &listening(8081)], None)
        .await
        .unwrap();
    let mut stream = sandbox.connect(8081).await.unwrap();
    let mut got = vec![1; SIZE];
    stream.read_exact(&mut got).await.unwrap();
    assert!(got.iter().all(|&b| b == 0));
    drop(stream);
    serving.await.unwrap().unwrap();
    close(sandbox).await;
}

/// A process reaches a port on local at the gateway while the port is taken, without a
/// network: carried both ways once a taker accepts it, refused when it does not or no one takes
/// the port, and refused for a port the sandbox was not made with. The same number in the
/// sandbox is another port.
async fn a_sandbox_s_port_on_local_is_reached_while_it_is_taken(home: Home) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let args = SandboxCreateArgs {
        network: false,
        ports: vec![
            PortSpec::new(9222).on(PortSide::Local).label("echo"),
            PortSpec::new(9222),
        ],
        ..small()
    };
    let sandbox = home.sandbox(&args, None).await;
    let answered = sandbox.answer().ports;
    assert_eq!(
        answered,
        [
            SandboxPort {
                port: 9222,
                on: PortSide::Local,
                url: None,
                label: Some("echo".into())
            },
            SandboxPort {
                port: 9222,
                on: PortSide::Sandbox,
                url: None,
                label: None
            }
        ]
    );
    let ask = ["sh", "-c", "echo hi | nc -w 5 10.0.2.2 9222"];

    // No one takes it.
    let (lines, code) = run(&sandbox, &ask, None).await.unwrap();
    assert_ne!(code, 0, "reached a port no one takes: {lines:?}");

    let taker = sandbox.take_client_port(9222).unwrap();
    let asking = tokio::spawn({
        let sandbox = Arc::clone(&sandbox);
        async move { run(&sandbox, &ask, None).await }
    });
    let mut carried = taker.next().await.unwrap().accept().await.unwrap();
    let mut said = [0u8; 3];
    carried.read_exact(&mut said).await.unwrap();
    assert_eq!(&said, b"hi\n");
    carried.write_all(b"back\n").await.unwrap();
    drop(carried);
    let (lines, code) = asking.await.unwrap().unwrap();
    assert_eq!((lines, code), (vec!["back".to_owned()], 0));

    // Not accepted.
    let asking = tokio::spawn({
        let sandbox = Arc::clone(&sandbox);
        async move { run(&sandbox, &ask, None).await }
    });
    drop(taker.next().await.unwrap());
    let (lines, code) = asking.await.unwrap().unwrap();
    assert_ne!(code, 0, "reached a connection not accepted: {lines:?}");

    // Not one it was made with.
    let other = ["nc", "-z", "-w", "5", "10.0.2.2", "5037"];
    assert_ne!(run(&sandbox, &other, None).await.unwrap().1, 0);
    drop(taker);
    close(sandbox).await;
}

/// A container engine in a sandbox adds its rules with the image's iptables and ip6tables, over
/// nf_tables or legacy: Docker's masquerade, its `addrtype` and `conntrack` matches, a published
/// port's DNAT, and rules in the raw, mangle and filter tables with `-j REJECT`.
async fn a_sandbox_s_iptables_adds_the_rules_a_container_engine_does(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let rules = "apk add --no-cache -q iptables iptables-legacy >/dev/null || exit 9
        for t in iptables-nft iptables-legacy ip6tables-nft ip6tables-legacy; do
            case $t in
                ip6*) net=fd00:dead::/64 ip=fd00:dead::2 to=[fd00:dead::2]:80 ;;
                *) net=172.17.0.0/16 ip=172.17.0.2 to=172.17.0.2:80 ;;
            esac
            $t -t nat -A POSTROUTING -s $net ! -o docker0 -j MASQUERADE || exit 1
            $t -t nat -A PREROUTING -m addrtype --dst-type LOCAL -j RETURN || exit 1
            $t -t nat -A PREROUTING -p tcp --dport 8080 -j DNAT --to-destination $to || exit 1
            $t -A FORWARD -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT || exit 1
            $t -A FORWARD -i docker0 -o docker0 -j REJECT || exit 1
            $t -t raw -A PREROUTING -d $ip ! -i docker0 -j DROP || exit 1
            $t -t mangle -A PREROUTING -i docker0 -j MARK --set-mark 1 || exit 1
            echo $t
        done";
    let (lines, code) = run(&sandbox, &["sh", "-c", rules], None).await.unwrap();
    assert_eq!(
        (lines, code),
        (
            vec![
                "iptables-nft".into(),
                "iptables-legacy".into(),
                "ip6tables-nft".into(),
                "ip6tables-legacy".into(),
            ],
            0
        )
    );
    close(sandbox).await;
}

/// What a container engine gives its containers: a bridge with a veth pair into each one's network
/// namespace, whose traffic between them iptables sees, as Docker's `--icc=false` drops it, and the
/// message queues it mounts at a container's `/dev/mqueue`.
async fn a_sandbox_bridges_a_network_namespace_as_a_container_engine_does(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let network = "apk add --no-cache -q iproute2 iptables >/dev/null || exit 9
        ip link add docker0 type bridge && ip addr add 172.17.0.1/16 dev docker0 || exit 1
        ip link set docker0 up || exit 2
        for n in 2 3; do
            ip netns add box$n && ip link add veth$n type veth peer name eth0 netns box$n || exit 3
            ip link set veth$n master docker0 up && ip -n box$n link set eth0 up || exit 4
            ip -n box$n addr add 172.17.0.$n/16 dev eth0 || exit 5
        done
        sysctl -qw net.bridge.bridge-nf-call-iptables=1 || exit 6
        ip netns exec box2 ping -qc 1 -W 10 172.17.0.3 >/dev/null || exit 7
        iptables -A FORWARD -i docker0 -o docker0 -j DROP || exit 8
        ip netns exec box2 ping -qc 1 -W 1 172.17.0.3 >/dev/null && exit 10
        mkdir /tmp/mqueue && mount -t mqueue mqueue /tmp/mqueue || exit 11";
    let ran = run(&sandbox, &["sh", "-c", network], None).await.unwrap();
    assert_eq!(ran, (vec![], 0));
    close(sandbox).await;
}

async fn a_sandbox_of_an_image_on_glibc_runs_its_programs_under_its_config(home: Home) {
    let mut args = SandboxCreateArgs::new(DEBIAN);
    args.memory_mib = Some(1024);
    let sandbox = home.sandbox(&args, None).await;
    // The image's PATH, the HOME and directory it leaves to us, and its own bash, on glibc.
    let ask = "echo $PATH; echo $HOME; pwd; ldd /bin/bash | grep -c libc.so.6";
    let (lines, code) = run(&sandbox, &["bash", "-c", ask], None).await.unwrap();
    let path = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    assert_eq!(
        (lines, code),
        (vec![path.into(), "/root".into(), "/".into(), "1".into()], 0)
    );
    close(sandbox).await;
}

/// [`small`], of [`ALPINE`] stored again with `dir` as its config's working directory and its
/// layers as they are.
fn small_working_in(home: &Home, dir: &str) -> SandboxCreateArgs {
    let alpine: Reference = ALPINE.parse().unwrap();
    let alpine = home.images.get_tag(&alpine).unwrap().unwrap();
    let (mut image, layers) = home.images.get_image(&alpine).unwrap().unwrap();
    let mut config = image.config().clone().unwrap_or_default();
    config.set_working_dir(Some(dir.into()));
    image.set_config(Some(config));
    let image = home.images.insert_image(&image, &layers).unwrap();

    let mut args = small();
    args.image = ImageName::Digest {
        digest: image.to_string(),
    };
    args
}

/// A sandbox of an image whose config names a working directory none of its layers has stands
/// there, in a directory made as its machine boots.
async fn a_sandbox_stands_in_its_image_s_working_directory_where_no_layer_has_it(home: Home) {
    let sandbox = home
        .sandbox(&small_working_in(&home, "/made/here"), None)
        .await;
    let ask = "pwd; stat -c %a . ..";
    let (lines, code) = run(&sandbox, &["sh", "-c", ask], None).await.unwrap();
    assert_eq!(
        (lines, code),
        (vec!["/made/here".into(), "755".into(), "755".into()], 0)
    );
    close(sandbox).await;
}

/// A sandbox whose job left a file where its working directory was boots again standing in the
/// root, and its guest's kernel log says why.
async fn a_sandbox_whose_working_directory_cannot_be_made_stands_in_the_root(home: Home) {
    let sandbox = home
        .sandbox(
            &small_working_in(&home, "/w"),
            Some(Duration::from_millis(500)),
        )
        .await;
    let replace = ["sh", "-c", "cd / && rm -rf /w && touch /w"];
    assert_eq!(run(&sandbox, &replace, None).await.unwrap().1, 0);
    until("parked", || sandbox.up_since().is_none()).await;
    let ask = "pwd; dmesg | grep -o 'virtx-uvm-guest: .*'";
    let (lines, code) = run(&sandbox, &["sh", "-c", ask], None).await.unwrap();
    let why = "virtx-uvm-guest: standing in /w: File exists (os error 17); in / instead";
    assert_eq!((lines, code), (vec!["/".into(), why.into()], 0));
    close(sandbox).await;
}

/// An image's working directory under a volume's mount point is made in the volume, which keeps
/// it; under a read-only mount, where it cannot be made, the sandbox stands in the root.
async fn an_image_s_working_directory_under_a_volume_is_made_in_the_volume(home: Home) {
    let volume = home.volumes.create("data").unwrap();
    let image = small_working_in(&home, "/data/app");
    let mounting = |readonly| SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("data".into()),
            path: "/data".into(),
            readonly,
        }],
        ..image.clone()
    };
    let reader = home.sandbox(&mounting(true), None).await;
    let stood = run(&reader, &["pwd"], None).await.unwrap();
    assert_eq!(stood, (vec!["/".into()], 0));
    close(reader).await;
    assert!(!volume.files().join("app").exists());

    let writer = home.sandbox(&mounting(false), None).await;
    let stood = run(&writer, &["pwd"], None).await.unwrap();
    assert_eq!(stood, (vec!["/data/app".into()], 0));
    close(writer).await;
    assert!(volume.files().join("app").is_dir());
}

/// What a build's `RUN` of `command`, over [`ALPINE`] with `dir` as its config's working
/// directory, wrote a line at a time, how it ended, and how many layers it added.
async fn built_in(
    home: &Home,
    dir: &str,
    command: &str,
) -> (Vec<String>, Result<(), BuildError>, usize) {
    let alpine: Reference = ALPINE.parse().unwrap();
    let alpine = home.images.get_tag(&alpine).unwrap().unwrap();
    let (mut image, mut layers) = home.images.get_image(&alpine).unwrap().unwrap();
    let mut config = image.config().clone().unwrap_or_default();
    config.set_working_dir(Some(dir.into()));
    image.set_config(Some(config));
    let before = layers.len();
    let spec = MachineSpec {
        vcpus: 1,
        ram_mib: 1024,
        gpu: false,
        gpu_memory_mib: None,
        network: false,
        outward: None,
        egress_policy: None,
    };
    let mut said = Vec::new();
    let step = Step::run(command);
    let built = build_step(
        &home.images,
        &mut image,
        &mut layers,
        &step,
        &vm(),
        &spec,
        |line| said.push(line),
    )
    .await;
    (said, built, layers.len() - before)
}

/// A build's `RUN` stands in its image's working directory -- made where no layer has it, and
/// under the root where the config names a relative one -- and fails, adding no layer, where
/// that directory cannot be made.
async fn a_build_s_run_stands_in_its_image_s_working_directory_or_fails(home: Home) {
    for (dir, stood) in [("/made/here", "/made/here"), ("under/root", "/under/root")] {
        let (said, built, added) = built_in(&home, dir, "pwd").await;
        built.unwrap();
        assert_eq!((said, added), (vec![stood.into()], 1), "{dir}");
    }

    let (said, built, added) = built_in(&home, "/etc/passwd/sub", "pwd; touch made-here").await;
    assert!(matches!(built, Err(BuildError::Failed { .. })), "{built:?}");
    let why = "sh: cd: line 0: can't cd to /etc/passwd/sub: Not a directory";
    assert_eq!((said, added), (vec![why.into()], 0));
}

async fn a_sandbox_s_machine_has_the_cpus_and_memory_asked_for(home: Home) {
    for (vcpus, mib) in [(1, 512), (2, 1536)] {
        let sandbox = home
            .sandbox(&small().vcpus(vcpus).memory_mib(mib), None)
            .await;
        let ask = [
            "sh",
            "-c",
            "nproc; awk '/MemTotal/ {print $2}' /proc/meminfo",
        ];
        let (lines, code) = run(&sandbox, &ask, None).await.unwrap();
        assert_eq!((lines.len(), code), (2, 0), "{lines:?}");
        assert_eq!(lines[0], vcpus.to_string());
        let kib: u64 = lines[1].parse().unwrap();
        // Less what the kernel keeps for itself; on x86_64 a little more, as libkrun gives the
        // machine the memory below where its kernel loads besides what is asked.
        let asked = u64::from(mib) << 10;
        assert!(
            kib > asked * 8 / 10 && kib < asked * 11 / 10,
            "{kib} KiB for {mib} MiB"
        );
        close(sandbox).await;
    }
}

/// A second machine of a shape is restored from the snapshot the first took as its agent waited,
/// beside the sandboxes' disks, on x86_64 Linux; and comes up its own: its randomness not the
/// first's, and its clock the host's rather than the snapshot's.
async fn a_machine_is_restored_from_the_snapshot_its_shape_s_first_took(home: Home) {
    let script = [
        "sh",
        "-c",
        "head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n'; echo; date +%s",
    ];
    let first = home.sandbox(&small(), None).await;
    let (a, code) = run(&first, &script, None).await.unwrap();
    assert_eq!(code, 0, "{a:?}");
    let second = home.sandbox(&small(), None).await;
    let (b, code) = run(&second, &script, None).await.unwrap();
    assert_eq!(code, 0, "{b:?}");

    assert_ne!(a[0], b[0], "each machine's randomness its own");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let guest: i64 = b[1].parse().unwrap();
    assert!(
        (guest - now).abs() <= 5,
        "the guest's clock {guest}, the host's {now}"
    );
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        let taken = walkdir(&home.root).into_iter().any(|path| {
            path.ends_with("state")
                && path
                    .ancestors()
                    .nth(3)
                    .is_some_and(|p| p.ends_with("snapshots"))
        });
        assert!(taken, "a snapshot under {:?}", home.root);
    }
    close(first).await;
    close(second).await;
}

/// The one entry of `dir`.
fn only_entry(dir: &std::path::Path) -> PathBuf {
    let entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    entries.into_iter().next().unwrap()
}

/// A snapshot taken removes, beside it, those no machine here can be restored from and none has
/// been for an hour -- another binary's or host's, one whose root image is gone -- and keeps one
/// whose image is there, or one restored from within the hour.
async fn a_snapshot_taken_removes_those_no_machine_here_can_restore(home: Home) {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return;
    }
    let first = home.sandbox(&small(), None).await;
    let snapshots = home.root.join("snapshots");
    let ours = only_entry(&snapshots);
    let image = PathBuf::from(
        String::from_utf8(std::fs::read(only_entry(&ours).join("rootfs")).unwrap()).unwrap(),
    );
    assert!(image.exists(), "{image:?}");
    let gone = home.root.join("gone.vmdk");
    let now = std::time::SystemTime::now();
    let old = now - Duration::from_secs(2 * 60 * 60);
    let plant = |dir: PathBuf, rootfs: &std::path::Path, at| {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state"), "").unwrap();
        std::fs::write(dir.join("rootfs"), rootfs.to_str().unwrap()).unwrap();
        std::fs::File::open(&dir).unwrap().set_modified(at).unwrap();
        dir
    };
    let image_gone = plant(ours.join("0000000000000001"), &gone, old);
    let image_there = plant(ours.join("0000000000000002"), &image, old);
    let image_gone_lately = plant(ours.join("0000000000000003"), &gone, now);
    let other_host = plant(snapshots.join("0000000000000004").join("1"), &image, old);
    let other_lately = plant(snapshots.join("0000000000000005").join("1"), &image, now);

    // Another shape, whose snapshot is taken.
    let second = home.sandbox(&small().memory_mib(2048), None).await;
    let (lines, code) = run(&second, &["true"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");

    assert!(!image_gone.exists());
    assert!(image_there.exists());
    assert!(image_gone_lately.exists());
    assert!(!other_host.parent().unwrap().exists());
    assert!(other_lately.exists());
    close(first).await;
    close(second).await;
}

/// A shape whose restores end before their agent is ready -- three, with none ready since --
/// boots without its snapshot from then on, and takes none; a restore that comes up forgets
/// those lost before it.
async fn a_shape_whose_restores_do_not_come_up_boots_without_its_snapshot(home: Home) {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return;
    }
    let first = home.sandbox(&small(), None).await;
    let taken = only_entry(&only_entry(&home.root.join("snapshots")));
    // Processes no longer running: no pid reaches this high.
    let lost = |n: i32| {
        std::fs::File::create(taken.join(format!("restoring-{}", i32::MAX - n))).unwrap();
    };
    let restoring = || {
        std::fs::read_dir(&taken)
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_str().unwrap().starts_with("restoring-")
            })
            .count()
    };

    lost(1);
    lost(2);
    let second = home.sandbox(&small(), None).await;
    assert_eq!(restoring(), 0);
    assert!(taken.join("state").exists());

    lost(3);
    lost(4);
    lost(5);
    let third = home.sandbox(&small(), None).await;
    let (lines, code) = run(&third, &["true"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    assert!(taken.join("broken").exists());
    assert!(!taken.join("state").exists());
    let fourth = home.sandbox(&small(), None).await;
    let (lines, code) = run(&fourth, &["true"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    assert!(!taken.join("state").exists());
    for sandbox in [first, second, third, fourth] {
        close(sandbox).await;
    }
}

/// An image of the same layers as another but an environment of its own comes up with its own,
/// though the other's machine took the snapshot of their shape first.
async fn an_image_s_environment_is_its_own_though_another_has_its_layers(home: Home) {
    let alpine = home
        .images
        .get_tag(&ALPINE.parse().unwrap())
        .unwrap()
        .unwrap();
    let (mut config, layers) = home.images.get_image(&alpine).unwrap().unwrap();
    let mut inner = config.config().clone().unwrap_or_default();
    let mut env = inner.env().clone().unwrap_or_default();
    env.push("VIRTX_TEST_ENV=own".to_owned());
    inner.set_env(Some(env));
    config.set_config(Some(inner));
    let image = home.images.insert_image(&config, &layers).unwrap();
    let reference = "localhost/virtx-test/environment:1";
    home.images
        .insert_tag(&reference.parse().unwrap(), &image)
        .unwrap();
    let echo = ["sh", "-c", "echo \"[$VIRTX_TEST_ENV]\""];

    let plain = home.sandbox(&small(), None).await;
    let (a, code) = run(&plain, &echo, None).await.unwrap();
    assert_eq!(code, 0, "{a:?}");
    let mut args = SandboxCreateArgs::new(reference);
    args.memory_mib = small().memory_mib;
    let own = home.sandbox(&args, None).await;
    let (b, code) = run(&own, &echo, None).await.unwrap();
    assert_eq!(code, 0, "{b:?}");
    assert_eq!((a, b), (vec!["[]".to_owned()], vec!["[own]".to_owned()]));
    close(plain).await;
    close(own).await;
}

/// A pushed tar layer must land above the base when the sandbox boots.
async fn a_sandbox_reads_a_pushed_tar_layer_above_its_base(home: Home) {
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};

    let server = virtx_uvm::RegistryServer::new(home.images.clone(), "/images").unwrap();
    let alpine = home
        .images
        .get_tag(&ALPINE.parse().unwrap())
        .unwrap()
        .unwrap();
    let (manifest, config) = home.images.get_image_manifest(&alpine).unwrap().unwrap();
    let mut manifest: Value = serde_json::from_slice(&manifest).unwrap();
    let mut config: Value = serde_json::from_slice(&config).unwrap();
    let upload = async |bytes: Vec<u8>, media: &str| {
        let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
        let size = bytes.len();
        let request = Request::post(format!(
            "/images/v2/imported/blobs/uploads/?digest={digest}"
        ))
        .body(Body::from(bytes))
        .unwrap();
        assert_eq!(server.handle(request).await.status(), 201);
        json!({"mediaType":media,"digest":digest,"size":size})
    };
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(6);
    tar.append_data(&mut header, "etc/alpine-release", &b"pushed"[..])
        .unwrap();
    let layer = upload(
        tar.into_inner().unwrap(),
        "application/vnd.oci.image.layer.v1.tar",
    )
    .await;
    config["rootfs"]["diff_ids"]
        .as_array_mut()
        .unwrap()
        .push(layer["digest"].clone());
    manifest["layers"].as_array_mut().unwrap().push(layer);
    manifest["config"] = upload(
        serde_json::to_vec(&config).unwrap(),
        "application/vnd.oci.image.config.v1+json",
    )
    .await;
    let request = Request::put("/images/v2/imported/manifests/latest")
        .body(Body::from(serde_json::to_vec(&manifest).unwrap()))
        .unwrap();
    assert_eq!(server.handle(request).await.status(), 201);
    let sandbox = home
        .sandbox(&SandboxCreateArgs::new("imported:latest"), None)
        .await;
    let (lines, code) = run(&sandbox, &["cat", "/etc/alpine-release"], None)
        .await
        .unwrap();
    assert_eq!(code, 0);
    assert_eq!(lines, ["pushed"]);
    close(sandbox).await;
}

/// A build's machine takes no snapshot: its root image is the step's own, and its disk is in
/// the temp directory, no home's.
async fn a_build_s_machine_takes_no_snapshot(home: Home) {
    let alpine = home
        .images
        .get_tag(&ALPINE.parse().unwrap())
        .unwrap()
        .unwrap();
    let (mut image, mut layers) = home.images.get_image(&alpine).unwrap().unwrap();
    let spec = MachineSpec {
        vcpus: 1,
        ram_mib: 512,
        gpu: false,
        gpu_memory_mib: None,
        network: false,
        outward: None,
        egress_policy: None,
    };
    let started = std::time::SystemTime::now();
    let step = virtx_core::Step::Run("echo built > /built".into());
    virtx_uvm::build_step(
        &home.images,
        &mut image,
        &mut layers,
        &step,
        &vm(),
        &spec,
        |_| {},
    )
    .await
    .unwrap();
    // Where a snapshot taken beside its disk would be.
    let snapshots = env::temp_dir().join("snapshots");
    let taken: Vec<_> = std::fs::read_dir(&snapshots)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|host| {
            std::fs::read_dir(host.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .filter(|shape| {
            shape
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at >= started)
        })
        .map(|shape| shape.path())
        .collect();
    assert_eq!(taken, Vec::<PathBuf>::new());
}

/// A machine has the host's clock: the first of its shape, which takes the snapshot as its agent
/// waits, and one restored from that snapshot a second later.
async fn a_machine_has_the_host_s_clock(home: Home) {
    let mut args = SandboxCreateArgs::new(DEBIAN);
    args.memory_mib = Some(1024);
    let first = home.sandbox(&args, None).await;
    // The snapshot older than the bound below by the time the second is restored from it.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let second = home.sandbox(&args, None).await;
    for sandbox in [&first, &second] {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let (lines, code) = run(sandbox, &["date", "+%s.%N"], None).await.unwrap();
        assert_eq!(code, 0, "{lines:?}");
        let guest: f64 = lines[0].parse().unwrap();
        assert!(
            guest >= before - 0.25,
            "the guest's clock {guest:.3} is {:.3} s behind the host's",
            before - guest
        );
    }
    close(first).await;
    close(second).await;
}

/// A restore that fails to build boots its machine in full instead, and leaves its shape's
/// snapshot to the next machine of it.
async fn a_restore_that_fails_boots_in_full_and_leaves_the_snapshot_to_the_next(home: Home) {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return;
    }
    let first = home.sandbox(&small(), None).await;
    let taken = only_entry(&only_entry(&home.root.join("snapshots")));
    let state = std::fs::read(taken.join("state")).unwrap();
    std::fs::write(taken.join("state"), b"no state").unwrap();
    let failed = home.sandbox(&small(), None).await;
    let (lines, code) = run(&failed, &["true"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    std::fs::write(taken.join("state"), &state).unwrap();

    let second = home.sandbox(&small(), None).await;
    let (lines, code) = run(&second, &["true"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    assert!(!taken.join("broken").exists());
    assert!(taken.join("memory").exists());
    close(first).await;
    close(failed).await;
    close(second).await;
}

/// A sandbox that reaches ports on local and nothing else has a network device a sandbox with
/// no network has not: each comes up beside the other, whichever is first, restored from a
/// snapshot of its own shape.
async fn a_sandbox_with_ports_on_local_alone_comes_up_beside_one_with_no_network(home: Home) {
    let none = SandboxCreateArgs {
        network: false,
        ..small()
    };
    let local = SandboxCreateArgs {
        network: false,
        ports: vec![PortSpec::new(9222).on(PortSide::Local)],
        ..small()
    };
    let mut made = Vec::new();
    for args in [&none, &local, &none, &local] {
        let sandbox = home.sandbox(args, None).await;
        let (lines, code) = run(&sandbox, &["true"], None).await.unwrap();
        assert_eq!(code, 0, "{lines:?}");
        made.push(sandbox);
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        let shapes: Vec<_> = std::fs::read_dir(only_entry(&home.root.join("snapshots")))
            .unwrap()
            .map(|shape| shape.unwrap().path())
            .collect();
        assert_eq!(shapes.len(), 2, "{shapes:?}");
        for shape in shapes {
            let names: Vec<_> = std::fs::read_dir(&shape)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert!(names.contains(&"state".to_owned()), "{names:?}");
            assert!(
                !names.iter().any(|name| name.starts_with("restoring-")),
                "a restore was lost: {names:?}"
            );
        }
    }
    for sandbox in made {
        close(sandbox).await;
    }
}

/// A shape's snapshot is taken by one machine at a time: one whose taker runs on boots without
/// taking it, and one whose taker has ended takes it.
async fn a_shape_s_snapshot_is_taken_by_one_machine_at_a_time(home: Home) {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return;
    }
    let first = home.sandbox(&small(), None).await;
    let taken = only_entry(&only_entry(&home.root.join("snapshots")));
    std::fs::remove_dir_all(&taken).unwrap();
    let claim = taken.with_extension("taking");
    std::fs::create_dir(&claim).unwrap();
    std::fs::write(claim.join("taken-by"), std::process::id().to_string()).unwrap();

    let second = home.sandbox(&small(), None).await;
    assert!(!taken.join("state").exists());
    assert!(claim.exists());

    // No pid reaches this high.
    std::fs::write(claim.join("taken-by"), (i32::MAX - 1).to_string()).unwrap();
    let third = home.sandbox(&small(), None).await;
    assert!(taken.join("state").exists());
    assert!(!claim.exists());
    close(first).await;
    close(second).await;
    close(third).await;
}

/// A guest kernel replaced beside the binary is a host of its own: its machines take a snapshot
/// of their own, and none is restored from the one the kernel before took.
async fn a_guest_kernel_replaced_takes_a_snapshot_of_its_own(home: Home) {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return;
    }
    let first = home.sandbox(&small(), None).await;
    let kernel = env::current_exe().unwrap().with_file_name("libkrunfw.so.6");
    let was = std::fs::metadata(&kernel).unwrap().modified().unwrap();
    let file = std::fs::File::options().write(true).open(&kernel).unwrap();
    file.set_modified(was + Duration::from_secs(1)).unwrap();
    let second = home.sandbox(&small(), None).await;
    file.set_modified(was).unwrap();
    let (lines, code) = run(&second, &["true"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    let hosts = std::fs::read_dir(home.root.join("snapshots"))
        .unwrap()
        .count();
    assert_eq!(hosts, 2);
    close(first).await;
    close(second).await;
}

/// A restore under way in a process this one may not signal -- another user's -- is not lost.
async fn a_restore_in_another_user_s_process_is_not_lost(home: Home) {
    // Root may signal any process.
    #[cfg(unix)]
    // SAFETY: only reads the process's user.
    let root = unsafe { libc::geteuid() } == 0;
    #[cfg(not(unix))]
    let root = false;
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) || root {
        return;
    }
    let first = home.sandbox(&small(), None).await;
    let taken = only_entry(&only_entry(&home.root.join("snapshots")));
    // Root's processes, which run on.
    let roots: Vec<String> = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let status = std::fs::read_to_string(entry.path().join("status")).ok()?;
            status
                .lines()
                .any(|line| line.starts_with("Uid:\t0\t"))
                .then(|| pid.to_string())
        })
        .take(3)
        .collect();
    assert_eq!(roots.len(), 3, "{roots:?}");
    for pid in &roots {
        std::fs::File::create(taken.join(format!("restoring-{pid}"))).unwrap();
    }

    let second = home.sandbox(&small(), None).await;
    let (lines, code) = run(&second, &["true"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    assert!(!taken.join("broken").exists());
    assert!(taken.join("state").exists());
    close(first).await;
    close(second).await;
}

/// Every file under `dir`, at any depth.
fn walkdir(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walkdir(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// What a sandbox syncs to its disk is flushed there: its disk mounted with barriers.
async fn a_sandbox_s_sync_flushes_its_disk(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let flushes = "awk '{print $16}' /sys/block/vdb/stat";
    let script = format!("{flushes}; echo kept > /root/kept; sync; {flushes}");
    let (lines, code) = run(&sandbox, &["sh", "-c", &script], None).await.unwrap();
    assert_eq!((lines.len(), code), (2, 0), "{lines:?}");
    let (before, after): (u64, u64) = (lines[0].parse().unwrap(), lines[1].parse().unwrap());
    assert!(after > before, "{lines:?}");
    close(sandbox).await;
}

/// A machine has its own lock. On a restart even a parked disk can have a machine
/// still shutting down over it, and waits for that machine before it boots.
async fn a_machine_holds_its_own_lock_on_the_sandbox_disk(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let path = home
        .root
        .join("sandbox")
        .join(format!("{}.ext4.vm", sandbox.id()));
    let file = std::fs::File::open(&path).unwrap();
    assert!(matches!(
        file.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    sandbox.park().await.unwrap();
    file.try_lock().unwrap();
    let waking = sandbox.machine();
    tokio::pin!(waking);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut waking)
            .await
            .is_err()
    );
    file.unlock().unwrap();
    drop(file);
    drop(waking.await.unwrap());
    close(Arc::clone(&sandbox)).await;
    assert!(!path.exists());
}

/// A sandbox's disk is mounted once as its guest starts, never remounted.
async fn a_sandbox_s_disk_is_mounted_once(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let (lines, code) = run(&sandbox, &["dmesg"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("EXT4-fs (vdb): mounted")),
        "{lines:?}"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("EXT4-fs (vdb): re-mounted")),
        "{lines:?}"
    );
    close(sandbox).await;
}

async fn a_guest_whose_memory_reaches_past_4_gib_sets_aside_no_bounce_buffer(home: Home) {
    let sandbox = home.sandbox(&small().memory_mib(4096), None).await;
    let (lines, code) = run(&sandbox, &["dmesg"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    assert!(
        lines.iter().any(|line| line.contains("Linux version")),
        "{lines:?}"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("software IO TLB: mapped")),
        "{lines:?}"
    );
    close(sandbox).await;
}

#[cfg(target_arch = "aarch64")]
async fn a_guest_s_kernel_boots_seeded(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let (lines, code) = run(&sandbox, &["dmesg"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:?}");
    // Seeded by the device tree, before the kernel's clock starts.
    assert!(
        lines
            .iter()
            .any(|line| line.contains("0.000000] random: crng init done")),
        "{lines:?}"
    );
    close(sandbox).await;
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn an_idle_vcpu_polls_for_25_us_and_leaves_the_host_s_polling_on(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let ask = "cat /sys/devices/system/cpu/cpuidle/current_driver \
        /sys/module/haltpoll/parameters/guest_halt_poll_ns; \
        dmesg | grep -o 'host does not support poll control'";
    let (lines, _) = run(&sandbox, &["sh", "-c", ask], None).await.unwrap();
    assert_eq!(
        lines,
        ["haltpoll", "25000", "host does not support poll control"]
    );
    close(sandbox).await;
}

/// A thousand waits of a millisecond, far less than a tick is long: few of them stop it.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn an_idle_vcpu_keeps_the_tick_through_a_short_wait(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let wait = "stopped() { awk '/\\.idle_sleeps/ { n += $3 } END { print n }' /proc/timer_list; }
        mkfifo /tmp/silent && exec 3<>/tmp/silent
        before=$(stopped)
        for i in $(seq 1000); do read -t 0.001 -u 3 line; done
        echo $(($(stopped) - before))";
    let (lines, _) = run(&sandbox, &["sh", "-c", wait], None).await.unwrap();
    let stopped: u32 = lines.concat().parse().unwrap();
    assert!(stopped < 600, "{stopped}");
    close(sandbox).await;
}

/// An i386 ELF that is `exit(42)` through `int 0x80` and nothing else: a 32-bit program that
/// needs no libc of an image's.
#[cfg(target_arch = "x86_64")]
const EXIT_42_I386: [u8; 96] = [
    0x7f, 0x45, 0x4c, 0x46, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x02, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x54, 0x80, 0x04, 0x08, 0x34, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x00, 0x20, 0x00, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x04, 0x08,
    0x00, 0x80, 0x04, 0x08, 0x60, 0x00, 0x00, 0x00, 0x60, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00,
    0x00, 0x10, 0x00, 0x00, 0xb8, 0x01, 0x00, 0x00, 0x00, 0xbb, 0x2a, 0x00, 0x00, 0x00, 0xcd, 0x80,
];

/// A 32-bit program runs in an x86_64 guest, as the 32-bit half of Steam and of Wine does: the
/// guest kernel takes i386 ELF.
#[cfg(target_arch = "x86_64")]
async fn a_32_bit_program_runs_in_an_x86_64_guest(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let octal: String = EXIT_42_I386.iter().map(|b| format!("\\{b:03o}")).collect();
    let script =
        format!("printf '{octal}' > /root/exit42 && chmod +x /root/exit42 && exec /root/exit42");
    let (lines, code) = run(&sandbox, &["sh", "-c", &script], None).await.unwrap();
    assert_eq!(code, 42, "{lines:?}");
    close(sandbox).await;
}

async fn a_signal_ends_a_job_with_every_process_it_started(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    // The signal reaches the child it left in the background too, which would run on otherwise.
    let cmd = ["sh", "-c", "sleep 60 & echo started; sleep 60"]
        .map(String::from)
        .to_vec();
    let job = sandbox.exec(SandboxExecArgs::new(cmd)).await.unwrap();
    // Once it has started its child.
    let mut events = std::pin::pin!(Arc::clone(job.log()).events(&HeaderMap::new()));
    let first = events.next().await.unwrap().unwrap();
    assert_eq!(entry(&first), SandboxJobEntry::Stdout("started".into()));
    let term = virtx_uvm::signal_number("SIGTERM").unwrap();
    sandbox.signal(&job.get().id, term).unwrap();
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(_)) = events.next().await {}
    });
    read.await.expect("a signal ends it");
    assert_eq!(job.get().code, Some(128 + term));
    let left = ["sh", "-c", "ps | grep -c '[s]leep 60'"];
    assert_eq!(run(&sandbox, &left, None).await.unwrap().0, ["0"]);
    close(sandbox).await;
}

async fn a_job_given_no_input_reads_its_end(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let read = tokio::time::timeout(Duration::from_secs(10), run(&sandbox, &["cat"], None));
    assert_eq!(read.await.expect("cat read an end").unwrap(), (vec![], 0));
    close(sandbox).await;
}

async fn sandboxes_made_at_once_each_run_their_own(home: Home) {
    let args = small();
    let made = join_all((0..3).map(|_| home.sandbox(&args, None))).await;
    // Each writes and reads at once with the others, and finds what it wrote alone.
    let writes: Vec<_> = (0..made.len())
        .map(|i| format!("echo {i} > /root/mine"))
        .collect();
    let wrote = join_all(
        made.iter()
            .zip(&writes)
            .map(async |(sandbox, write)| run(sandbox, &["sh", "-c", write], None).await),
    )
    .await;
    for wrote in wrote {
        assert_eq!(wrote.unwrap().1, 0);
    }
    let read = join_all(
        made.iter()
            .map(|sandbox| run(sandbox, &["cat", "/root/mine"], None)),
    )
    .await;
    for (i, read) in read.into_iter().enumerate() {
        assert_eq!(read.unwrap(), (vec![i.to_string()], 0));
    }
    join_all(made.into_iter().map(close)).await;
}

async fn a_sandbox_closed_twice_at_once_ends_once(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let cmd = ["sleep", "30"].map(String::from).to_vec();
    let job = sandbox.exec(SandboxExecArgs::new(cmd)).await.unwrap();
    // Both callers must see cleanup complete as soon as their own close returns.
    let closing = async || {
        close(Arc::clone(&sandbox)).await;
        assert_eq!(sandbox.answer().state, SandboxState::Exited);
        assert!(!job.get().running);
        assert!(sandbox.jobs().is_empty());
        let left = std::fs::read_dir(home.root.join("sandbox"))
            .unwrap()
            .count();
        assert_eq!(left, 0);
    };
    tokio::join!(closing(), closing());
    let after = run(&sandbox, &["true"], None).await;
    assert!(matches!(after, Err(SandboxError::Ended)), "{after:?}");
}

/// A machine whose volume does not open does not start, and says why to a caller elsewhere
/// without the volume's path, which its whole account names.
async fn a_machine_that_did_not_start_tells_why_without_this_host_s_paths(home: Home) {
    let volume = home.volumes.create("broken").unwrap();
    std::fs::write(volume.path().join("mounts.json"), "not a table").unwrap();
    let config = MachineConfig {
        rootfs: home.root.join("rootfs.vmdk"),
        config: Default::default(),
        upper: home.root.join("upper.ext4"),
        spec: MachineSpec {
            vcpus: 1,
            ram_mib: 512,
            gpu: false,
            gpu_memory_mib: None,
            network: false,
            outward: None,
            egress_policy: None,
        },
        volumes: vec![MachineVolume {
            path: Some(volume.path().to_path_buf()),
            at: "/data".into(),
            read_only: false,
        }],
        legacy_mount_paths: false,
        abin: None,
        ports: Vec::new(),
        client_ports: None,
        sandbox_disk: None,
        snapshots: None,
        samples: None,
    };
    let started = tokio::task::spawn_blocking(move || Machine::start(config, &vm()))
        .await
        .unwrap();
    let (account, told) = match started {
        Err(MachineError::DidNotStart { account, told }) => (account, told),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("a machine whose volume does not open started"),
    };
    let path = volume.path().display().to_string();
    assert!(account.contains(&path), "{account}");
    assert!(!told.contains(&path), "{told}");
    assert!(
        told.ends_with("\nthe server's files: other error"),
        "{told}"
    );
}

async fn a_sandbox_sees_a_file_replaced_through_the_volume_it_mounts(home: Home) {
    home.volumes.create("data").unwrap();
    let args = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("data".into()),
            path: "/data".into(),
            readonly: false,
        }],
        ..small()
    };
    let sandbox = home.sandbox(&args, None).await;
    let files = Files::new(home.volumes.clone());
    let put = async |body: &'static str| {
        let request = Request::put("/volumes/data/files/f")
            .body(Body::from(body))
            .unwrap();
        files.volume("data", request).await.status()
    };
    assert_eq!(put("first").await, StatusCode::CREATED);
    let read = ["cat", "/data/f"];
    assert_eq!(
        run(&sandbox, &read, None).await.unwrap(),
        (vec!["first".into()], 0)
    );
    assert_eq!(put("other").await, StatusCode::NO_CONTENT);
    assert_eq!(
        run(&sandbox, &read, None).await.unwrap(),
        (vec!["other".into()], 0)
    );
    close(sandbox).await;
}

async fn a_volume_two_sandboxes_mount_is_shared_and_held_until_both_go(home: Home) {
    home.volumes.create("data").unwrap();
    let mounting = |readonly| SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("data".into()),
            path: "/data".into(),
            readonly,
        }],
        ..small()
    };
    let (writing, reading) = (mounting(false), mounting(true));
    let (writer, reader) = tokio::join!(home.sandbox(&writing, None), home.sandbox(&reading, None));
    let write = ["sh", "-c", "echo kept > /data/kept"];
    assert_eq!(run(&writer, &write, None).await.unwrap().1, 0);
    let read = run(&reader, &["cat", "/data/kept"], None).await;
    assert_eq!(read.unwrap(), (vec!["kept".into()], 0));
    let denied = run(&reader, &["sh", "-c", "echo no > /data/no"], None).await;
    assert_ne!(denied.unwrap().1, 0);

    let in_use = || matches!(home.volumes.remove("data"), Err(VolumeError::InUse(_)));
    assert!(in_use());
    close(writer).await;
    // The other mounts it still.
    assert!(in_use());
    close(reader).await;
    home.volumes.remove("data").unwrap();
}

/// A sandbox's requests to a volume are done by the vCPU that asks, with no interrupt to say so,
/// but for one that may take as long as a file is large, such as an `fsync`: its vCPU would run
/// nothing else until it was done.
async fn a_volume_s_requests_are_done_by_the_vcpu_that_asks_but_the_long_ones(home: Home) {
    home.volumes.create("here").unwrap();
    let args = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("here".into()),
            path: "/here".into(),
            readonly: false,
        }],
        ..small()
    };
    let sandbox = home.sandbox(&args, None).await;
    let count = "shares=\" $(cd /sys/bus/virtio/drivers/virtiofs && echo virtio*) \"
        interrupts() {
            awk -v shares=\"$shares\" 'index(shares, \" \" $NF \" \") { for (i = 2; i < NF; i++) if ($i ~ /^[0-9]+$/) n += $i }
                END { print n + 0 }' /proc/interrupts
        }
        before=$(interrupts)
        dd if=/dev/zero of=/here/small bs=1k count=1000 2>/dev/null
        written=$(interrupts)
        for i in $(seq 100); do echo $i >> /here/synced; fsync /here/synced; done
        synced=$(interrupts)
        [ $((written - before)) -lt 100 ] && echo written
        [ $((synced - written)) -ge 100 ] && echo synced";
    let (lines, _) = run(&sandbox, &["sh", "-c", count], None).await.unwrap();
    assert_eq!(lines, ["written", "synced"]);
    close(sandbox).await;
}

/// A volume's file that a write through `>` empties keeps its owner and mode: the guest's
/// kernel opens a file it has looked up with `O_TRUNC` for that write, rather than creating
/// it. A writer without CAP_FSETID, as `nobody` is and root is not, also clears its setuid
/// bit. A second sandbox mounting the volume reads the files so too.
async fn a_volume_s_file_emptied_by_a_write_keeps_its_owner_and_mode(home: Home) {
    home.volumes.create("data").unwrap();
    let args = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("data".to_owned()),
            path: "/data".to_owned(),
            readonly: false,
        }],
        ..small()
    };
    let writer = home.sandbox(&args, None).await;
    let write = "echo 'old contents' > /data/root && echo 'old contents' > /data/nobody \
        && chown 1000:1000 /data/root /data/nobody \
        && chmod 4755 /data/root && chmod 4777 /data/nobody \
        && echo new > /data/root && su -s /bin/sh nobody -c 'echo new > /data/nobody'";
    assert_eq!(run(&writer, &["sh", "-c", write], None).await.unwrap().1, 0);
    let stat = ["stat", "-c", "%u:%g %a %s", "/data/root", "/data/nobody"];
    let kept = (
        vec!["1000:1000 4755 4".to_owned(), "1000:1000 777 4".to_owned()],
        0,
    );
    assert_eq!(run(&writer, &stat, None).await.unwrap(), kept);
    close(writer).await;
    let reader = home.sandbox(&args, None).await;
    assert_eq!(run(&reader, &stat, None).await.unwrap(), kept);
    close(reader).await;
}

/// A volume an earlier virtx made on Windows, whose files' owners, modes and xattrs are in streams
/// of theirs, is mounted with them, by two machines at once, and keeps what the guest changes.
#[cfg(windows)]
async fn a_volume_whose_attributes_are_in_streams_is_mounted_with_them(home: Home) {
    let volume = home.volumes.create("data").unwrap();
    let files = volume.files();
    std::fs::create_dir(files.join("dir")).unwrap();
    std::fs::write(files.join("dir/tool"), "#!/bin/sh\necho ran\n").unwrap();
    std::fs::write(files.join("secret"), "secret").unwrap();
    for (stream, value) in [
        ("dir:user.containers.override_stat", "1000:1000:040750"),
        (
            "dir/tool:user.containers.override_stat",
            "1000:1000:0100755",
        ),
        ("dir/tool:user.note", "noted"),
        ("secret:user.containers.override_stat", "0:0:0100600"),
    ] {
        std::fs::write(files.join(stream), value).unwrap();
    }
    let args = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("data".to_owned()),
            path: "/data".to_owned(),
            readonly: false,
        }],
        ..SandboxCreateArgs::new(DEBIAN)
    };
    let (one, other) = tokio::join!(home.sandbox(&args, None), home.sandbox(&args, None));
    // `getxattr(2)`, which the image has no program for.
    let seen = "cd /data && stat -c '%n %u:%g %a' dir dir/tool secret && dir/tool \
        && perl -e '($p, $k, $b) = (\"dir/tool\", \"user.note\", \"\\0\" x 64); \
           $n = syscall(191, $p, $k, $b, 64); \
           print substr($b, 0, $n), \"\\n\"'";
    for sandbox in [&one, &other] {
        let (lines, code) = run(sandbox, &["sh", "-c", seen], None).await.unwrap();
        assert_eq!(
            lines,
            [
                "dir 1000:1000 750",
                "dir/tool 1000:1000 755",
                "secret 0:0 600",
                "ran",
                "noted"
            ]
        );
        assert_eq!(code, 0);
    }
    let change = ["chmod", "640", "/data/secret"];
    assert_eq!(run(&one, &change, None).await.unwrap().1, 0);
    close(one).await;
    close(other).await;
    let after = home.sandbox(&args, None).await;
    let stat = ["stat", "-c", "%a", "/data/secret"];
    let changed = (vec!["640".to_owned()], 0);
    assert_eq!(run(&after, &stat, None).await.unwrap(), changed);
    close(after).await;
}

/// A machine with more virtio-mmio devices than the 16 legacy interrupt lines hold boots, and
/// each answers: five volumes over the seven devices this sandbox has without them, the last
/// two of the twelve on lines past 15.
async fn a_sandbox_mounting_many_volumes_reaches_each(home: Home) {
    let names = ["v1", "v2", "v3", "v4", "v5"];
    for name in names {
        home.volumes.create(name).unwrap();
    }
    let args = SandboxCreateArgs {
        volumes: names
            .iter()
            .map(|name| VolumeMount {
                volume: Some(name.to_string()),
                path: format!("/{name}"),
                readonly: false,
            })
            .collect(),
        ..small()
    };
    let sandbox = home.sandbox(&args, None).await;
    let write = [
        "sh",
        "-c",
        "for v in v1 v2 v3 v4 v5; do echo $v > /$v/name; done",
    ];
    assert_eq!(run(&sandbox, &write, None).await.unwrap().1, 0);
    close(sandbox).await;
    for name in names {
        let written = home.volumes.open(name).unwrap().files().join("name");
        assert_eq!(
            std::fs::read_to_string(written).unwrap(),
            format!("{name}\n")
        );
    }
}

/// What a guest installs to reach venus and ask it what it finds: venus's guest driver, the
/// Vulkan loader, and `vulkaninfo`. The image carries none of it; a guest without it boots
/// and finds no device, which is not what the GPU's tests ask.
const GPU_GUEST: [&str; 3] = ["mesa-vulkan-virtio", "vulkan-loader", "vulkan-tools"];

/// And what it installs to build `tests/gpu/gpu.c` and its shader against them.
const GPU_BUILD: [&str; 4] = [
    "build-base",
    "vulkan-headers",
    "vulkan-loader-dev",
    "glslang",
];

/// What the GPU's tests run on the guest's GPU, and the compute shader it dispatches -- see
/// the file.
const GPU_C: &str = include_str!("gpu/gpu.c");
const TRIPLE_COMP: &str = include_str!("gpu/triple.comp");

/// The host rasterizers venus hands a guest beside a GPU -- see [`is_gpu`].
const SOFTWARE: [&str; 3] = ["llvmpipe", "lavapipe", "SwiftShader"];

/// Whether a device the guest's Vulkan names is the host's GPU through venus.
///
/// venus hands the guest every Vulkan device the host has, the host's software rasterizer
/// among them where one is installed -- a Linux host with Mesa's lavapipe shows the guest
/// `Virtio-GPU Venus (llvmpipe (...))` beside its GPU. So a device counts only if what it
/// stands for is not one of those, and a host whose only Vulkan is software has no GPU here.
fn is_gpu(name: &str) -> bool {
    name.strip_prefix("Virtio-GPU Venus (")
        .is_some_and(|host| !SOFTWARE.iter().any(|sw| host.contains(sw)))
}

/// `packages` installed in `sandbox`, from Alpine's repositories.
async fn apk_add(sandbox: &Arc<Sandbox>, packages: &[&str]) {
    let mut cmd = vec!["apk", "add", "--no-cache", "--quiet"];
    cmd.extend(packages);
    let (lines, code) = run(sandbox, &cmd, None).await.unwrap();
    assert_eq!(code, 0, "{lines:#?}");
}

/// The Vulkan devices `sandbox`'s guest enumerates, by name, as `vulkaninfo --summary` lists
/// them; none where it finds no driver to list them with.
async fn vulkan_devices(sandbox: &Arc<Sandbox>) -> Vec<String> {
    let (lines, _) = run(sandbox, &["vulkaninfo", "--summary"], None)
        .await
        .unwrap();
    let devices = lines
        .iter()
        .filter_map(|line| line.trim().strip_prefix("deviceName"))
        .map(|rest| rest.trim_start_matches([' ', '=']).to_owned())
        .collect();
    eprintln!("the guest's Vulkan devices: {devices:?}");
    devices
}

/// A sandbox with 1 GiB of RAM, as [`small`]'s, a GPU of `memory_mib` (1 GiB for `None`), and
/// the guest half installed. Windows backs the GPU's window with committed memory, as it does
/// RAM, so libkrun's 8 GiB window and 4 GiB of RAM each would not fit a host the suite shares.
async fn gpu_sandbox(home: &Home, memory_mib: Option<u32>, park: Option<Duration>) -> Arc<Sandbox> {
    let mut args = SandboxCreateArgs::new(GPU_IMAGE)
        .gpu(true)
        .gpu_memory_mib(memory_mib.unwrap_or(1024));
    args.memory_mib = Some(1024);
    let sandbox = home.sandbox(&args, park).await;
    apk_add(&sandbox, &GPU_GUEST).await;
    sandbox
}

/// `tests/gpu/gpu.c` built in `sandbox` as `/root/gpu`, and its shader as `/root/triple.spv`.
async fn build_gpu_tool(sandbox: &Arc<Sandbox>) {
    apk_add(sandbox, &GPU_BUILD).await;
    for (path, text) in [("/root/gpu.c", GPU_C), ("/root/triple.comp", TRIPLE_COMP)] {
        let write = format!("cat > {path} <<'VIRTX_EOF'\n{text}VIRTX_EOF\n");
        let (lines, code) = run(sandbox, &["sh", "-c", &write], None).await.unwrap();
        assert_eq!(code, 0, "{lines:#?}");
    }
    let build = [
        "sh",
        "-c",
        "glslangValidator -V /root/triple.comp -o /root/triple.spv \
         && cc -O2 -Wall -o /root/gpu /root/gpu.c -lvulkan",
    ];
    let (lines, code) = run(sandbox, &build, None).await.unwrap();
    assert_eq!(code, 0, "{lines:#?}");
}

/// What `/root/gpu compute` printed: one line, `computed <n> on <device>`.
async fn compute(sandbox: &Arc<Sandbox>) -> String {
    let (lines, code) = run(sandbox, &["/root/gpu", "compute", "/root/triple.spv"], None)
        .await
        .unwrap();
    assert_eq!(code, 0, "{lines:#?}");
    assert_eq!(lines.len(), 1, "{lines:#?}");
    lines.into_iter().next().unwrap()
}

/// A sandbox that asks for a GPU finds the host's, through venus: the guest's Vulkan
/// enumerates `Virtio-GPU Venus (<the host's GPU>)`.
async fn a_gpu_sandbox_finds_the_host_s_gpu_through_venus(home: Home) {
    let sandbox = gpu_sandbox(&home, None, None).await;
    let devices = vulkan_devices(&sandbox).await;
    assert!(
        devices.iter().any(|name| is_gpu(name)),
        "no host GPU among {devices:?}"
    );
    close(sandbox).await;
}

/// A sandbox that does not ask for one gets no GPU, in a build that has them and on a host
/// that has one: the same guest, the same driver, and nothing for it to find.
async fn a_sandbox_that_asks_for_no_gpu_finds_none(home: Home) {
    let mut args = SandboxCreateArgs::new(GPU_IMAGE);
    args.memory_mib = Some(1024);
    let sandbox = home.sandbox(&args, None).await;
    apk_add(&sandbox, &GPU_GUEST).await;
    let devices = vulkan_devices(&sandbox).await;
    assert!(
        !devices.iter().any(|name| name.contains("Venus")),
        "{devices:?}"
    );
    close(sandbox).await;
}

/// The GPU's memory is what the sandbox asked for: venus caps every heap the guest's device
/// reports at the window (`VKR_HEAP_SIZE_MAX`), so a guest sizes itself to what it can map
/// rather than to the host device's whole heap.
async fn a_gpu_sandbox_s_heaps_are_the_memory_it_asked_for(home: Home) {
    const MIB: u32 = 2048;
    let sandbox = gpu_sandbox(&home, Some(MIB), None).await;
    build_gpu_tool(&sandbox).await;
    let (lines, code) = run(&sandbox, &["/root/gpu", "heaps"], None).await.unwrap();
    assert_eq!(code, 0, "{lines:#?}");
    let sizes: Vec<u64> = lines
        .iter()
        .filter_map(|line| line.split_once("size=")?.1.parse().ok())
        .collect();
    eprintln!("the guest's heaps: {sizes:?}");
    let window = u64::from(MIB) << 20;
    assert!(!sizes.is_empty(), "{lines:#?}");
    assert!(sizes.iter().all(|size| *size <= window), "{sizes:?}");
    assert_eq!(sizes.iter().max(), Some(&window), "{sizes:?}");
    close(sandbox).await;
}

/// The guest's GPU does work and hands it back: a compute shader triples-and-adds-one each
/// of a million words in a buffer the guest filled, and the guest reads every one back.
async fn a_gpu_sandbox_runs_a_compute_shader_and_reads_its_answer(home: Home) {
    let sandbox = gpu_sandbox(&home, None, None).await;
    build_gpu_tool(&sandbox).await;
    let done = compute(&sandbox).await;
    assert!(
        done.strip_prefix("computed 1048576 on ")
            .is_some_and(is_gpu),
        "{done}"
    );
    close(sandbox).await;
}

/// What the guest maps of its GPU's memory is mapped through one window the size of that
/// memory: mappings held at once fit until they would pass it, and the one that would is
/// refused with `VK_ERROR_OUT_OF_DEVICE_MEMORY` rather than handed back half-made.
async fn a_gpu_sandbox_s_mappings_end_at_its_memory(home: Home) {
    const OUT_OF_DEVICE_MEMORY: &str = "-2";
    let sandbox = gpu_sandbox(&home, Some(256), None).await;
    build_gpu_tool(&sandbox).await;
    let (lines, code) = run(&sandbox, &["/root/gpu", "maps", "100", "3"], None)
        .await
        .unwrap();
    assert_eq!(code, 0, "{lines:#?}");
    eprintln!("100 MiB mappings in a 256 MiB window: {lines:?}");
    assert_eq!(
        lines[..2],
        ["map 0 alloc=0 map=0", "map 1 alloc=0 map=0"],
        "{lines:#?}"
    );
    let third = lines.get(2).expect("a third mapping was tried");
    assert!(
        third.ends_with(&format!("={OUT_OF_DEVICE_MEMORY}")),
        "{lines:#?}"
    );
    close(sandbox).await;
}

/// A GPU sandbox whose machine stops when idle boots again with its GPU: the device is the
/// sandbox's, not its first machine's.
async fn a_parked_gpu_sandbox_boots_again_with_its_gpu(home: Home) {
    let sandbox = gpu_sandbox(&home, None, Some(Duration::from_millis(500))).await;
    assert!(
        vulkan_devices(&sandbox)
            .await
            .iter()
            .any(|name| is_gpu(name))
    );
    // What runs past its job ends with the machine, so seeing it gone is seeing it stopped.
    run(
        &sandbox,
        &["sh", "-c", "sleep 1000 >/dev/null 2>&1 &"],
        None,
    )
    .await
    .unwrap();
    until("parked", || sandbox.up_since().is_none()).await;
    let (lines, _) = run(&sandbox, &["sh", "-c", "ps | grep -c '[s]leep 1000'"], None)
        .await
        .unwrap();
    assert_eq!(lines, ["0"], "the machine did not stop");
    let devices = vulkan_devices(&sandbox).await;
    assert!(
        devices.iter().any(|name| is_gpu(name)),
        "no host GPU among {devices:?}"
    );
    close(sandbox).await;
}

/// Sandboxes with GPUs at once each have their own, and each gets its own work back.
async fn gpu_sandboxes_made_at_once_each_compute_their_own(home: Home) {
    let made = join_all((0..2).map(|_| gpu_sandbox(&home, Some(1024), None))).await;
    join_all(made.iter().map(build_gpu_tool)).await;
    let done = join_all(made.iter().map(compute)).await;
    for done in done {
        assert!(
            done.strip_prefix("computed 1048576 on ")
                .is_some_and(is_gpu),
            "{done}"
        );
    }
    join_all(made.into_iter().map(close)).await;
}

async fn a_parked_sandbox_holds_its_volume_against_removal(home: Home) {
    home.volumes.create("data").unwrap();
    let mounting = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("data".into()),
            path: "/data".into(),
            readonly: false,
        }],
        ..small()
    };
    let park = Some(Duration::from_millis(500));
    let sandbox = home.sandbox(&mounting, park).await;
    run(&sandbox, &["sh", "-c", "echo kept > /data/kept"], None)
        .await
        .unwrap();

    // Its machine stopped, the volume is still the sandbox's, and there for its next machine.
    until("parked", || sandbox.up_since().is_none()).await;
    let removed = home.volumes.remove("data");
    assert!(matches!(removed, Err(VolumeError::InUse(_))), "{removed:?}");
    let (lines, _) = run(&sandbox, &["cat", "/data/kept"], None).await.unwrap();
    assert_eq!(lines, ["kept"]);

    // Closed, it lets it go.
    close(sandbox).await;
    home.volumes.remove("data").unwrap();
}

async fn a_volume_mounted_over_etc_is_left_without_a_resolver_file(home: Home) {
    home.volumes.create("etc").unwrap();
    let mounting = SandboxCreateArgs {
        volumes: vec![VolumeMount {
            volume: Some("etc".into()),
            path: "/etc".into(),
            readonly: false,
        }],
        ..small()
    };
    let sandbox = home.sandbox(&mounting, None).await;
    let listed = run(&sandbox, &["ls", "-A", "/etc"], None).await.unwrap();
    assert_eq!(listed, (vec![], 0));
    close(sandbox).await;
    let files = home.volumes.open("etc").unwrap().files();
    assert_eq!(std::fs::read_dir(files).unwrap().count(), 0);
}

/// An anonymous volume is its sandbox's disk's own filesystem, outside the overlay that is its
/// root, so an overlay is mounted under it, which the root refuses: what a container engine's
/// storage needs. It hides what the image has at its path, and the files endpoints read and
/// write under it as under the rest of the root.
async fn an_anonymous_volume_takes_an_overlay_which_the_root_refuses(home: Home) {
    use http_body_util::BodyExt as _;
    let sandbox = home.sandbox(&small().volume("/media"), None).await;
    let said = async |cmd: &str, dir: &str| run(&sandbox, &["sh", "-c", cmd, dir], None).await;
    // Alpine's image has directories in `/media`.
    let is = "ls -A $0; awk -v at=$0 '$2 == at {print $3}' /proc/mounts";
    assert_eq!(said(is, "/media").await.unwrap(), (vec!["ext4".into()], 0));
    assert_eq!(said(is, "/").await.unwrap().0.last().unwrap(), "overlay");

    let overlay = "cd $0 && mkdir lower upper work merged && echo below > lower/file \
        && mount -t overlay overlay -o lowerdir=lower,upperdir=upper,workdir=work merged \
        && echo above > merged/new && cat merged/file upper/new";
    let mounted = said(overlay, "/media").await.unwrap();
    assert_eq!(mounted, (vec!["below".into(), "above".into()], 0));
    let (refused, code) = said(overlay, "/root").await.unwrap();
    assert_ne!(code, 0, "{refused:?}");
    // On the disk it is beside the overlay's own directories, with nothing of it in them.
    let disk = "mkdir $0 && mount -t ext4 /dev/vdb $0 && cd $0 \
        && cat volumes/*/upper/new && find upper work -name new | wc -l && ls";
    let beside = said(disk, "/mnt/disk").await.unwrap();
    assert!(
        beside.0.starts_with(&["above".into(), "0".into()]),
        "{beside:?}"
    );
    assert!(beside.0.iter().any(|at| at == "volumes"), "{beside:?}");
    assert_eq!(said("umount $0", "/mnt/disk").await.unwrap(), (vec![], 0));

    let files = Files::new(home.volumes.clone());
    let sent = async |method: Method, path: &str, body: &'static str| {
        let request = Request::builder()
            .method(method)
            .uri(format!("/sandboxes/sb/files{path}"))
            .body(Body::from(body))
            .unwrap();
        let machine = sandbox.machine().await.unwrap();
        let response = files
            .sandbox("sb", machine, sandbox.activity(), request)
            .await;
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    };
    let got = sent(Method::GET, "/media/merged/new", "").await;
    assert_eq!(got, (StatusCode::OK, "above\n".into()));
    let (status, _) = sent(Method::PUT, "/media/put", "sent").await;
    assert_eq!(status, StatusCode::CREATED);
    let read = said("cat $0", "/media/put").await.unwrap();
    assert_eq!(read, (vec!["sent".into()], 0));
    close(sandbox).await;
}

/// An anonymous volume starts with the mode and owner of what it is mounted over, a directory
/// made for it where the image has none, and counts against its sandbox's disk. What is written
/// to it, and the mode and owner a job gave it, are kept across its machine's stops, its disk's
/// growing and its server's ending, and go with the sandbox.
async fn an_anonymous_volume_keeps_what_it_holds_as_the_rest_of_its_disk_does(home: Home) {
    let mut args = small().volume("/tmp").volume("/made/here");
    args.disk_gib = Some(1);
    let sandbox = home.making(&args, None, true).await.unwrap();
    let said = async |sandbox: &Arc<Sandbox>, cmd: &str| -> Vec<String> {
        run(sandbox, &["sh", "-c", cmd], None).await.unwrap().0
    };
    // Each one's mode and owner, and its filesystem's size in GiB, rounded, beside the root's.
    let stat = "stat -c '%a %u:%g' /tmp /made/here /made; \
        df -k /tmp / | awk 'NR > 1 {print int(($2 + 524288) / 1048576)}'";
    let made = ["1777 0:0", "755 0:0", "755 0:0", "1", "1"];
    assert_eq!(said(&sandbox, stat).await, made);
    // With a file an overlay there deleted, which its upper directory keeps as a whiteout.
    let write = "echo kept > /tmp/kept && echo kept > /made/here/kept \
        && chown 1000:1000 /made/here && chmod 700 /made/here \
        && cd /tmp && mkdir lower upper work merged && touch lower/gone \
        && mount -t overlay overlay -o lowerdir=lower,upperdir=upper,workdir=work merged \
        && rm merged/gone && umount merged";
    said(&sandbox, write).await;

    // Booted again over its disk grown, which is written anew, whole.
    let grow = SandboxResizeArgs {
        vcpus: None,
        memory_mib: None,
        disk_gib: Some(2),
    };
    sandbox.resize(&grow).await.unwrap();
    sandbox.park().await.unwrap();
    let kept = format!("cat /tmp/kept /made/here/kept; stat -c '%F %t,%T' /tmp/upper/gone; {stat}");
    let grown = [
        "kept",
        "kept",
        "character special file 0,0",
        "1777 0:0",
        "700 1000:1000",
        "755 0:0",
        "2",
        "2",
    ];
    assert_eq!(said(&sandbox, &kept).await, grown);

    leave(sandbox).await;
    let known = home.kept();
    let again = &known[0];
    assert_eq!(said(again, &kept).await, grown);
    close(Arc::clone(again)).await;
    assert_eq!(home.left(), Vec::<String>::new());
}

/// Anonymous volumes are mounted in `volumes`' order with the named ones. One inside a named
/// volume has its mount point made in that volume and nothing else of it kept there, and a named
/// volume inside an anonymous one is the named volume.
async fn an_anonymous_volume_is_mounted_in_order_with_the_named_ones(home: Home) {
    let outer = home.volumes.create("outer").unwrap();
    let inner = home.volumes.create("inner").unwrap();
    let args = small()
        .volume(VolumeMount::new("/outer").volume("outer"))
        .volume("/outer/scratch")
        .volume(VolumeMount::new("/outer/scratch/inner").volume("inner"));
    let sandbox = home.sandbox(&args, None).await;
    let write = "for at in /outer /outer/scratch /outer/scratch/inner; do \
        echo $at > $at/file || exit 1; done; \
        awk '$2 ~ \"^/outer\" {print $2, $3}' /proc/mounts";
    let (mounts, code) = run(&sandbox, &["sh", "-c", write], None).await.unwrap();
    let mounted = [
        "/outer virtiofs",
        "/outer/scratch ext4",
        "/outer/scratch/inner virtiofs",
    ];
    assert_eq!(mounts, mounted, "exit {code}");
    assert_eq!(code, 0);

    // A conditional write under the anonymous volume is held to the file there, which the
    // volume it is inside has none of at that path.
    let files = Files::new(home.volumes.clone());
    let put = async |condition: header::HeaderName, body: &'static str| {
        let request = Request::builder()
            .method(Method::PUT)
            .uri("/sandboxes/sb/files/outer/scratch/file")
            .header(condition, "*")
            .body(Body::from(body))
            .unwrap();
        let machine = sandbox.machine().await.unwrap();
        let response = files
            .sandbox("sb", machine, sandbox.activity(), request)
            .await;
        response.status()
    };
    let lost = put(header::IF_NONE_MATCH, "lost").await;
    assert_eq!(lost, StatusCode::PRECONDITION_FAILED);
    assert_eq!(put(header::IF_MATCH, "put").await, StatusCode::NO_CONTENT);
    let read = run(&sandbox, &["cat", "/outer/scratch/file"], None).await;
    assert_eq!(read.unwrap(), (vec!["put".into()], 0));
    close(sandbox).await;
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
    assert_eq!(read(outer.files().join("file")), "/outer\n");
    let scratch = outer.files().join("scratch");
    assert_eq!(std::fs::read_dir(scratch).unwrap().count(), 0);
    assert_eq!(read(inner.files().join("file")), "/outer/scratch/inner\n");
}

/// An old-format record names the image alias, not its resolved path. Reopening it
/// keeps both kinds of volume at the same directory, and refuses a changed alias.
async fn an_old_record_keeps_volumes_at_unchanged_image_aliases(home: Home) {
    let data = home.volumes.create("legacy-data").unwrap();
    let sandbox = home.making(&small(), None, true).await.unwrap();
    assert_eq!(
        run(&sandbox, &["mkdir", "-p", "/run/app", "/run/cache"], None)
            .await
            .unwrap()
            .1,
        0
    );
    let id = sandbox.id().to_owned();
    leave(sandbox).await;

    // Stand in for a record written before the mount-path field was added.
    let path = home.root.join("sandbox").join(format!("{id}.json"));
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let object = record.as_object_mut().unwrap();
    assert_eq!(object.remove("strict_mount_paths"), Some(true.into()));
    record["args"]["volumes"] = serde_json::to_value(
        small()
            .volume(VolumeMount::new("/var/run/app").volume("legacy-data"))
            .volume("/var/run/cache")
            .volumes,
    )
    .unwrap();
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

    let sandbox = home.kept().pop().unwrap();
    let write = "echo named > /var/run/app/file; echo anonymous > /var/run/cache/file";
    assert_eq!(
        run(&sandbox, &["sh", "-ec", write], None).await.unwrap().1,
        0
    );
    leave(sandbox).await;
    let sandbox = home.kept().pop().unwrap();
    assert_eq!(
        run(
            &sandbox,
            &["cat", "/var/run/app/file", "/var/run/cache/file"],
            None
        )
        .await
        .unwrap(),
        (vec!["named".into(), "anonymous".into()], 0),
    );
    assert_eq!(
        std::fs::read_to_string(data.files().join("file")).unwrap(),
        "named\n"
    );

    // A mutable replacement must not cause a job to write to a disk in place of its volume.
    let replace = "mkdir /other; rm /var/run; ln -s /other /var/run";
    assert_eq!(
        run(&sandbox, &["sh", "-ec", replace], None)
            .await
            .unwrap()
            .1,
        0
    );
    sandbox.park().await.unwrap();
    assert!(matches!(
        run(
            &sandbox,
            &["sh", "-c", "echo wrong > /var/run/app/file"],
            None
        )
        .await,
        Err(SandboxError::Machine(MachineError::MountPoint { .. }))
    ));
    assert_eq!(
        std::fs::read_to_string(data.files().join("file")).unwrap(),
        "named\n"
    );
    close(sandbox).await;
}

/// A record from an older server keeps its direct paths and lets a job repair a
/// volume blocked by a file, including a directory in another volume.
async fn an_old_record_keeps_direct_mounts_and_allows_repair(home: Home) {
    let outer = home.volumes.create("legacy-outer").unwrap();
    home.volumes.create("legacy-cache").unwrap();
    let system = home.volumes.create("legacy-system").unwrap();
    let first = home.volumes.create("legacy-first").unwrap();
    let parent = home.volumes.create("legacy-parent").unwrap();
    for (volume, text) in [(&system, "system"), (&first, "first"), (&parent, "parent")] {
        std::fs::write(volume.files().join("file"), format!("{text}\n")).unwrap();
    }
    let args = small()
        .volume(VolumeMount::new("/data").volume("legacy-outer"))
        .volume(VolumeMount::new("/data/cache").volume("legacy-cache"))
        .volume("/scratch/cache");
    let sandbox = home.making(&args, None, true).await.unwrap();
    let write = "echo named > /data/cache/file; echo anonymous > /scratch/cache/file; \
        mv /scratch /moved; touch /scratch";
    assert_eq!(
        run(&sandbox, &["sh", "-ec", write], None).await.unwrap().1,
        0
    );
    let id = sandbox.id().to_owned();
    leave(sandbox).await;

    // Another client of the outer volume removed the nested mount directory.
    std::fs::remove_dir(outer.files().join("cache")).unwrap();
    // Stand in for an old record, including paths and order that new creates refuse.
    let path = home.root.join("sandbox").join(format!("{id}.json"));
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        record.as_object_mut().unwrap().remove("strict_mount_paths"),
        Some(true.into())
    );
    let volumes = args
        .volume(VolumeMount::new("/dev/shm").volume("legacy-system"))
        .volume(VolumeMount::new("/old/x").volume("legacy-first"))
        .volume(VolumeMount::new("/old").volume("legacy-parent"))
        .volumes;
    record["args"]["volumes"] = serde_json::to_value(volumes).unwrap();
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

    let sandbox = home.kept().pop().unwrap();
    let read = "test -f /scratch; cat /data/cache/file /dev/shm/file /old/file; \
        dmesg | grep -q 'an anonymous volume at /scratch/cache: Not a directory.*booting without it'";
    assert_eq!(
        run(&sandbox, &["sh", "-ec", read], None).await.unwrap(),
        (vec!["named".into(), "system".into(), "parent".into()], 0),
    );
    assert_eq!(
        std::fs::read_to_string(first.files().join("file")).unwrap(),
        "first\n"
    );
    assert_eq!(run(&sandbox, &["rm", "/scratch"], None).await.unwrap().1, 0);
    sandbox.park().await.unwrap();
    assert_eq!(
        run(&sandbox, &["cat", "/scratch/cache/file"], None)
            .await
            .unwrap(),
        (vec!["anonymous".into()], 0),
    );
    close(sandbox).await;
}

async fn a_reopened_sandbox_skips_volumes_behind_a_new_symlink(home: Home) {
    home.volumes.create("data").unwrap();
    let args = small()
        .volume("/a/scratch")
        .volume(VolumeMount::new("/a/named").volume("data"));
    let sandbox = home.sandbox(&args, None).await;
    let said = async |cmd: &str| run(&sandbox, &["sh", "-c", cmd], None).await.unwrap();
    let block = "echo one > /a/scratch/file && echo two > /a/named/file && \
                 mkdir /elsewhere && mv /a /moved && ln -s /elsewhere /a";
    assert_eq!(said(block).await, (vec![], 0));
    sandbox.park().await.unwrap();

    // Neither mount creates a directory through the link, and a job can clear it.
    let clear = "test ! -e /elsewhere/scratch && test ! -e /elsewhere/named && rm /a";
    assert_eq!(said(clear).await, (vec![], 0));
    sandbox.park().await.unwrap();

    let read = said("cat /a/scratch/file /a/named/file").await;
    assert_eq!(read, (vec!["one".into(), "two".into()], 0));
    close(sandbox).await;
}

async fn a_source_added_while_parked_leaves_out_the_volume_at_its_path(home: Home) {
    let mut data = home.volumes.create("data").unwrap();
    let source = || virtx_core::RemoteSource::Notion {
        api_key: "unused".into(),
    };
    data.add_source("notes".into(), source()).unwrap();
    let args = small()
        .volume(VolumeMount::new("/data").volume("data"))
        .volume("/data/notes-old");
    let sandbox = home.sandbox(&args, None).await;
    sandbox.park().await.unwrap();
    std::fs::remove_dir(data.files().join("notes-old")).unwrap();
    data.add_source("notes-old".into(), source()).unwrap();
    let (log, code) = run(&sandbox, &["dmesg"], None).await.unwrap();
    assert_eq!(code, 0);
    assert!(log.concat().contains("booting without it"), "{log:?}");
    // It is back once the source is gone.
    sandbox.park().await.unwrap();
    data.remove_source("notes-old").unwrap();
    let mounted = ["grep", " /data/notes-old ext4 ", "/proc/mounts"];
    assert_eq!(run(&sandbox, &mounted, None).await.unwrap().1, 0);
    close(sandbox).await;
}

async fn a_volume_or_its_source_cannot_follow_a_symlink(home: Home) {
    home.volumes.create("data").unwrap();
    #[cfg(unix)]
    {
        let outer = home.volumes.create("outer").unwrap();
        std::os::unix::fs::symlink("/", outer.files().join("link")).unwrap();

        let mut sources = home.volumes.create("sources").unwrap();
        let source = virtx_core::RemoteSource::Notion {
            api_key: "unused".into(),
        };
        sources.add_source("notes".into(), source).unwrap();
        let notes = sources.files().join("notes");
        std::fs::remove_dir(&notes).unwrap();
        std::os::unix::fs::symlink("/", notes).unwrap();
    }
    for (args, name, at, why) in [
        #[cfg(unix)]
        (
            small().volume(VolumeMount::new("/sources").volume("sources")),
            "sources",
            "/sources/notes",
            "symbolic link",
        ),
        #[cfg(unix)]
        (
            small()
                .volume(VolumeMount::new("/outer").volume("outer"))
                .volume(VolumeMount::new("/outer/link").volume("data")),
            "data",
            "/outer/link",
            "symbolic link",
        ),
        (
            small()
                .volume("/run")
                .volume(VolumeMount::new("/var/run").volume("data")),
            "data",
            "/var/run",
            "symbolic link",
        ),
        (
            small().volume("/var/run/nested"),
            "(anonymous)",
            "/var/run/nested",
            "symbolic link",
        ),
    ] {
        match home.making(&args, None, false).await {
            Err(SandboxError::Machine(MachineError::MountPoint {
                at: refused,
                why: reason,
                volume,
            })) => {
                assert_eq!(volume, name);
                assert_eq!(refused, at);
                assert!(reason.contains(why), "{reason}");
            }
            Err(e) => panic!("{e}"),
            Ok(sandbox) => {
                close(sandbox).await;
                panic!("mounted at {at}");
            }
        }
        assert!(home.left().is_empty());
    }
}

/// A sandbox is refused, and nothing left of it, whose anonymous volume cannot be mounted where
/// it was asked as its machine first boots: over a file of its image's, and under a read-only
/// volume with no directory for it.
async fn a_sandbox_whose_anonymous_volume_cannot_be_mounted_is_refused(home: Home) {
    home.volumes.create("data").unwrap();
    for (args, why) in [
        (
            small().volume("/etc/hostname"),
            "an anonymous volume at /etc/hostname: File exists (os error 17)",
        ),
        (
            small()
                .volume(VolumeMount::new("/data").volume("data").readonly())
                .volume("/data/scratch"),
            "an anonymous volume at /data/scratch: Read-only file system (os error 30)",
        ),
    ] {
        // Told why with and without this host's paths, as each server answers it.
        let (account, told) = match home.making(&args, None, false).await {
            Err(SandboxError::Machine(MachineError::DidNotStart { account, told })) => {
                (account, told)
            }
            Err(e) => panic!("{e}"),
            Ok(_) => panic!("made with {:?}", args.volumes),
        };
        assert!(account.contains(why), "{account}");
        assert!(told.contains(why), "{told}");
        assert_eq!(home.left(), Vec::<String>::new());
    }
}

/// An anonymous volume is mounted over a directory a read-only volume has, and written to there,
/// which leaves the volume as it was.
async fn an_anonymous_volume_is_mounted_over_a_directory_of_a_read_only_volume(home: Home) {
    let data = home.volumes.create("data").unwrap();
    std::fs::create_dir(data.files().join("scratch")).unwrap();
    let args = small()
        .volume(VolumeMount::new("/data").volume("data").readonly())
        .volume("/data/scratch");
    let sandbox = home.sandbox(&args, None).await;
    let write = "echo here > /data/scratch/file && cat /data/scratch/file; touch /data/file 2>&1";
    let (said, code) = run(&sandbox, &["sh", "-c", write], None).await.unwrap();
    assert_eq!(said[0], "here", "{said:?}");
    assert_ne!(code, 0, "{said:?}");
    close(sandbox).await;
    assert_eq!(
        std::fs::read_dir(data.files().join("scratch"))
            .unwrap()
            .count(),
        0
    );
}

async fn a_named_volume_blocked_on_the_first_boot_refuses_the_sandbox(home: Home) {
    home.volumes.create("data").unwrap();
    let args = small().volume(VolumeMount::new("/etc/hostname").volume("data"));
    let (account, told) = match home.making(&args, None, false).await {
        Err(SandboxError::Machine(MachineError::DidNotStart { account, told })) => (account, told),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("made with {:?}", args.volumes),
    };
    let why = "a named volume at /etc/hostname: File exists (os error 17)";
    assert!(account.contains(why), "{account}");
    assert!(told.contains(why), "{told}");
    assert!(home.left().is_empty());
}

async fn a_named_volume_blocked_by_a_job_returns_after_the_path_is_cleared(home: Home) {
    home.volumes.create("data").unwrap();
    let args = small().volume(VolumeMount::new("/a/b").volume("data"));
    let sandbox = home.sandbox(&args, None).await;
    let said = async |cmd: &str| run(&sandbox, &["sh", "-c", cmd], None).await.unwrap();
    let block = "echo kept > /a/b/kept && echo mine > /root/mine && mv /a /moved && touch /a";
    assert_eq!(said(block).await, (vec![], 0));
    sandbox.park().await.unwrap();

    let why = "virtx-uvm-guest: a named volume at /a/b: Not a directory (os error 20); \
        booting without it";
    let read = "cat /root/mine && dmesg | grep -o 'virtx-uvm-guest: a named volume .*'";
    assert_eq!(said(read).await, (vec!["mine".into(), why.into()], 0));
    assert_ne!(said("touch /a/b/missing").await.1, 0);
    assert_eq!(said("rm /a").await, (vec![], 0));
    sandbox.park().await.unwrap();

    assert_eq!(said("cat /a/b/kept").await, (vec!["kept".into()], 0));
    close(sandbox).await;
}

/// A sandbox whose job left a file in the way of an anonymous volume's mount point boots again
/// without the volume, its guest's kernel log saying why, and with what the volume held once a
/// job has cleared the way.
async fn a_sandbox_boots_without_an_anonymous_volume_whose_way_a_job_blocked(home: Home) {
    let park = Some(Duration::from_millis(500));
    let sandbox = home.sandbox(&small().volume("/a/b"), park).await;
    let said = async |cmd: &str| run(&sandbox, &["sh", "-c", cmd], None).await.unwrap();
    let block = "echo kept > /a/b/kept && mv /a /moved && touch /a";
    assert_eq!(said(block).await, (vec![], 0));
    until("parked", || sandbox.up_since().is_none()).await;
    let ask = "ls /a/b 2>/dev/null; dmesg | grep -o 'virtx-uvm-guest: .*'";
    let why = "virtx-uvm-guest: an anonymous volume at /a/b: Not a directory (os error 20); \
        booting without it";
    assert_eq!(said(ask).await, (vec![why.into()], 0));

    assert_eq!(said("rm /a && mkdir -p /a/b").await, (vec![], 0));
    until("parked", || sandbox.up_since().is_none()).await;
    assert_eq!(said("cat /a/b/kept").await, (vec!["kept".into()], 0));
    close(sandbox).await;
}

async fn a_put_to_a_sandbox_s_file_answers_the_etag_of_the_file_it_wrote(home: Home) {
    let sandbox = home.sandbox(&small(), None).await;
    let files = Files::new(home.volumes.clone());
    let sent = async |method: Method, if_match: Option<&str>, body: &'static str| {
        let mut request = Request::builder()
            .method(method)
            .uri("/sandboxes/sb/files/tmp/a.txt");
        if let Some(etag) = if_match {
            request = request.header(header::IF_MATCH, etag);
        }
        let request = request.body(Body::from(body)).unwrap();
        let machine = sandbox.machine().await.unwrap();
        let response = files
            .sandbox("sb", machine, sandbox.activity(), request)
            .await;
        let etag = response.headers().get(header::ETAG);
        (
            response.status(),
            etag.map(|etag| etag.to_str().unwrap().to_owned()),
        )
    };

    let (status, put) = sent(Method::PUT, None, "one").await;
    assert_eq!(status, StatusCode::CREATED);
    let put = put.expect("a PUT answers an ETag");
    let (status, got) = sent(Method::GET, None, "").await;
    assert_eq!(
        (status, got.as_deref()),
        (StatusCode::OK, Some(put.as_str()))
    );

    // Replacing a file with one of the same length must invalidate the previous tag.
    let (status, again) = sent(Method::PUT, Some(&put), "two").await;
    assert_ne!(again.as_deref(), Some(put.as_str()));
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, got) = sent(Method::GET, None, "").await;
    assert_eq!(got, again);
    let (status, _) = sent(Method::PUT, Some(&put), "old").await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);

    // A command in the guest can change a file in place and restore its exact mtime.
    let rewrite = async |text: &str| {
        let cmd = format!("cd /tmp && printf {text} >a.txt && touch -t 202001011000 a.txt");
        let (_, code) = run(&sandbox, &["sh", "-ec", &cmd], None).await.unwrap();
        assert_eq!(code, 0);
        sent(Method::GET, None, "").await.1.unwrap()
    };
    let first = rewrite("abc").await;
    let second = rewrite("xyz").await;
    assert_ne!(first, second);
    let (status, _) = sent(Method::PUT, Some(&first), "old").await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(sent(Method::GET, None, "").await.1, Some(second));
    close(sandbox).await;
}

/// A `PATCH` of a sandbox's file is not allowed, `405` with the `Allow` an `OPTIONS` of it
/// answers, and leaves the file as it was; a directory is not read with a `GET`.
async fn a_patch_of_a_sandbox_s_file_is_not_allowed_and_leaves_it(home: Home) {
    use http_body_util::BodyExt as _;
    let sandbox = home.sandbox(&small(), None).await;
    let files = Files::new(home.volumes.clone());
    let sent = async |method: Method, path: &str, body: &'static str| {
        let request = Request::builder()
            .method(method)
            .uri(format!("/sandboxes/sb/files/{path}"))
            .body(Body::from(body))
            .unwrap();
        let machine = sandbox.machine().await.unwrap();
        let response = files
            .sandbox("sb", machine, sandbox.activity(), request)
            .await;
        let (status, allow) = (
            response.status(),
            response.headers().get(header::ALLOW).cloned(),
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, allow, body)
    };

    let (status, _, _) = sent(Method::PUT, "tmp/a.txt", "0123456789").await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, allow, _) = sent(Method::OPTIONS, "tmp/a.txt", "").await;
    let allow = allow.expect("OPTIONS answers Allow");
    assert!(!allow.to_str().unwrap().contains("PATCH"), "{allow:?}");
    let (status, refused, body) = sent(Method::PATCH, "tmp/a.txt", "YY").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(refused, Some(allow));
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "method_not_allowed", "{body}");
    let (_, _, read) = sent(Method::GET, "tmp/a.txt", "").await;
    assert_eq!(read, "0123456789");
    let (status, _, _) = sent(Method::GET, "", "").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "GET of a directory");
    close(sandbox).await;
}

/// Two conditional writes to one file in a sandbox at once: the second, sent while the first is
/// still sending its body, is not held up by it and lands, and the first, checked as it lands
/// against what the second wrote, is refused `412`. For `If-None-Match: *` to a new file, and
/// for one `If-Match` to a file there.
async fn of_two_conditional_writes_to_one_file_in_a_sandbox_one_lands(home: Home) {
    use axum::body::Body;
    use http::{Request, header};
    use http_body_util::BodyExt as _;

    let sandbox = home.sandbox(&small(), None).await;
    let files = Arc::new(Files::new(home.volumes.clone()));
    let send = |request: Request<Body>| {
        let (files, sandbox) = (Arc::clone(&files), Arc::clone(&sandbox));
        async move {
            let machine = sandbox.machine().await.unwrap();
            files
                .sandbox("s", machine, sandbox.activity(), request)
                .await
        }
    };
    let at = |path: &str| format!("/sandboxes/s/files/tmp/{path}");
    let put = Request::put(at("there")).body(Body::from("there")).unwrap();
    assert_eq!(send(put).await.status(), 201);
    let head = Request::head(at("there")).body(Body::empty()).unwrap();
    let head = send(head).await;
    let etag = head.headers()[header::ETAG].to_str().unwrap().to_owned();

    for (path, condition, value) in [
        ("new", header::IF_NONE_MATCH, "*".to_owned()),
        ("there", header::IF_MATCH, etag),
    ] {
        let put = |body: Body| {
            Request::put(at(path))
                .header(condition.clone(), &value)
                .body(body)
                .unwrap()
        };
        // The first's body: a part, then the rest once let go.
        let (slow, read, go) = stalled();
        let first = tokio::spawn(send(put(slow)));
        read.await.unwrap();
        let second = send(put(Body::from("second"))).await.status();
        assert!(
            matches!(second.as_u16(), 201 | 204),
            "{path}: the second answered {second}"
        );
        go.send(()).unwrap();
        assert_eq!(first.await.unwrap().status(), 412, "{path}");
        let get = Request::get(at(path)).body(Body::empty()).unwrap();
        let read = send(get).await.into_body().collect().await.unwrap();
        assert_eq!(read.to_bytes(), "second", "{path}");
    }
    close(sandbox).await;
}

/// Two conditional writes at once to one file of a volume a sandbox mounts, one through the
/// sandbox's files and one through the volume's: the second, sent while the first is still
/// sending its body, lands, and the first, checked as it lands against what the second wrote,
/// is refused `412`, whichever path the first took. Both paths answer the file one tag, so an
/// `If-Match` taken from either is checked as it lands, not refused before.
async fn of_two_conditional_writes_to_a_mounted_volume_s_file_one_lands(home: Home) {
    use axum::body::Body;
    use http::{Request, header};
    use http_body_util::BodyExt as _;

    home.volumes.create("data").unwrap();
    let mounting = SandboxCreateArgs {
        volumes: vec![
            VolumeMount {
                volume: Some("data".into()),
                path: "/data".into(),
                readonly: false,
            },
            VolumeMount {
                volume: Some("data".into()),
                path: "/readonly".into(),
                readonly: true,
            },
        ],
        ..small()
    };
    let sandbox = home.sandbox(&mounting, None).await;
    let files = Arc::new(Files::new(home.volumes.clone()));
    let send = |in_sandbox: bool, request: Request<Body>| {
        let (files, sandbox) = (Arc::clone(&files), Arc::clone(&sandbox));
        async move {
            match in_sandbox {
                true => {
                    let machine = sandbox.machine().await.unwrap();
                    files
                        .sandbox("s", machine, sandbox.activity(), request)
                        .await
                }
                false => files.volume("data", request).await,
            }
        }
    };
    let at = |in_sandbox: bool, path: &str| match in_sandbox {
        true => format!("/sandboxes/s/files/data/{path}"),
        false => format!("/volumes/data/files/{path}"),
    };
    let tag = |in_sandbox: bool, path: String| {
        let head = Request::head(at(in_sandbox, &path)).body(Body::empty());
        let answer = send(in_sandbox, head.unwrap());
        async move {
            let answer = answer.await;
            answer.headers()[header::ETAG].to_str().unwrap().to_owned()
        }
    };

    for (round, first_in_sandbox) in [true, false].into_iter().enumerate() {
        let there = format!("there-{round}");
        let put = Request::put(at(false, &there)).body(Body::from("there"));
        assert_eq!(send(false, put.unwrap()).await.status(), 201);
        let etag = tag(false, there.clone()).await;
        assert_eq!(
            tag(true, there.clone()).await,
            etag,
            "{there}: one file, one tag"
        );

        let head = Request::head(format!("/sandboxes/s/files/readonly/{there}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(true, head).await.headers()[header::ETAG], etag);
        let list = Request::builder()
            .method("PROPFIND")
            .uri("/sandboxes/s/files/readonly/")
            .header("Depth", "1")
            .body(Body::empty())
            .unwrap();
        let response = send(true, list).await;
        assert_eq!(response.status(), StatusCode::MULTI_STATUS);
        let xml = response.into_body().collect().await.unwrap().to_bytes();
        let href = format!("/readonly/{there}</D:href>");
        let entry = std::str::from_utf8(&xml)
            .unwrap()
            .split("</D:response>")
            .find(|entry| entry.contains(&href))
            .expect("the read-only mount lists the file");
        assert!(
            entry.contains(&format!("<D:getetag>{etag}</D:getetag>")),
            "{entry}"
        );

        for (path, condition, value) in [
            (
                format!("new-{round}"),
                header::IF_NONE_MATCH,
                "*".to_owned(),
            ),
            (there, header::IF_MATCH, etag),
        ] {
            let put = |in_sandbox: bool, body: Body| {
                Request::put(at(in_sandbox, &path))
                    .header(condition.clone(), &value)
                    .body(body)
                    .unwrap()
            };
            // The first's body: a part, then the rest once let go.
            let (slow, read, go) = stalled();
            let first = put(first_in_sandbox, slow);
            let first = tokio::spawn(send(first_in_sandbox, first));
            read.await.unwrap();
            let second = put(!first_in_sandbox, Body::from("second"));
            let second = send(!first_in_sandbox, second).await.status();
            let how = format!("{path}, the first through the sandbox: {first_in_sandbox}");
            assert!(
                matches!(second.as_u16(), 201 | 204),
                "{how}: the second answered {second}"
            );
            go.send(()).unwrap();
            assert_eq!(first.await.unwrap().status(), 412, "{how}");
            let get = Request::get(at(false, &path)).body(Body::empty()).unwrap();
            let read = send(false, get).await.into_body().collect().await.unwrap();
            assert_eq!(read.to_bytes(), "second", "{how}");
        }
    }

    // Paths the volume's own files do not answer for, which the guest does: through a link in
    // the volume, and by a name with a backslash, which the volume refuses. Each is checked as
    // the guest sees it, so a tag the guest answered is taken, and of two at once one lands.
    let made = ["sh", "-c", "mkdir /data/real && ln -s real /data/link"];
    assert_eq!(run(&sandbox, &made, None).await.unwrap().1, 0);
    // On a Windows host a mounted volume does not take a name with a backslash.
    let names: &[&str] = if cfg!(windows) {
        &["link/f"]
    } else {
        &["link/f", "a%5Cb"]
    };
    for &name in names {
        let put = Request::put(at(true, name)).body(Body::from("one"));
        assert_eq!(send(true, put.unwrap()).await.status(), 201, "{name}");
        let etag = tag(true, name.to_owned()).await;
        let put = Request::put(at(true, name))
            .header(header::IF_MATCH, &etag)
            .body(Body::from("two"));
        assert_eq!(send(true, put.unwrap()).await.status(), 204, "{name}");
    }
    let fresh = |name: &str, body: Body| {
        Request::put(at(true, name))
            .header(header::IF_NONE_MATCH, "*")
            .body(body)
            .unwrap()
    };
    if !cfg!(windows) {
        assert_eq!(
            send(true, fresh("c%5Cd", Body::from("c"))).await.status(),
            201
        );
    }
    let (slow, read, go) = stalled();
    let first = tokio::spawn(send(true, fresh("link/g", slow)));
    read.await.unwrap();
    assert_eq!(
        send(true, fresh("link/g", Body::from("second")))
            .await
            .status(),
        201
    );
    go.send(()).unwrap();
    assert_eq!(first.await.unwrap().status(), 412, "link/g");

    // A conditional write through the sandbox lands only once it holds the volume too: while
    // its `writing` file is held from here, as another server over the home would hold it, the
    // write neither lands nor is answered; let go, it lands.
    let writing = home.volumes.open("data").unwrap().path().join("writing");
    let writing = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(writing)
        .unwrap();
    writing.lock().unwrap();
    let put = Request::put(at(true, "held"))
        .header(header::IF_NONE_MATCH, "*")
        .body(Body::from("held"))
        .unwrap();
    let held = tokio::spawn(send(true, put));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !held.is_finished(),
        "it was answered while the volume was held"
    );
    let get = Request::head(at(false, "held"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(false, get).await.status(),
        404,
        "it landed while the volume was held"
    );
    writing.unlock().unwrap();
    assert_eq!(held.await.unwrap().status(), 201);
    close(sandbox).await;
}

/// A body still arriving: a part, said so on the first receiver once it is read, then the rest
/// once the sender is let go.
fn stalled() -> (
    axum::body::Body,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    use axum::body::Bytes;
    let (sending, read) = tokio::sync::oneshot::channel();
    let (go, let_go) = tokio::sync::oneshot::channel::<()>();
    let slow = futures_util::stream::unfold((Some(sending), Some(let_go)), |state| async move {
        match state {
            (Some(sending), let_go) => {
                let _ = sending.send(());
                let part = Ok::<_, std::io::Error>(Bytes::from("first, "));
                Some((part, (None, let_go)))
            }
            (None, Some(let_go)) => {
                let _ = let_go.await;
                Some((Ok(Bytes::from("whole")), (None, None)))
            }
            (None, None) => None,
        }
    });
    (axum::body::Body::from_stream(slow), read, go)
}

/// The test name `args` filter by, as libtest takes one: the first that is neither an option nor
/// the value of one -- `cargo xtask test -- --include-ignored --test-threads 1` filters by
/// nothing, not by `1`.
fn filter(mut args: impl Iterator<Item = String>) -> Option<String> {
    const VALUED: [&str; 7] = [
        "--test-threads",
        "--skip",
        "--color",
        "--format",
        "--logfile",
        "--shuffle-seed",
        "-Z",
    ];
    while let Some(arg) = args.next() {
        if VALUED.contains(&arg.as_str()) {
            args.next();
        } else if !arg.starts_with('-') {
            return Some(arg);
        }
    }
    None
}

/// How many tests run beside each other: `VIRTX_MACHINE_TESTS_AT_ONCE`, or half this host's
/// CPUs up to 8, each test's machines having 4 vCPUs of their own; one at least.
fn at_once() -> usize {
    let asked = env::var("VIRTX_MACHINE_TESTS_AT_ONCE").ok();
    let cpus = std::thread::available_parallelism().map_or(1, |cpus| cpus.get());
    (asked.and_then(|n| n.parse().ok()))
        .unwrap_or((cpus / 2).min(8))
        .max(1)
}

/// What decides each flow to the internet in a machine's process here: the addresses its
/// sandbox was given to refuse are refused, and each flow of a sandbox given anything is told.
struct Refusing;

impl Outward for Refusing {
    fn outward(&self, given: &serde_json::Value, flow: &outward::Flow) -> bool {
        if given.is_null() {
            return true;
        }
        let ip = flow.to.ip().to_string();
        let refused = (given["refuse"].as_array().into_iter().flatten()).any(|r| r == ip.as_str());
        outward::tell(serde_json::json!({ "to": flow.to.to_string(), "refused": refused }));
        !refused
    }
}

fn main() -> ExitCode {
    // In this process and each machine's, before either does anything with a disk.
    assert!(set_disks(Arc::new(Embedded)), "said first");
    assert!(outward::set_outward(Arc::new(Refusing)), "said first");
    // Before any runtime: this process is about to become a machine and never come back.
    if env::args_os().nth(1).is_some_and(|arg| arg == MACHINE) {
        let Err(_) = virtx_uvm::enter_machine();
        std::process::exit(1);
    }
    if env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == MACHINE_HEARD_BRIEFLY)
    {
        // SAFETY: nothing else runs in this process yet.
        unsafe { env::set_var("VIRTX_GUEST_SILENCE", "10") };
        let Err(_) = virtx_uvm::enter_machine();
        std::process::exit(1);
    }

    let scratch = env::temp_dir().join(format!("virtx-uvm-machine-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert!(virtx_uvm::set_admission(Arc::new(Limit)));
    let images = ImageStore::new(scratch.join("images")).unwrap();
    // Only where `VIRTX_TEST_GPU=1` says the host has a GPU with a Vulkan driver: a `gpu` build
    // runs on hosts without one too, and there a guest finds no device. Said on a build without
    // the feature, the test fails -- the sandbox is refused -- rather than passing on nothing.
    let gpu = env::var_os("VIRTX_TEST_GPU").is_some_and(|v| v == "1");
    let pulled: &[&str] = if gpu {
        &[ALPINE, DEBIAN, GPU_IMAGE]
    } else {
        &[ALPINE, DEBIAN]
    };
    // Through Docker Hub's mirror, as a server with `registry_mirror` pulls: Docker Hub's own
    // limit on anonymous pulls is per address, which a runner shares with its whole network.
    runtime.block_on(async {
        let registry = RegistryClient::new(images.clone(), None).with_mirror(Some("mirror.gcr.io"));
        for name in pulled {
            let reference = name.parse().unwrap();
            let (_, image) = registry.pull(&reference, |_| {}).await.unwrap();
            images.insert_tag(&reference, &image).unwrap();
        }
    });

    type Test = fn(Home) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;
    macro_rules! tests {
        ($($test:ident),* $(,)?) => {
            [$((stringify!($test), (|home| Box::pin($test(home))) as Test)),*]
        };
    }
    // Each of these looks at what the whole process holds -- the room its admission gives, the
    // machines it started, the descriptors they hold -- or at the host's GPU, so it runs with
    // no other test beside it.
    let mut alone = Vec::from(tests![
        a_machine_boots_only_with_room_given_back_as_it_goes_down,
        // It changes the guest kernel every other machine boots.
        a_guest_kernel_replaced_takes_a_snapshot_of_its_own,
    ]);
    #[cfg(unix)]
    alone.extend(tests![
        a_machine_s_process_leads_a_process_group_of_its_own,
        a_machine_s_process_holds_none_of_its_starter_s_descriptors,
        a_machine_holds_no_descriptor_for_a_volume_s_file_its_guest_is_done_with
    ]);
    if gpu {
        alone.extend(tests![
            a_gpu_sandbox_finds_the_host_s_gpu_through_venus,
            a_sandbox_that_asks_for_no_gpu_finds_none,
            a_gpu_sandbox_s_heaps_are_the_memory_it_asked_for,
            a_gpu_sandbox_runs_a_compute_shader_and_reads_its_answer,
            a_gpu_sandbox_s_mappings_end_at_its_memory,
            a_parked_gpu_sandbox_boots_again_with_its_gpu,
            gpu_sandboxes_made_at_once_each_compute_their_own,
        ]);
    }
    // The rest run beside each other, each over a home of its own: the slowest first, so the
    // run does not end waiting on one.
    let mut beside = Vec::from(tests![
        a_guest_that_halts_ends_its_machine_and_its_jobs,
        a_shape_whose_restores_do_not_come_up_boots_without_its_snapshot,
        an_image_s_environment_is_its_own_though_another_has_its_layers,
        a_sandbox_reads_a_pushed_tar_layer_above_its_base,
        a_build_s_machine_takes_no_snapshot,
        a_machine_has_the_host_s_clock,
        a_restore_that_fails_boots_in_full_and_leaves_the_snapshot_to_the_next,
        a_sandbox_with_ports_on_local_alone_comes_up_beside_one_with_no_network,
        a_shape_s_snapshot_is_taken_by_one_machine_at_a_time,
        a_restore_in_another_user_s_process_is_not_lost,
        a_snapshot_taken_removes_those_no_machine_here_can_restore,
        a_machine_is_restored_from_the_snapshot_its_shape_s_first_took,
        a_command_reading_a_file_past_its_memory_again_and_again_is_not_killed,
        a_sandbox_closed_while_its_machine_stops_leaves_nothing,
        a_fork_bomb_leaves_the_sandbox_answering,
        a_fork_bomb_out_of_memory_leaves_the_sandbox_answering,
        a_job_writes_its_output_and_ends_with_its_code_or_its_timeout,
        an_idle_sandbox_s_machine_stops_and_boots_again_with_what_it_wrote,
        a_job_runs_with_the_variables_and_in_the_directory_it_is_given,
        a_removed_job_is_killed_and_its_sandbox_kept,
        a_job_ends_with_its_process_not_with_what_it_left_running,
        a_job_s_stdin_is_written_until_it_is_closed,
        stdin_a_job_does_not_read_holds_back_its_writer_and_nothing_else,
        a_stdin_its_process_closes_refuses_writes_and_says_how_much_went_in,
        writes_past_what_the_guest_holds_are_turned_away_and_leave_its_stdin_open,
        a_job_s_end_says_why_the_server_ended_it_and_only_then,
        a_command_its_memory_runs_out_of_ends_oom_and_one_killed_otherwise_does_not,
        each_machine_s_coming_up_and_going_down_is_told_in_order_with_when,
        a_sandbox_is_parked_when_asked_unless_in_use_or_parked_anyway,
        a_sandbox_answers_where_its_machine_is_and_how_it_was_made,
        a_sandbox_s_disk_is_the_embedder_s_served_while_its_machine_runs,
        a_sandbox_synced_has_what_its_guest_wrote_in_its_disk_s_file,
        a_park_waits_for_a_slow_disk_before_ending_the_machine,
        a_sandbox_closed_while_it_syncs_hears_its_guest_sync,
        a_sandbox_s_disk_copied_as_it_writes_or_parked_is_whole_with_what_was_written,
        a_machine_paused_past_the_silence_bound_runs_on,
        a_sandbox_s_writable_layer_is_as_large_as_asked,
        a_resized_sandbox_boots_so_with_its_disk_grown_and_is_kept_so,
        a_sandbox_whose_disk_fails_to_grow_boots_on_it_as_it_was,
        a_sandbox_s_disk_is_made_whole_by_the_embedder_before_it_is_grown,
        a_sandbox_s_args_are_what_it_was_made_with_as_last_resized,
        a_sandbox_without_a_network_reaches_nothing_off_its_machine,
        a_sandbox_s_egress_policy_is_held_at_its_gateway,
        a_sandbox_s_published_ports_carry_megabytes_each_way,
        a_sandbox_s_port_on_local_is_reached_while_it_is_taken,
        a_sandbox_s_iptables_adds_the_rules_a_container_engine_does,
        a_sandbox_bridges_a_network_namespace_as_a_container_engine_does,
        the_embedder_decides_and_hears_of_each_flow_to_the_internet,
        a_sandbox_of_an_image_on_glibc_runs_its_programs_under_its_config,
        a_sandbox_stands_in_its_image_s_working_directory_where_no_layer_has_it,
        a_sandbox_whose_working_directory_cannot_be_made_stands_in_the_root,
        an_image_s_working_directory_under_a_volume_is_made_in_the_volume,
        a_build_s_run_stands_in_its_image_s_working_directory_or_fails,
        a_sandbox_s_machine_has_the_cpus_and_memory_asked_for,
        a_guest_whose_memory_reaches_past_4_gib_sets_aside_no_bounce_buffer,
        a_sandbox_s_sync_flushes_its_disk,
        a_machine_holds_its_own_lock_on_the_sandbox_disk,
        a_sandbox_s_disk_is_mounted_once,
        a_signal_ends_a_job_with_every_process_it_started,
        a_job_given_no_input_reads_its_end,
        sandboxes_made_at_once_each_run_their_own,
        a_sandbox_closed_twice_at_once_ends_once,
        a_kept_sandbox_is_known_again_past_its_server_parked_with_what_it_wrote,
        a_kept_sandbox_whose_machine_ends_on_its_own_has_exited_past_its_server,
        a_kept_sandbox_whose_making_is_cut_short_leaves_nothing,
        a_sandbox_is_made_under_an_id_given_it,
        a_sandbox_kept_beyond_its_machine_takes_its_disk_and_volumes_while_it_runs,
        a_machine_that_did_not_start_tells_why_without_this_host_s_paths,
        a_sandbox_sees_a_file_replaced_through_the_volume_it_mounts,
        a_volume_two_sandboxes_mount_is_shared_and_held_until_both_go,
        a_volume_s_requests_are_done_by_the_vcpu_that_asks_but_the_long_ones,
        a_sandbox_mounting_many_volumes_reaches_each,
        a_parked_sandbox_holds_its_volume_against_removal,
        a_volume_mounted_over_etc_is_left_without_a_resolver_file,
        an_anonymous_volume_takes_an_overlay_which_the_root_refuses,
        an_anonymous_volume_keeps_what_it_holds_as_the_rest_of_its_disk_does,
        an_anonymous_volume_is_mounted_in_order_with_the_named_ones,
        an_old_record_keeps_volumes_at_unchanged_image_aliases,
        an_old_record_keeps_direct_mounts_and_allows_repair,
        a_reopened_sandbox_skips_volumes_behind_a_new_symlink,
        a_source_added_while_parked_leaves_out_the_volume_at_its_path,
        a_volume_or_its_source_cannot_follow_a_symlink,
        a_sandbox_whose_anonymous_volume_cannot_be_mounted_is_refused,
        an_anonymous_volume_is_mounted_over_a_directory_of_a_read_only_volume,
        a_named_volume_blocked_on_the_first_boot_refuses_the_sandbox,
        a_named_volume_blocked_by_a_job_returns_after_the_path_is_cleared,
        a_sandbox_boots_without_an_anonymous_volume_whose_way_a_job_blocked,
        a_put_to_a_sandbox_s_file_answers_the_etag_of_the_file_it_wrote,
        a_patch_of_a_sandbox_s_file_is_not_allowed_and_leaves_it,
        of_two_conditional_writes_to_one_file_in_a_sandbox_one_lands,
        of_two_conditional_writes_to_a_mounted_volume_s_file_one_lands,
    ]);
    // The x86_64 kernels are seeded by their CPU.
    #[cfg(target_arch = "aarch64")]
    beside.extend(tests![a_guest_s_kernel_boots_seeded]);
    // Only a guest of KVM's polls.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    beside.extend(tests![
        an_idle_vcpu_polls_for_25_us_and_leaves_the_host_s_polling_on,
        an_idle_vcpu_keeps_the_tick_through_a_short_wait,
    ]);
    // A machine measures itself on Linux and macOS alone.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    beside.extend(tests![
        a_sandbox_s_machine_measures_itself_where_the_server_watches
    ]);
    // A guest is the host's architecture, and only an x86_64 one runs i386 programs.
    #[cfg(target_arch = "x86_64")]
    beside.extend(tests![a_32_bit_program_runs_in_an_x86_64_guest]);
    // The Windows guest kernel has no ACPI, so its guest halts rather than powers off, and is
    // ended only once it has been silent, as one that halts.
    if cfg!(not(windows)) {
        beside.extend(tests![
            a_guest_that_powers_itself_off_ends_its_machine_and_its_jobs
        ]);
    }
    // A Windows host keeps a volume's file's owner and mode in its extended attributes, and a macOS
    // host in an xattr. On a Linux host they are the host file's own: a server that does not run
    // as 1000:1000 needs CAP_CHOWN for the guest's `chown`, which GitHub's runners do not give
    // it, and the host's kernel clears the setuid bit when one without CAP_FSETID writes the file.
    if cfg!(not(target_os = "linux")) {
        beside.extend(tests![
            a_volume_s_file_emptied_by_a_write_keeps_its_owner_and_mode
        ]);
    }
    #[cfg(windows)]
    beside.extend(tests![
        a_volume_whose_attributes_are_in_streams_is_mounted_with_them
    ]);
    let filter = filter(env::args().skip(1));
    let chosen = |tests: Vec<(&'static str, Test)>| {
        let chosen = tests
            .into_iter()
            .filter(|(name, _)| (filter.as_deref()).is_none_or(|filter| name.contains(filter)));
        Mutex::new(chosen.collect::<Vec<_>>().into_iter())
    };
    let (alone, beside) = (chosen(alone), chosen(beside));
    let at_once = at_once();
    eprintln!("the tests that boot machines, {at_once} at once (VIRTX_MACHINE_TESTS_AT_ONCE)");
    let failed = AtomicUsize::new(0);
    // Each test on a thread named for it, which a panic names; the runtime's `block_on` is
    // called from each at once.
    let run_from = |queue: &Mutex<std::vec::IntoIter<(&'static str, Test)>>| loop {
        let Some((name, test)) = queue.lock().unwrap().next() else {
            return;
        };
        let started = Instant::now();
        let passed = std::thread::scope(|scope| {
            let thread = std::thread::Builder::new().name(name.to_owned());
            let ran = thread.spawn_scoped(scope, || {
                runtime.block_on(test(Home::new(&images, &scratch, name)))
            });
            ran.unwrap().join().is_ok()
        });
        let took = started.elapsed().as_secs_f64();
        let outcome = if passed { "ok" } else { "FAILED" };
        println!("test {name} ... {outcome} ({took:.1}s)");
        failed.fetch_add(usize::from(!passed), Ordering::SeqCst);
    };
    run_from(&alone);
    std::thread::scope(|scope| {
        for _ in 0..at_once {
            scope.spawn(|| run_from(&beside));
        }
    });
    let _ = std::fs::remove_dir_all(&scratch);
    if failed.into_inner() == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
