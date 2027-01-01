use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

use tokio::net::TcpStream;
use tokio::sync::oneshot;
use virtx_core::{
    ImageName, PortSide, PortSpec, SandboxCreateArgs, SandboxExecArgs, SandboxJob,
    SandboxJobEndReason, SandboxJobEntry, SandboxPort, SandboxResizeArgs, SandboxState,
};

use super::client_ports::{ClientPortTaker, ClientPorts};
use super::job::Written;
use super::record::Record;
use super::upper::Upper;
use super::{Error, Job};
use crate::backend::{Backing, Held, Stored, Wanted};
use crate::machine::wire::{CtrlResp, Sample, Taken};
use crate::{
    Digest, ImageHold, ImageStore, ImageStoreError, Machine, MachineConfig, MachineSpec,
    MachineVolume, Ports, Reference, Room, SandboxDisk, VolumeHold, VolumeStore,
};

/// A machine's size where a sandbox leaves it to the server.
pub const DEFAULT_VCPUS: u8 = 4;
pub const DEFAULT_MEMORY_MIB: u32 = 4096;
pub const DEFAULT_DISK_GIB: u32 = 2;
/// The least memory a sandbox is given: the kernel alone takes about 21 MiB.
const MIN_MEMORY_MIB: u32 = 64;

/// The most `disk_gib` a sandbox may ask for. Formatting a disk keeps 64 KiB of its bitmaps in
/// memory for each GiB.
const MAX_DISK_GIB: u32 = 1024;

/// The directory under a server's root its sandboxes keep what they make on the host in.
const SANDBOX: &str = "sandbox";

/// Under a home, where its machines keep the snapshots they are restored from.
const SNAPSHOTS: &str = "snapshots";

/// The directory beside the server's program its own programs for `/abin` are in, where each
/// one's `SKILL.md` is in that, and where what each one installs beside itself is: under
/// `install/<name>/`, at the paths it has in `/abin`.
const ABIN_HOST: &str = "abin";
const SKILLS: &str = "skills";
const SKILL: &str = "SKILL.md";
const INSTALL: &str = "install";

/// The most characters a port's label has.
const LABEL_MOST: usize = 128;
/// How long a guest has to say it has synced ([`Sandbox::sync`]).
const SYNC_WAIT: Duration = Duration::from_secs(5);

/// How many entries a job's log keeps before its end.
pub const LOG_LIMIT: usize = 100_000;

/// How many ended jobs a sandbox keeps, each with its log, for a client to read: past them, the
/// one that ended first is removed as another starts, as if its client had removed it. One that
/// runs is never removed so.
pub const KEEP_ENDED: usize = 100;

/// Remove from `jobs` the ones that ended first, leaving room for one more under `keep` ended.
fn keep_ended(jobs: &mut BTreeMap<String, Arc<Job>>, keep: usize) {
    let mut ended: Vec<(Instant, String)> = jobs
        .iter()
        .filter_map(|(id, job)| job.ended_at().map(|at| (at, id.clone())))
        .collect();
    if ended.len() < keep {
        return;
    }
    ended.sort();
    for (_, id) in &ended[..ended.len() + 1 - keep] {
        if let Some(job) = jobs.remove(id) {
            job.remove();
        }
    }
}

/// How long a sandbox is in use by nothing before its machine is stopped, where
/// `VIRTX_PARK_AFTER_MS` does not say: in milliseconds, `0` for never.
const PARK_AFTER: Duration = Duration::from_secs(5 * 60);

/// How long a sandbox is in use by nothing before its machine is stopped, `None` for never:
/// `VIRTX_PARK_AFTER_MS`, in milliseconds, or five minutes.
pub fn park_after() -> Option<Duration> {
    match std::env::var("VIRTX_PARK_AFTER_MS").map(|ms| ms.parse::<u64>()) {
        Ok(Ok(0)) => None,
        Ok(Ok(ms)) => Some(Duration::from_millis(ms)),
        _ => Some(PARK_AFTER),
    }
}

/// The signals a job is sent, by name, each numbered as Linux numbers it: its index, plus one.
const SIGNALS: [&str; 31] = [
    "SIGHUP",
    "SIGINT",
    "SIGQUIT",
    "SIGILL",
    "SIGTRAP",
    "SIGABRT",
    "SIGBUS",
    "SIGFPE",
    "SIGKILL",
    "SIGUSR1",
    "SIGSEGV",
    "SIGUSR2",
    "SIGPIPE",
    "SIGALRM",
    "SIGTERM",
    "SIGSTKFLT",
    "SIGCHLD",
    "SIGCONT",
    "SIGSTOP",
    "SIGTSTP",
    "SIGTTIN",
    "SIGTTOU",
    "SIGURG",
    "SIGXCPU",
    "SIGXFSZ",
    "SIGVTALRM",
    "SIGPROF",
    "SIGWINCH",
    "SIGIO",
    "SIGPWR",
    "SIGSYS",
];
pub(super) const SIGKILL: i32 = 9;

/// The signal `name`, such as `SIGTERM`, as Linux numbers it.
pub fn signal_number(name: &str) -> Option<i32> {
    let index = SIGNALS.iter().position(|signal| *signal == name)?;
    Some(index as i32 + 1)
}

/// A command sent to the machine and not yet answered, whether it was started with a stdin,
/// and who waits for its job.
type Starting = (Vec<String>, bool, oneshot::Sender<Result<Arc<Job>, String>>);

/// How a sandbox was made: by the `name:tag` it was made by, where it was made by one, and
/// when, as an RFC 3339 time in UTC.
#[derive(Clone, Debug)]
struct Made {
    tag: Option<String>,
    created_at: String,
}

impl Made {
    /// As `record`, sandbox `id`'s under `dir`, says, or, from a server before it kept when, made
    /// when `disk` was: the time then written into `record` on disk, so that it stays.
    fn of(record: &mut Record, dir: &Path, id: &str, disk: &Path) -> Made {
        if record.created_at.is_none() {
            record.created_at = Some(made_at(disk));
            if let Err(e) = record.write(dir, id) {
                eprintln!(
                    "sandbox {id}'s record under {} not written: {e}",
                    dir.display()
                );
            }
        }
        Made {
            tag: record.tag.clone(),
            created_at: record.created_at.clone().unwrap_or_default(),
        }
    }
}

/// Where a sandbox's machine is.
enum State {
    Up(Up),
    /// Stopped while the sandbox was in use by nothing, and booted again for what next needs
    /// it.
    Parked,
    /// Ended on its own, or with the sandbox: nothing boots it again.
    Exited,
}

/// A sandbox's machine while it is up, and what is held for it until it is down: dropped once
/// it is.
struct Up {
    machine: Arc<Machine>,
    /// When it came up: by the wall clock, and by one no one sets.
    since: (SystemTime, Instant),
    /// What the sandbox's backing holds for it, let go of before its room.
    _holding: Vec<Held>,
    /// The room it was given ([`Admission`](crate::Admission)).
    _room: Option<Room>,
    /// Each command sent to it and not yet answered, in the order sent, and who waits for its
    /// job: shared with what reads the machine, which answers them until the machine ends.
    starting: Arc<Mutex<VecDeque<Starting>>>,
    /// Who waits for its guest to say it has synced: shared with what reads the machine, which
    /// answers it even once the machine has been taken out of the state.
    synced: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    /// The last it measured of itself, where its server watches its usage.
    sampled: Option<Sample>,
}

/// A sandbox: a machine booted as it was made, again whenever it is needed after it was
/// [parked](Sandbox::idle) for want of use, and the processes run in it.
///
/// What it wrote is kept across its machine's stops, on the upper disk it made for itself, until
/// it is closed; what ran in it is not. One made to be kept is kept past its process too, with a
/// record beside its disk: [let go](Sandbox::leave) of as its server ends, it is known again,
/// parked, by the next server over its root ([`Sandbox::kept`]).
pub struct Sandbox {
    /// Its upper disk's name, and so its own.
    id: String,
    /// The name it was made with, which a server finds it again by.
    name: Option<String>,
    /// What it was made with, its image by digest, as large as it was last resized to.
    args: Mutex<SandboxCreateArgs>,
    /// The `name:tag` it was made by, where it was made by one, and when it was made, as an
    /// RFC 3339 time in UTC.
    tag: Option<String>,
    created_at: String,
    /// The root it was made under, which [`runs`](super::runs) names it by beside its id.
    root: PathBuf,
    /// Where its upper disk and its record are.
    dir: PathBuf,
    /// What is kept of it past its process, for one made so: `None` for one that goes with its
    /// process, and once it is closed.
    record: Mutex<Option<Record>>,
    /// The image it was made from, as the store names it, and held there for as long as the
    /// sandbox is.
    image: Digest,
    _held: ImageHold,
    /// The upper disk it made for itself, until it is closed.
    upper: Mutex<Option<Upper>>,
    /// The ports it was made with, on either side, as asked for again: what each is for, with
    /// no `url`, which is its server's.
    ports_opened: Vec<SandboxPort>,
    /// The programs it was made with, by name, and the directory its machines show them from,
    /// until it is closed.
    abins: Vec<String>,
    abin: Mutex<Option<Abin>>,
    /// Its volumes, held against removal for each of its machines and between them, until it
    /// is closed.
    volume_holds: Mutex<Vec<VolumeHold>>,
    /// Each volume it mounts that is kept under a name, by it, and whether read-only.
    mounted: Vec<(String, bool)>,
    /// Where its disk and volumes are kept beyond this machine, if anywhere.
    backing: Backing,
    /// What each of its machines boots, as large as it was last [resized](Sandbox::resize) to,
    /// and the process each runs as.
    config: Mutex<MachineConfig>,
    vm: Vec<OsString>,
    /// How large its upper disk is to be, in GiB: grown to it as its machine next boots.
    disk_gib: AtomicU32,
    state: Mutex<State>,
    /// Why a job that runs as it ends is ended, once it is closed or let go of.
    ended_for: Mutex<Option<SandboxJobEndReason>>,
    /// The first close or leave decides whether to keep the disk. Other callers
    /// wait for the same shutdown, including the release of the disk.
    ending: Once,
    /// Held while its machine boots or stops, so one does at a time.
    turn: tokio::sync::Mutex<()>,
    /// Its jobs, by id, until each is removed.
    jobs: Mutex<BTreeMap<String, Arc<Job>>>,
    /// Whether the embedder's disks served its disk to its last machine: `None` until one has
    /// booted in this process.
    served: Mutex<Option<bool>>,
    /// Where its machine's ports are reached.
    ports: Ports,
    /// The relay its machines reach its client's ports through, where it was made with any.
    client_ports: Option<ClientPorts>,
    /// How long it is in use by nothing before its machine is parked, `None` for never, and
    /// whether that is watched for, from its first boot on.
    park_after: Option<Duration>,
    watching: AtomicBool,
    /// When it was made, or a job in it or an [`Activity`] on it last ended.
    used: Mutex<Instant>,
    /// How many [`Activity`]s are under way.
    active: AtomicUsize,
    /// What a conditional write to its files holds as it lands (see [`Files`](crate::Files)).
    writing: Arc<tokio::sync::Mutex<()>>,
}

impl Sandbox {
    /// Refuse `args` where a sandbox cannot be made of them whatever is here: what
    /// [`create`](Sandbox::create) refuses before it starts anything, but for its image and
    /// volumes, which it looks for. `vm` is the program its machines run as, beside which its
    /// abins are.
    pub fn check(args: &SandboxCreateArgs, vm: &[OsString]) -> Result<(), Error> {
        if let Some(name) = args.name.as_deref().filter(|name| !crate::is_name(name)) {
            return Err(Error::Invalid(format!(
                "name: {name:?} is not a sandbox's name: letters, digits, '.', '_' and '-', not \
                 starting with '.' or '-', 128 at most"
            )));
        }
        let mut given = HashSet::new();
        if let Some(spec) =
            (args.ports.iter()).find(|spec| spec.port == 0 || !given.insert((spec.on, spec.port)))
        {
            return Err(Error::Invalid(format!(
                "ports: {} is not a port, or is given twice on one side",
                spec.port
            )));
        }
        if let Some(spec) = args.ports.iter().find(|spec| {
            spec.label
                .as_ref()
                .is_some_and(|label| label.chars().count() > LABEL_MOST)
        }) {
            return Err(Error::Invalid(format!(
                "ports: {}'s label is past {LABEL_MOST} characters",
                spec.port
            )));
        }
        let mut at = BTreeSet::<String>::new();
        for volume in &args.volumes {
            let why = match crate::mount_point(&volume.path) {
                Err(why) => why,
                Ok(_) if volume.volume.is_none() && volume.readonly => {
                    "it starts empty, and read-only nothing could write to it"
                }
                // A volume here would hide the guest's own filesystems.
                Ok(path)
                    if ["/proc", "/sys", "/dev"].iter().any(|kernel| {
                        path.strip_prefix(kernel)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    }) =>
                {
                    "none is at or under /proc, /sys or /dev"
                }
                Ok(mut path) => {
                    // With a trailing slash, /data/ sorts just before its children and
                    // cannot match /database/. Only the first path at or after it matters.
                    path.push('/');
                    match at.range(path.clone()..).next() {
                        Some(other) if other == &path => "another volume is there",
                        Some(other) if other.starts_with(&path) => {
                            "would hide an earlier volume: mount the parent first"
                        }
                        _ => {
                            at.insert(path);
                            continue;
                        }
                    }
                }
            };
            return Err(Error::Invalid(format!(
                "volumes: {} at {}: {why}",
                volume.volume.as_deref().unwrap_or("an anonymous volume"),
                volume.path
            )));
        }
        check_size(args.vcpus, args.memory_mib, args.disk_gib)?;
        if args.gpu_memory_mib == Some(0) {
            return Err(Error::Invalid(
                "gpu_memory_mib: 0 is a machine nothing runs on".into(),
            ));
        }
        if let Some(policy) = &args.egress_policy {
            if !args.network {
                return Err(Error::Invalid(
                    "egress_policy: a policy is of a network, and this sandbox has none".into(),
                ));
            }
            crate::machine::check_egress(policy)
                .map_err(|e| Error::Invalid(format!("egress_policy: {e}")))?;
        }
        let gpu = args.gpu.unwrap_or(false);
        if gpu && !cfg!(feature = "gpu") {
            return Err(Error::Unsupported(
                "this server was built without a GPU".into(),
            ));
        }
        if args.gpu_memory_mib.is_some() && !gpu {
            return Err(Error::Invalid(
                "gpu_memory_mib: a size is of a GPU, and this sandbox has none".into(),
            ));
        }
        // The programs are those beside the one its machines run as, as `cargo xtask install`
        // and a release put them there.
        let programs = vm.first().and_then(|program| Path::new(program).parent());
        let programs = programs.map(|dir| dir.join(ABIN_HOST)).unwrap_or_default();
        // Every name for being given twice before any for being here, so that a list refused
        // for itself is refused whatever this server has.
        let mut given = HashSet::new();
        if let Some(name) = args.abins.iter().find(|name| !given.insert(*name)) {
            return Err(Error::Invalid(format!("abins: `{name}` is given twice")));
        }
        for name in &args.abins {
            let mut parts = Path::new(name).components();
            let plain = matches!(
                (parts.next(), parts.next()),
                (Some(Component::Normal(part)), None) if part == name.as_str()
            );
            if name.starts_with('.') || !plain || !programs.join(name).is_file() {
                return Err(Error::Invalid(format!(
                    "abins: this server has no program called `{name}`"
                )));
            }
        }

        Ok(())
    }

    /// Whether a sandbox under `root` has, has made or keeps `id`: its disk or its record is
    /// there.
    pub fn is_under(root: &Path, id: &str) -> bool {
        let dir = root.join(SANDBOX);
        dir.join(format!("{id}.ext4")).exists() || Record::path(&dir, id).exists()
    }

    /// An id for a sandbox to be [made](Sandbox::create) under, as one is picked: none under
    /// `root` has it, nor is it `taken`.
    pub fn free_id(root: &Path, taken: impl Fn(&str) -> bool) -> String {
        pick(|id| Sandbox::is_under(root, id) || taken(id))
    }

    /// Boot a sandbox as `args` asks, of what `images` and `volumes` hold, writing over its
    /// image to an upper disk it makes under `root`, by running `vm` as its machine's process
    /// (see [`Machine::start`]). Its machine is stopped once the sandbox has been in use by
    /// nothing for `park_after`.
    ///
    /// It is made under `id` where one is given -- letters, digits, `_` and `-`, the first a
    /// letter or digit, 64 at most -- and refused [`Exists`](Error::Exists) for one a sandbox
    /// under `root` has, has made or keeps; under an id it picks otherwise.
    ///
    /// `kept`, it is kept past this process: its record is written once it has booted, and a
    /// making cut short before then leaves nothing. Otherwise it goes with this process.
    ///
    /// Where `backing` has a backend, its image is [wanted](crate::StorageBackend::want) and its
    /// volumes [brought up](crate::StorageBackend::bring_up) before it is made, and its disk is
    /// [made](crate::StorageBackend::made) there before its machine first boots -- and removed
    /// from there again where its making fails after.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        images: &ImageStore,
        root: &Path,
        volumes: &VolumeStore,
        args: &SandboxCreateArgs,
        vm: Vec<OsString>,
        park_after: Option<Duration>,
        id: Option<&str>,
        kept: bool,
        backing: &Backing,
    ) -> Result<Arc<Sandbox>, Error> {
        if let Some(id) = id {
            if !is_id(id) {
                return Err(Error::Invalid(format!(
                    "id: {id:?} is not a sandbox's id: letters, digits, '_' and '-', the first a \
                     letter or digit, 64 at most"
                )));
            }
            if Sandbox::is_under(root, id) {
                return Err(exists(id));
            }
        }
        Sandbox::check(args, &vm)?;
        check_host_size(args.vcpus, args.memory_mib, host_size())?;

        // Room for its machine before anything of it is made, held for its first boot.
        let room = crate::admit(&machine_spec(args))?;
        let backend = backing.get();
        let digest = match &args.image {
            ImageName::Tag { tag } => {
                let reference: Reference = tag
                    .parse()
                    .map_err(|e| Error::Invalid(format!("{tag}: {e}")))?;
                if let Some(backend) = backend {
                    backend
                        .want(Wanted::Tag(&reference))
                        .await
                        .map_err(failed)?;
                }
                images.get_tag(&reference)?.ok_or_else(|| {
                    Error::NotFound(format!("no image here is tagged {tag}: pull it first"))
                })?
            }
            ImageName::Digest { digest } => {
                let digest = digest
                    .parse::<Digest>()
                    .map_err(|e| Error::Invalid(format!("{digest}: {e}")))?;
                if let Some(backend) = backend {
                    backend.want(Wanted::Image(&digest)).await.map_err(failed)?;
                }
                // A registry's digest names the image pulled or pushed as it.
                images.get_image_origin(&digest)?.unwrap_or(digest)
            }
        };
        if let Some(backend) = backend {
            for named in args
                .volumes
                .iter()
                .filter_map(|asked| asked.volume.as_ref())
            {
                backend.bring_up(Stored::Volume(named)).await?;
            }
        }
        let made = Made {
            tag: match &args.image {
                ImageName::Tag { tag } => Some(tag.clone()),
                ImageName::Digest { .. } => None,
            },
            created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        };
        // What it boots as every time: the image by the digest it boots now.
        let mut args = args.clone();
        args.image = ImageName::Digest {
            digest: digest.to_string(),
        };
        let (images, root, volumes, asked) = (
            images.clone(),
            root.to_owned(),
            volumes.clone(),
            args.clone(),
        );
        let record_made = made.clone();
        let backed = backing.clone();
        let id = id.map(str::to_owned);
        let built = move || {
            // Its disk under the id given it, which the check above may have raced.
            let upper = match id {
                Some(id) => {
                    let gib = asked.disk_gib.unwrap_or(DEFAULT_DISK_GIB);
                    let upper = Upper::create(&root.join(SANDBOX), &id, gib)?;
                    Some(upper.ok_or_else(|| exists(&id))?)
                }
                None => None,
            };
            Sandbox::build(
                &images,
                &root,
                &volumes,
                &asked,
                digest,
                made,
                vm,
                park_after,
                (upper, None),
                backed,
            )
        };
        let sandbox = Arc::new(tokio::task::spawn_blocking(built).await??);
        if let Some(backend) = backend {
            let size = u64::from(args.disk_gib.unwrap_or(DEFAULT_DISK_GIB)) << 30;
            if let Err(e) = backend.made(Stored::Disk(&sandbox.id), size).await {
                let closed = Arc::clone(&sandbox);
                tokio::task::spawn_blocking(move || closed.close()).await?;
                return Err(e.into());
            }
        }
        let made = async {
            sandbox.wake_in(Some(room)).await?;
            match kept {
                true => sandbox.keep(Record {
                    args,
                    strict_mount_paths: true,
                    tag: record_made.tag,
                    created_at: Some(record_made.created_at),
                    exited: false,
                    jobs: Vec::new(),
                }),
                false => Ok(()),
            }
        };
        if let Err(e) = made.await {
            let closed = Arc::clone(&sandbox);
            tokio::task::spawn_blocking(move || closed.close()).await?;
            if let Some(backend) = backend {
                let _ = backend.remove(Stored::Disk(&sandbox.id)).await;
            }
            return Err(e);
        }
        Ok(sandbox)
    }

    /// The sandbox `args` makes, of image `digest`, as `made` says it was made, parked: over the
    /// upper disk `kept` gives, where it gives one, and otherwise over one it makes; exited where
    /// the record `kept` gives says so. Blocking work: merging the image's layers' metadata, and
    /// formatting an upper disk.
    #[allow(clippy::too_many_arguments)]
    fn build(
        images: &ImageStore,
        root: &Path,
        volumes: &VolumeStore,
        args: &SandboxCreateArgs,
        digest: Digest,
        made: Made,
        vm: Vec<OsString>,
        park_after: Option<Duration>,
        kept: (Option<Upper>, Option<Record>),
        backing: Backing,
    ) -> Result<Sandbox, Error> {
        let (upper, record) = kept;
        let missing = || Error::NotFound(format!("no image here is {digest}"));
        let held_image = images.hold_image(&digest).map_err(|e| match e {
            ImageStoreError::Missing(_) => missing(),
            e => e.into(),
        })?;
        let (image, layers) = images.get_image(&digest)?.ok_or_else(missing)?;

        let mut volume_holds = Vec::new();
        let mut points = crate::MountPoints::default();
        let volumes = args
            .volumes
            .iter()
            .map(|asked| {
                // An anonymous one is no volume of the store's: its machine's disk holds it.
                let volume = asked
                    .volume
                    .as_ref()
                    .map(|name| volumes.open(name))
                    .transpose()?;
                if record.is_none() {
                    points
                        .reserve(&asked.path, volume.as_ref())
                        .map_err(|why| {
                            Error::Invalid(format!(
                                "volumes: {} at {}: {why}",
                                asked.volume.as_deref().unwrap_or("an anonymous volume"),
                                asked.path
                            ))
                        })?;
                }
                let path = match volume {
                    Some(volume) => {
                        volume_holds.push(volume.hold()?);
                        Some(volume.path().to_owned())
                    }
                    None => None,
                };
                Ok(MachineVolume {
                    path,
                    at: asked.path.clone(),
                    read_only: asked.readonly,
                })
            })
            .collect::<Result<_, Error>>()?;

        let rootfs = images.insert_rootfs(&layers)?;
        let dir = root.join(SANDBOX);
        let upper = match upper {
            Some(upper) => upper,
            None => {
                let gib = args.disk_gib.unwrap_or(DEFAULT_DISK_GIB);
                loop {
                    if let Some(upper) = Upper::create(&dir, &pick(|_| false), gib)? {
                        break upper;
                    }
                }
            }
        };
        let abin = match args.abins.is_empty() {
            true => None,
            false => {
                let programs = vm.first().and_then(|program| Path::new(program).parent());
                let programs = programs.map(|dir| dir.join(ABIN_HOST)).unwrap_or_default();
                Some(Abin::create(&Abin::dir(root), &programs, &args.abins)?)
            }
        };

        let on = |side| (args.ports.iter()).filter(move |spec: &&PortSpec| spec.on == side);
        let local: Vec<u16> = on(PortSide::Local).map(|spec| spec.port).collect();
        let client_ports = match local.is_empty() {
            true => None,
            false => Some(ClientPorts::open(&local)?),
        };
        let config = MachineConfig {
            rootfs,
            config: image.config().clone().unwrap_or_default(),
            upper: upper.path.clone(),
            spec: machine_spec(args),
            volumes,
            legacy_mount_paths: record
                .as_ref()
                .is_some_and(|record| !record.strict_mount_paths),
            abin: abin.as_ref().map(|abin| abin.dir.clone()),
            ports: on(PortSide::Sandbox).map(|spec| spec.port).collect(),
            client_ports: client_ports.as_ref().map(|ports| ports.relay().clone()),
            // Set as each of its machines boots ([`Sandbox::wake`]).
            sandbox_disk: None,
            snapshots: Some(root.join(SNAPSHOTS)),
            // Set as each of its machines boots ([`Sandbox::wake`]).
            samples: None,
        };
        let disk_gib = args.disk_gib.unwrap_or(DEFAULT_DISK_GIB);
        let exited = record.as_ref().is_some_and(|record| record.exited);
        let jobs = record.iter().flat_map(|record| record.jobs.iter().cloned());
        let jobs = jobs.map(|job| (job.id.clone(), Job::kept(job))).collect();
        Ok(Sandbox {
            id: upper.id.clone(),
            name: args.name.clone(),
            args: Mutex::new(args.clone()),
            tag: made.tag,
            created_at: made.created_at,
            root: root.to_owned(),
            dir,
            record: Mutex::new(record),
            image: digest,
            _held: held_image,
            ports_opened: args
                .ports
                .iter()
                .map(|spec| SandboxPort {
                    port: spec.port,
                    on: spec.on,
                    url: None,
                    label: spec.label.clone(),
                })
                .collect(),
            abins: args.abins.clone(),
            upper: Mutex::new(Some(upper)),
            abin: Mutex::new(abin),
            volume_holds: Mutex::new(volume_holds),
            mounted: (args.volumes.iter())
                .filter_map(|asked| Some((asked.volume.clone()?, asked.readonly)))
                .collect(),
            backing,
            config: Mutex::new(config),
            vm,
            disk_gib: AtomicU32::new(disk_gib),
            state: Mutex::new(match exited {
                true => State::Exited,
                false => State::Parked,
            }),
            ended_for: Mutex::new(None),
            ending: Once::new(),
            turn: tokio::sync::Mutex::new(()),
            jobs: Mutex::new(jobs),
            served: Mutex::default(),
            ports: Ports::default(),
            client_ports,
            park_after,
            watching: AtomicBool::new(false),
            used: Mutex::new(Instant::now()),
            active: AtomicUsize::new(0),
            writing: Arc::default(),
        })
    }

    /// What it is named by, which no other sandbox over the same root has while it is there.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The name it was made with, if any.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// What it was made with: its `image` the digest it boots, and its `vcpus`, `memory_mib` and
    /// `disk_gib` as it was last [resized](Sandbox::resize) to, where it was.
    pub fn args(&self) -> SandboxCreateArgs {
        self.args.lock().unwrap().clone()
    }

    /// When its machine came up, while it is up; `None` while it is parked or has exited.
    pub fn up_since(&self) -> Option<SystemTime> {
        match &*self.state.lock().unwrap() {
            State::Up(up) => Some(up.since.0),
            _ => None,
        }
    }

    /// What its machine last measured of itself, while it is up and has measured a window, where
    /// its server [watches](crate::usage::watch) its usage; `None` otherwise. A machine that cannot
    /// read its host says no other until it can, so the last may be old: its `at_ms` says when it
    /// was measured.
    pub fn usage(&self) -> Option<Sample> {
        match &*self.state.lock().unwrap() {
            State::Up(up) => up.sampled,
            _ => None,
        }
    }

    /// The sandbox for its server to answer, each port with what it is for and how it is reached
    /// but no `url`, which is the server's to give.
    pub fn answer(&self) -> virtx_core::Sandbox {
        let state = match &*self.state.lock().unwrap() {
            State::Up(_) => SandboxState::Up,
            State::Parked => SandboxState::Parked,
            State::Exited => SandboxState::Exited,
        };
        let spec = self.config.lock().unwrap().spec.clone();
        virtx_core::Sandbox {
            id: self.id.clone(),
            name: self.name.clone(),
            image: self.image.to_string(),
            tag: self.tag.clone(),
            running: state != SandboxState::Exited,
            state,
            vcpus: Some(spec.vcpus),
            memory_mib: Some(spec.ram_mib),
            disk_gib: Some(self.disk_gib.load(Ordering::Relaxed)),
            created_at: Some(self.created_at.clone()),
            ports: self.ports_opened.clone(),
            abins: self.abins.clone(),
            error: None,
        }
    }

    /// Keep it past this process as `record` says: written beside its upper disk, which is
    /// left for the next process over its root from now on.
    fn keep(&self, record: Record) -> Result<(), Error> {
        let mut kept = self.record.lock().unwrap();
        let mut upper = self.upper.lock().unwrap();
        let upper = upper.as_mut().ok_or(Error::Ended)?;
        record
            .write(&self.dir, &self.id)
            .map_err(|source| Error::Io {
                context: format!("writing sandbox {}'s record", self.id),
                source,
            })?;
        upper.kept = true;
        *kept = Some(record);
        Ok(())
    }

    /// Write its jobs as they are now into its record, for one kept past its process: a server
    /// started again over its root knows each, and each that runs now as ended by the restart.
    fn keep_jobs(&self) {
        let jobs = self.jobs();
        if let Some(record) = &mut *self.record.lock().unwrap() {
            record.jobs = jobs;
            if let Err(e) = record.write(&self.dir, &self.id) {
                eprintln!("sandbox {}'s jobs not kept: {e}", self.id);
            }
        }
    }

    /// Start a process in it as `args` says, beside whatever else runs there: with a stdin to
    /// [write](Sandbox::write_stdin) if it asks for one, and killed once its `timeout_ms` runs out.
    pub async fn exec(self: &Arc<Self>, args: SandboxExecArgs) -> Result<Arc<Job>, Error> {
        let SandboxExecArgs {
            cmd,
            stdin,
            timeout_ms,
            env,
            cwd,
        } = args;
        let timeout = timeout_ms.map(Duration::from_millis);
        // In use until the job runs, which keeps it in use from there.
        let _activity = self.activity();
        let machine = self.wake().await?;
        let (waiter, started) = oneshot::channel();
        // Its machine's own, which go with it: a command sent to one gone is never answered.
        let starting = match &*self.state.lock().unwrap() {
            State::Up(up) if Arc::ptr_eq(&up.machine, &machine) => Arc::clone(&up.starting),
            _ => return Err(Error::Ended),
        };
        {
            let mut starting = starting.lock().unwrap();
            machine.exec(cmd.clone(), stdin, env, cwd)?;
            starting.push_back((cmd, stdin, waiter));
        }
        drop(starting);
        let job = started
            .await
            .map_err(|_| Error::Ended)?
            .map_err(Error::NotStarted)?;
        if let Some(timeout) = timeout {
            let (sandbox, job) = (Arc::downgrade(self), Arc::clone(&job));
            tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                if let Some(sandbox) = sandbox.upgrade() {
                    let _ = sandbox.kill(&job, SandboxJobEndReason::Timeout);
                }
            });
        }
        Ok(job)
    }

    /// Its jobs as they are now, in the order of their ids.
    pub fn jobs(&self) -> Vec<SandboxJob> {
        let jobs = self.jobs.lock().unwrap();
        jobs.values().map(|job| job.get()).collect()
    }

    pub fn job(&self, id: &str) -> Result<Arc<Job>, Error> {
        let jobs = self.jobs.lock().unwrap();
        jobs.get(id)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("no job here has the id {id}")))
    }

    /// Kill the job `id` if it runs, ending it as cancelled, and remove it: what reads its log
    /// reads on to that end.
    pub fn remove_job(&self, id: &str) -> Result<(), Error> {
        let removed = self.jobs.lock().unwrap().remove(id);
        let job = removed.ok_or_else(|| Error::NotFound(format!("no job here has the id {id}")))?;
        self.kill(&job, SandboxJobEndReason::Cancelled)?;
        job.cut(SandboxJobEndReason::Cancelled);
        job.remove();
        self.keep_jobs();
        Ok(())
    }

    /// Send the job `id` `signal`, as [`signal_number`] numbers it.
    pub fn signal(&self, id: &str, signal: i32) -> Result<(), Error> {
        let (pid, running) = self.job(id)?.pid();
        // A job that runs keeps the machine it runs in up.
        let machine = self.up().filter(|_| running);
        let machine = machine.ok_or(Error::JobEnded("the job has ended"))?;
        machine.signal(pid, signal)?;
        Ok(())
    }

    /// Write `data` to the stdin of the job `id`, started with one, and close it if `eof`:
    /// answered once it is in the process's stdin, which takes a pipe's worth before the process
    /// reads any, so a job that does not read holds the writer back once that is full. A write
    /// its process closed its stdin under part-way is [`StdinCut`](Error::StdinCut), saying how
    /// much went in. One the guest holds no room for, as when writes given up on while the
    /// process did not read are still waiting, is [`StdinFull`](Error::StdinFull): not taken,
    /// `eof` and all, and taken when sent again once the process reads.
    pub async fn write_stdin(&self, id: &str, data: String, eof: bool) -> Result<(), Error> {
        let ended = || {
            Error::JobEnded(
                "the job has ended, or its stdin is closed, or it was started without one",
            )
        };
        let job = self.job(id)?;
        let (pid, running) = job.pid();
        // A job that runs keeps the machine it runs in up.
        let machine = self.up().filter(|_| running).ok_or_else(ended)?;
        let of = data.len() as u64;
        let send = |seq| Ok(machine.write_stdin(pid, seq, data, eof)?);
        match job.write_stdin(eof, send).await? {
            Some(Written {
                taken: Taken::Whole,
                ..
            }) => Ok(()),
            Some(Written {
                taken: Taken::Full, ..
            }) => Err(Error::StdinFull),
            Some(Written { bytes, .. }) if bytes > 0 => Err(Error::StdinCut { bytes, of }),
            _ => Err(ended()),
        }
    }

    /// Its machine, booted again if it was parked, to ask of its files. The caller holds an
    /// [`Activity`] for as long as it asks, so the machine is not parked under it.
    pub async fn machine(self: &Arc<Self>) -> Result<Arc<Machine>, Error> {
        self.wake().await
    }

    /// A connection to `port` in its machine. Refused while no machine runs, as a port nothing
    /// listens on is: a parked one is not booted for it, since nothing would listen there.
    pub async fn connect(&self, port: u16) -> io::Result<TcpStream> {
        self.ports.connect(port).await
    }

    /// A taker of its port `port` on local, beside any others, until it drops: each connection a
    /// process in it makes to the port goes to one of its takers, and one to a port with none is
    /// refused. Refused [`NotFound`](Error::NotFound) for a port it was not made with.
    pub fn take_client_port(&self, port: u16) -> Result<ClientPortTaker, Error> {
        match &self.client_ports {
            Some(ports) => ports.take(port),
            None => Err(Error::NotFound(format!(
                "this sandbox was made with no port {port} on local"
            ))),
        }
    }

    /// Something done with it from outside, such as a connection through a port or a request
    /// to its files: the sandbox is in use until it drops.
    pub fn activity(self: &Arc<Self>) -> Activity {
        self.active.fetch_add(1, Ordering::Relaxed);
        Activity(Arc::clone(self))
    }

    /// What a conditional write to its files holds first as it lands (see
    /// [`Files`](crate::Files)).
    pub(crate) fn writing(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.writing
    }

    /// Each volume it mounts: where in the guest, spelled as the guest is given it, and the
    /// volume's own directory, of one kept on this host and mounted writable.
    pub(crate) fn mounts(&self) -> Vec<(String, Option<PathBuf>)> {
        self.config
            .lock()
            .unwrap()
            .volumes
            .iter()
            .filter_map(|mount| {
                let dir = mount.path.clone().filter(|_| !mount.read_only);
                Some((crate::mount_point(&mount.at).ok()?, dir))
            })
            .collect()
    }

    /// How long it has been in use by nothing: no job running and no [`Activity`] under way.
    /// `None` while it is in use.
    pub fn idle(&self) -> Option<Duration> {
        let running = self.jobs.lock().unwrap().values().any(|job| job.pid().1);
        if running || self.active.load(Ordering::Relaxed) > 0 {
            return None;
        }
        Some(self.used.lock().unwrap().elapsed())
    }

    /// Resize it as `args` says, answered as it is to be: its vCPUs and memory those its
    /// machine boots with from its next boot on, and its upper disk grown as its machine next
    /// boots. A disk is never shrunk: a size under what it is on the host is refused, and one
    /// down to it taken, so a grow asked for and not yet done can be taken back. A machine is
    /// the size it booted with: one up whose vCPUs or memory change is parked now if nothing
    /// uses it, and refused [`InUse`](Error::InUse) if something does; one whose disk alone
    /// grows is left up, and boots with it after its next park. One kept past its process keeps
    /// its size in its record.
    pub async fn resize(
        self: &Arc<Self>,
        args: &SandboxResizeArgs,
    ) -> Result<virtx_core::Sandbox, Error> {
        check_size(args.vcpus, args.memory_mib, args.disk_gib)?;
        check_host_size(args.vcpus, args.memory_mib, host_size())?;
        // Not booted meanwhile, nor parked.
        let _turn = self.turn.lock().await;
        if matches!(*self.state.lock().unwrap(), State::Exited) {
            return Err(Error::Ended);
        }
        let spec = self.config.lock().unwrap().spec.clone();
        let disk_gib = self.disk_gib.load(Ordering::Relaxed);
        let on_host = match &*self.upper.lock().unwrap() {
            Some(upper) => upper.gib()?,
            None => disk_gib,
        };
        if args.disk_gib.is_some_and(|gib| gib < on_host) {
            return Err(Error::Invalid(format!(
                "disk_gib: a disk is grown, never shrunk -- it is {on_host} GiB"
            )));
        }
        let vcpus = args.vcpus.unwrap_or(spec.vcpus);
        let memory_mib = args.memory_mib.unwrap_or(spec.ram_mib);
        let disk_gib = args.disk_gib.unwrap_or(disk_gib);
        // A disk alone is grown at its next boot, whenever that is, and so parks nothing.
        if (vcpus, memory_mib) != (spec.vcpus, spec.ram_mib) {
            self.park_under_turn(Some(Duration::ZERO)).await?;
        }
        let mut resized_args = self.args.lock().unwrap().clone();
        resized_args.vcpus = Some(vcpus);
        resized_args.memory_mib = Some(memory_mib);
        resized_args.disk_gib = Some(disk_gib);
        if let Some(record) = &mut *self.record.lock().unwrap() {
            let mut resized = record.clone();
            resized.args = resized_args.clone();
            resized
                .write(&self.dir, &self.id)
                .map_err(|source| Error::Io {
                    context: format!("writing sandbox {}'s record", self.id),
                    source,
                })?;
            *record = resized;
        }
        {
            let mut config = self.config.lock().unwrap();
            config.spec.vcpus = vcpus;
            config.spec.ram_mib = memory_mib;
        }
        self.disk_gib.store(disk_gib, Ordering::Relaxed);
        *self.args.lock().unwrap() = resized_args;
        Ok(self.answer())
    }

    /// Have its guest put what it has written on its disk, so that the disk's file holds it:
    /// `true` once the guest says it has, `false` if it has not within 5 s. A parked machine's
    /// disk holds what it wrote already. Refused once its machine has exited or it is closed.
    pub async fn sync(&self) -> Result<bool, Error> {
        // Its machine neither boots nor stops meanwhile.
        let _turn = self.turn.lock().await;
        let machine = match &*self.state.lock().unwrap() {
            State::Up(up) => Arc::clone(&up.machine),
            State::Parked => return Ok(true),
            State::Exited => return Err(Error::Ended),
        };
        self.synced_by(&machine).await
    }

    /// `machine`, its own, synced as [`sync`](Self::sync) says, its turn held.
    async fn synced_by(&self, machine: &Arc<Machine>) -> Result<bool, Error> {
        let (told, synced) = oneshot::channel();
        match &mut *self.state.lock().unwrap() {
            State::Up(up) if Arc::ptr_eq(&up.machine, machine) => {
                *up.synced.lock().unwrap() = Some(told);
            }
            _ => return Err(Error::Ended),
        }
        machine.sync()?;
        let synced = tokio::time::timeout(SYNC_WAIT, synced).await;
        Ok(matches!(synced, Ok(Ok(()))))
    }

    /// A copy of its disk at `to`, whole, replacing what is there: [synced](Self::sync) first
    /// if its machine runs, and the machine paused while the disk is copied -- at once where the
    /// host's filesystem clones files (APFS, Btrfs, XFS made with reflink), else for as long as
    /// reading and writing it takes. A guest that has not synced within 5 s is copied as it is,
    /// which its journal makes whole. A parked machine's disk is copied as it was left.
    ///
    /// For a disk that is its file alone: one the embedder's disks serve its machine
    /// ([`Disks::serve`](crate::disks::Disks::serve)) is theirs to copy, and refused here, as is
    /// one of an embedder's not yet booted in this process. Refused once its machine has exited
    /// or it is closed.
    pub async fn copy_disk(&self, to: &Path) -> Result<(), Error> {
        // Its machine neither boots nor stops meanwhile, nor its disk goes.
        let _turn = self.turn.lock().await;
        let machine = match &*self.state.lock().unwrap() {
            State::Up(up) => Some(Arc::clone(&up.machine)),
            State::Parked => None,
            State::Exited => return Err(Error::Ended),
        };
        let from = match &*self.upper.lock().unwrap() {
            Some(upper) => upper.path.clone(),
            None => return Err(Error::Ended),
        };
        let served = *self.served.lock().unwrap();
        if served.unwrap_or_else(crate::disks::embedded) {
            return Err(Error::Unsupported(format!(
                "sandbox {}'s disk is the embedder's to copy, not a file alone",
                self.id
            )));
        }
        if let Some(machine) = &machine {
            self.synced_by(machine).await?;
        }
        let to = to.to_owned();
        tokio::task::spawn_blocking(move || {
            let _idle = machine
                .is_none()
                .then(|| super::upper::idle(&from))
                .transpose()?;
            let _paused = machine.as_deref().map(Machine::pause).transpose()?;
            super::upper::copy(&from, &to).map_err(|source| Error::Io {
                context: format!("copying {} to {}", from.display(), to.display()),
                source,
            })
        })
        .await?
    }

    /// Stop its machine for good, end and remove every job in it, as cancelling each does, and
    /// delete its upper disk, with its record if it is kept. Blocks while the guest shuts down,
    /// and so must not be called on an async runtime's thread.
    pub fn close(&self) {
        self.ending.call_once(|| self.end(false));
    }

    /// Let go of it as its server ends: its machine stopped as parking stops it, every job in
    /// it ended, and nothing booting it again in this process. One kept past its process is
    /// left with what it wrote for the next server over its root ([`Sandbox::kept`]), its jobs
    /// that ran ended `restarted`; one not kept is deleted, as [`close`](Sandbox::close)
    /// deletes it. Blocks as `close` does.
    pub fn leave(&self) {
        self.ending.call_once(|| self.end(true));
    }

    /// Stop its machine for good, and end and remove every job in it; its upper disk deleted,
    /// or left where it is kept and `leaving`. A job that runs ends as `restarted` where the
    /// sandbox is kept past its server, and as `sandbox_deleted` where it is deleted.
    fn end(&self, leaving: bool) {
        let reason = match leaving && self.record.lock().unwrap().is_some() {
            true => SandboxJobEndReason::Restarted,
            false => SandboxJobEndReason::SandboxDeleted,
        };
        *self.ended_for.lock().unwrap() = Some(reason.clone());
        let state = std::mem::replace(&mut *self.state.lock().unwrap(), State::Exited);
        // A park or a boot under way finishes first, so its machine is down by the time this
        // returns: one being parked has synced, and one booting is stopped by `wake`, which
        // finds the sandbox closed.
        let _turn = self.turn.blocking_lock();
        // Taken first, so that nothing its machine's stopping ends -- its exit, a job killed
        // with it -- is written into it: a job that runs now is kept as one that ran.
        let record = self.record.lock().unwrap().take();
        if let State::Up(up) = state {
            up.machine.stop();
            self.went_down(&up);
        }
        // Its machine down, and its disk and volumes still here: the backend's to keep now.
        self.volume_holds.lock().unwrap().clear();
        if let Some(mut upper) = self.upper.lock().unwrap().take() {
            upper.kept = leaving && record.is_some();
        }
        drop(self.abin.lock().unwrap().take());
        if let Some(ports) = &self.client_ports {
            ports.close();
        }
        for job in std::mem::take(&mut *self.jobs.lock().unwrap()).into_values() {
            job.cut(reason.clone());
            job.remove();
        }
    }

    /// Its machine, booting one if it is parked.
    async fn wake(self: &Arc<Self>) -> Result<Arc<Machine>, Error> {
        self.wake_in(None).await
    }

    /// Its machine, booting one if it is parked in the room `given`, where it is given --
    /// asked for as its sandbox is made -- and otherwise in room asked for now.
    async fn wake_in(self: &Arc<Self>, given: Option<Option<Room>>) -> Result<Arc<Machine>, Error> {
        let _turn = self.turn.lock().await;
        match &*self.state.lock().unwrap() {
            State::Up(up) => return Ok(Arc::clone(&up.machine)),
            State::Exited => return Err(Error::Ended),
            State::Parked => {}
        }
        // Room for it first, so a machine there is none for is never started.
        let config = self.config.lock().unwrap().clone();
        let reopening = given.is_none();
        let mut room = match given {
            Some(room) => room,
            None => crate::admit(&config.spec)?,
        };
        let idle = if reopening {
            let path = config.upper.clone();
            Some(tokio::task::spawn_blocking(move || super::upper::idle(&path)).await??)
        } else {
            None
        };
        // Its disk and each volume it writes held here, brought up to what is kept, and each
        // volume it only reads brought up, where they are kept beyond this machine: what is
        // held, held until its machine is down.
        let mut holding = Vec::new();
        if let Some(backend) = self.backing.get() {
            holding.push(backend.take(Stored::Disk(&self.id)).await?);
            for (volume, readonly) in &self.mounted {
                match readonly {
                    true => backend.bring_up(Stored::Volume(volume)).await?,
                    false => holding.push(backend.take(Stored::Volume(volume)).await?),
                }
            }
        }
        // Booting is blocking work, until the guest takes commands: its disk grown first to as
        // large as it was last resized to. A grow that fails leaves the disk as it was, which it
        // boots on, to be grown at a later boot.
        let mut config = config;
        let vm = self.vm.clone();
        let (booting, gib) = (Arc::clone(self), self.disk_gib.load(Ordering::Relaxed));
        let machine = tokio::task::spawn_blocking(move || {
            if let Some(upper) = &*booting.upper.lock().unwrap()
                && let Err(e) = upper.grow(gib)
            {
                eprintln!("sandbox {}'s disk not grown to {gib} GiB: {e}", booting.id);
            }
            // What its disk, as grown, is fetched from while its machine runs, if the
            // embedder's disks say, held with the machine.
            let served = crate::disks::disks()
                .serve(&config.upper)
                .map_err(|e| Error::Io {
                    context: format!("serving the disk of sandbox {}", booting.id),
                    source: e,
                })?;
            let (source, held) = served.unzip();
            *booting.served.lock().unwrap() = Some(source.is_some());
            config.sandbox_disk = Some(SandboxDisk { source });
            config.spec.outward = crate::outward::given(&booting.root);
            config.samples = crate::usage::wanted()
                .map(|window| u64::try_from(window.as_millis()).unwrap_or(u64::MAX));
            // The machine takes this lock itself before opening the disk.
            drop(idle);
            Ok::<_, Error>((Machine::boot(config, &vm, reopening)?, held))
        });
        let (machine, held) = machine.await??;
        let machine = Arc::new(machine.holding(held));
        let starting = Arc::default();
        let synced = Arc::default();
        let closed = {
            let mut state = self.state.lock().unwrap();
            let closed = matches!(*state, State::Exited);
            if !closed {
                let since = (SystemTime::now(), Instant::now());
                *state = State::Up(Up {
                    machine: Arc::clone(&machine),
                    since,
                    _holding: std::mem::take(&mut holding),
                    _room: room.take(),
                    starting: Arc::clone(&starting),
                    synced: Arc::clone(&synced),
                    sampled: None,
                });
                // Told while the state is held, so its going down, however soon, is told after.
                super::runs::up(&self.id, &self.root, since.0);
            }
            closed
        };
        // Closed while it booted: what booted goes with it, and then what was held for it.
        if closed {
            tokio::task::spawn_blocking(move || machine.stop()).await?;
            drop((holding, room));
            return Err(Error::Ended);
        }
        let (reading, read) = (Arc::clone(self), Arc::clone(&machine));
        std::thread::spawn(move || reading.read(&read, &starting, &synced));
        if let Some(after) = self.park_after
            && !self.watching.swap(true, Ordering::Relaxed)
        {
            tokio::spawn(park_when_idle(Arc::downgrade(self), after));
        }
        Ok(machine)
    }

    /// Its machine parked now, unless it is in use: refused [`InUse`](Error::InUse) then, and
    /// [`Ended`](Error::Ended) once it is closed. Its machine stopped with what the guest wrote
    /// on its upper disk, to boot again for what next needs it. Nothing is done to one whose
    /// machine is not up.
    pub async fn park(&self) -> Result<(), Error> {
        self.park_if(Some(Duration::ZERO)).await
    }

    /// Its machine parked now, whatever uses it: what runs in it ends, as cancelling each job
    /// does, and what reaches it is cut off -- for a server whose sandbox may run no more.
    pub async fn park_anyway(&self) {
        let _ = self.park_if(None).await;
    }

    /// Whether its machine is up now.
    pub fn is_up(&self) -> bool {
        self.up().is_some()
    }

    /// When it was made, or a job in it or an [`Activity`] on it last ended.
    pub fn last_used(&self) -> SystemTime {
        SystemTime::now() - self.used.lock().unwrap().elapsed()
    }

    /// Stop its machine if it has been in use by nothing for `unused_for`, or at once,
    /// whatever uses it, for `None`: to boot again when it is next needed. Answered under its
    /// turn, from what was done: [`InUse`](Error::InUse) where it was in use and left up,
    /// [`Ended`](Error::Ended) where it is closed, and `Ok` where it was parked, is not up, or
    /// has been unused for less than `unused_for`.
    async fn park_if(&self, unused_for: Option<Duration>) -> Result<(), Error> {
        let _turn = self.turn.lock().await;
        self.park_under_turn(unused_for).await
    }

    /// [`park_if`](Self::park_if), called under its turn.
    async fn park_under_turn(&self, unused_for: Option<Duration>) -> Result<(), Error> {
        let idle = self.idle();
        let up = {
            let mut state = self.state.lock().unwrap();
            match &*state {
                State::Up(..) => {}
                State::Parked => return Ok(()),
                State::Exited => return Err(Error::Ended),
            }
            if let Some(after) = unused_for {
                match idle {
                    None => {
                        return Err(Error::InUse(format!(
                            "sandbox {} is in use: a job runs in it, or it is reached",
                            self.id
                        )));
                    }
                    Some(idle) if idle < after => return Ok(()),
                    Some(_) => {}
                }
            }
            let State::Up(up) = std::mem::replace(&mut *state, State::Parked) else {
                unreachable!("up, as matched under the same lock")
            };
            up
        };
        // What was held for it is let go of once it is down.
        let machine = Arc::clone(&up.machine);
        let _ = tokio::task::spawn_blocking(move || machine.stop()).await;
        self.went_down(&up);
        Ok(())
    }

    /// `up` told down, once its machine is: called by whatever took it out of [`State::Up`],
    /// and before another can boot -- a park and a close hold the turn while they do -- so that
    /// each machine's going down is told once and in its order.
    fn went_down(&self, up: &Up) {
        let (started, since) = up.since;
        super::runs::down(&self.id, &self.root, started, since);
    }

    /// Its machine while one runs.
    fn up(&self) -> Option<Arc<Machine>> {
        match &*self.state.lock().unwrap() {
            State::Up(up) => Some(Arc::clone(&up.machine)),
            _ => None,
        }
    }

    /// Kill `job` if it runs, for `reason`.
    fn kill(&self, job: &Job, reason: SandboxJobEndReason) -> Result<(), Error> {
        let (pid, running) = job.pid();
        if let Some(machine) = self.up().filter(|_| running) {
            job.killing(reason);
            machine.signal(pid, SIGKILL)?;
        }
        Ok(())
    }

    /// What `machine` says, until it ends: each command's pid, as the job its waiter gets, and
    /// each job's output and end.
    fn read(
        &self,
        machine: &Arc<Machine>,
        starting: &Mutex<VecDeque<Starting>>,
        synced: &Mutex<Option<oneshot::Sender<()>>>,
    ) {
        let _published = self.ports.publish(machine.published.clone());
        let mut running = HashMap::new();
        while let Some(message) = machine.recv() {
            match message {
                CtrlResp::Started(started) => {
                    let Some((cmd, stdin, waiter)) = starting.lock().unwrap().pop_front() else {
                        continue;
                    };
                    let started = started.map(|pid| {
                        let mut jobs = self.jobs.lock().unwrap();
                        keep_ended(&mut jobs, KEEP_ENDED);
                        let id = pick(|id| jobs.contains_key(id));
                        let job = Job::started(id.clone(), pid, cmd, stdin);
                        jobs.insert(id, Arc::clone(&job));
                        running.insert(pid, Arc::clone(&job));
                        job
                    });
                    self.keep_jobs();
                    let _ = waiter.send(started);
                }
                CtrlResp::Stdout { id, line } => {
                    if let Some(job) = running.get(&id) {
                        job.write(SandboxJobEntry::Stdout(line));
                    }
                }
                CtrlResp::Stderr { id, line } => {
                    if let Some(job) = running.get(&id) {
                        job.write(SandboxJobEntry::Stderr(line));
                    }
                }
                CtrlResp::Exited { id, code, oom } => {
                    if let Some(job) = running.remove(&id) {
                        job.end(code, oom);
                        *self.used.lock().unwrap() = Instant::now();
                        self.keep_jobs();
                    }
                }
                CtrlResp::Written {
                    id,
                    seq,
                    bytes,
                    taken,
                } => {
                    if let Some(job) = running.get(&id) {
                        job.written(seq, Written { bytes, taken });
                    }
                }
                CtrlResp::Synced => {
                    if let Some(told) = synced.lock().unwrap().take() {
                        let _ = told.send(());
                    }
                }
                CtrlResp::Told(message) => crate::outward::told(&self.id, &self.root, message),
                // Kept and heard only of the sandbox's machine while it is up, so none of a
                // machine parked or closed, or of one before it, is.
                CtrlResp::Sampled(sample) => {
                    if let State::Up(up) = &mut *self.state.lock().unwrap()
                        && Arc::ptr_eq(&up.machine, machine)
                    {
                        up.sampled = Some(sample);
                        crate::usage::sampled(&self.id, &self.root, sample);
                    }
                }
                CtrlResp::Ready(_)
                | CtrlResp::Log { .. }
                | CtrlResp::ShutdownSynced
                | CtrlResp::Pong
                | CtrlResp::Memory { .. }
                | CtrlResp::MountRefused { .. }
                | CtrlResp::Waiting => {}
            }
        }
        // Gone, and what ran in it with it: killed, as far as anything in it can tell. Parked,
        // closed or let go of, it was taken out of its state under them, for the reason `end`
        // gave where it was ended; otherwise it ended on its own, and nothing boots it again.
        let exited = {
            let mut state = self.state.lock().unwrap();
            match &*state {
                State::Up(up) if Arc::ptr_eq(&up.machine, machine) => {
                    Some(std::mem::replace(&mut *state, State::Exited))
                }
                _ => None,
            }
        };
        // What was held for it let go of, since it is down, and whoever waits on it with it.
        let exited = match exited {
            Some(State::Up(up)) => {
                self.went_down(&up);
                true
            }
            _ => false,
        };
        // Kept so, past its process, before any job is seen to end: a server started again
        // knows it exited.
        if exited && let Some(record) = &mut *self.record.lock().unwrap() {
            record.exited = true;
            if let Err(e) = record.write(&self.dir, &self.id) {
                eprintln!("sandbox {}'s exit not kept: {e}", self.id);
            }
        }
        // A command it did not answer never will be.
        starting.lock().unwrap().clear();
        let reason = match exited {
            true => SandboxJobEndReason::VmExited,
            false => self
                .ended_for
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(SandboxJobEndReason::SandboxDeleted),
        };
        for job in running.into_values() {
            job.cut(reason.clone());
        }
        self.keep_jobs();
    }
}

/// Park `sandbox`'s machine each time it has been in use by nothing for `after`, until the
/// sandbox goes or its machine has exited.
async fn park_when_idle(sandbox: std::sync::Weak<Sandbox>, after: Duration) {
    let mut wait = after;
    loop {
        tokio::time::sleep(wait).await;
        let Some(sandbox) = sandbox.upgrade() else {
            return;
        };
        if matches!(*sandbox.state.lock().unwrap(), State::Exited) {
            return;
        }
        wait = match sandbox.idle() {
            Some(idle) if idle >= after => {
                let _ = sandbox.park_if(Some(after)).await;
                after
            }
            Some(idle) => after - idle,
            None => after,
        };
    }
}

/// Something done with a sandbox from outside, counted until it drops: a sandbox with one is
/// in use, whatever its jobs do.
pub struct Activity(Arc<Sandbox>);

impl Activity {
    pub fn sandbox(&self) -> &Arc<Sandbox> {
        &self.0
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        *self.0.used.lock().unwrap() = Instant::now();
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The directory a sandbox made with [`abins`](SandboxCreateArgs::abins) shows at `/abin`: each
/// program it named, its `SKILL.md` under `skills/`, and what it installs beside itself, linked
/// from the server's own.
///
/// One is shared, read-only, by every sandbox made with the same programs as they stand: `<key>/`
/// in `<root>/sandbox/abin/`, keyed by the programs' names, sizes and times, so that only the
/// first copies them where a link cannot be made. Each sandbox holds `<key>.lock` shared for as
/// long as it shows one, and [`Abin::sweep`] deletes those none holds.
struct Abin {
    dir: PathBuf,
    _held: File,
}

impl Abin {
    fn dir(root: &Path) -> PathBuf {
        root.join(SANDBOX).join(ABIN_HOST)
    }

    /// The one in `dir` of `names`, each a program in `programs`, the `SKILL.md` of each that
    /// has one, and what each installs: made, when no sandbox has made it yet.
    fn create(dir: &Path, programs: &Path, names: &[String]) -> Result<Abin, Error> {
        let io = |context: String| move |source| Error::Io { context, source };
        // Each file as `(where it is in programs, where it goes in /abin)`.
        let mut files = Vec::new();
        for program in names {
            files.push((PathBuf::from(program), PathBuf::from(program)));
            let skill = Path::new(SKILLS).join(program).join(SKILL);
            if programs.join(&skill).is_file() {
                files.push((skill.clone(), skill));
            }
            let installed = Path::new(INSTALL).join(program);
            let mut found = Vec::new();
            installs(programs, &installed, &mut found).map_err(io(format!(
                "reading {}",
                programs.join(&installed).display()
            )))?;
            for file in found {
                let to = file.strip_prefix(&installed).unwrap_or(&file).to_path_buf();
                files.push((file, to));
            }
        }
        files.sort();
        // Two of them at one path in /abin would be one linked over the other.
        let mut at = HashSet::new();
        if let Some((_, to)) = files.iter().find(|(_, to)| !at.insert(to)) {
            return Err(Error::Invalid(format!(
                "abins: more than one of them has {} in /abin",
                to.display()
            )));
        }
        let mut key = Sha256::new();
        key.update(programs.as_os_str().as_encoded_bytes());
        for (file, _) in &files {
            let from = programs.join(file);
            let meta = fs::metadata(&from).map_err(io(format!("reading {}", from.display())))?;
            let time = meta.modified().ok();
            let time = time.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
            key.update([0]);
            key.update(file.as_os_str().as_encoded_bytes());
            key.update(meta.len().to_le_bytes());
            key.update(time.unwrap_or_default().as_nanos().to_le_bytes());
        }
        let key = format!("{:x}", key.finalize())[..16].to_owned();

        fs::create_dir_all(dir).map_err(io(format!("making {}", dir.display())))?;
        let lock = dir.join(format!("{key}.lock"));
        let held = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .map_err(io(format!("opening {}", lock.display())))?;
        // Waited for: a sweep holds it alone only while it deletes.
        held.lock_shared()
            .map_err(io(format!("locking {}", lock.display())))?;
        let made = dir.join(&key);
        if !made.is_dir() {
            // Filled under a name of its own, so that no sandbox shows one half made.
            let name = pick(|name| dir.join(format!("{key}.{name}")).exists());
            let part = dir.join(format!("{key}.{name}"));
            let filled = files
                .iter()
                .try_for_each(|(from, to)| link(&programs.join(from), &part.join(to)))
                .and_then(|()| {
                    fs::rename(&part, &made).map_err(|source| Error::Io {
                        context: format!("placing {}", made.display()),
                        source,
                    })
                });
            // Placed by another sandbox meanwhile, where the rename failed for that.
            if filled.is_err() {
                let _ = fs::remove_dir_all(&part);
                if !made.is_dir() {
                    filled?;
                }
            }
        }
        Ok(Abin {
            dir: made,
            _held: held,
        })
    }

    /// Delete each one in `dir` no sandbox holds, with what was being filled for it.
    fn sweep(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for lock in entries.flatten().map(|entry| entry.path()) {
            if lock.extension().is_none_or(|e| e != "lock") {
                continue;
            }
            let (Ok(file), Some(key)) = (File::open(&lock), lock.file_stem()) else {
                continue;
            };
            if file.try_lock().is_err() {
                continue;
            }
            let key = key.to_string_lossy();
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for made in entries.flatten().map(|entry| entry.path()) {
                let name = made.file_name().unwrap_or_default().to_string_lossy();
                let ours =
                    name == *key || name.strip_prefix(&*key).is_some_and(|n| n.starts_with('.'));
                if ours && made.is_dir() {
                    let _ = fs::remove_dir_all(&made);
                }
            }
            // The lock itself stays: one waiting for it holds what it opened, not a new one.
        }
    }
}

/// Each file under `programs/dir`, as a path relative to `programs`; none when there is no
/// such directory.
fn installs(programs: &Path, dir: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let entries = match fs::read_dir(programs.join(dir)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = dir.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            installs(programs, &path, found)?;
        } else {
            found.push(path);
        }
    }
    Ok(())
}

/// `from` at `to`, making its directory: a hard link, or a copy where `to` cannot be one, such
/// as on another filesystem.
fn link(from: &Path, to: &Path) -> Result<(), Error> {
    let io = |context: String| move |source| Error::Io { context, source };
    let parent = to.parent().unwrap_or(to);
    fs::create_dir_all(parent).map_err(io(format!("making {}", parent.display())))?;
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to).map_err(io(format!("copying {}", from.display())))?;
    }
    Ok(())
}

impl Sandbox {
    /// Delete what sandboxes made under `root` by processes that have since ended left, but
    /// those kept past their process: a server that was killed closed none of its own.
    pub fn sweep(root: &Path) {
        Upper::sweep(&root.join(SANDBOX));
        Abin::sweep(&Abin::dir(root));
    }

    /// Delete the snapshots under `root` its machines, each a process of `vm`, no longer need:
    /// those none can be restored from, those none has been restored from for a day, and the
    /// least lately used past what a home's may hold. A snapshot taken does the same.
    pub fn sweep_snapshots(root: &Path, vm: &[OsString]) {
        let host = vm
            .first()
            .and_then(|program| crate::machine::snapshot::host(Path::new(program)));
        crate::machine::snapshot::sweep(&root.join(SNAPSHOTS), host.as_deref());
    }

    /// Each sandbox kept under `root` past the process that made it or last knew it, that no
    /// other process knows now, known again here: parked, or exited where its machine ended
    /// on its own, with its jobs, each that ran then ended `restarted`, and booted again as [`create`](Sandbox::create) says
    /// for the next that needs it. What sandboxes not kept left is deleted first, as
    /// [`sweep`](Sandbox::sweep) deletes it. One that cannot be known again -- its record not
    /// read, or its image, a volume or an abin of it gone -- is [`Unknown`], its disk and
    /// record held where they are until it is removed. Each takes what `backing` has as it next
    /// needs it. Blocking work, as making one is.
    pub fn kept(
        images: &ImageStore,
        root: &Path,
        volumes: &VolumeStore,
        vm: Vec<OsString>,
        park_after: Option<Duration>,
        backing: &Backing,
    ) -> Kept {
        let dir = root.join(SANDBOX);
        Upper::sweep(&dir);
        let mut kept = Kept::default();
        for upper in Upper::kept(&dir) {
            let id = upper.id.clone();
            let mut read = Record::read(&dir, &id);
            let made = match &mut read {
                Ok(record) => Made::of(record, &dir, &id, &upper.path),
                Err(_) => Made {
                    tag: None,
                    created_at: made_at(&upper.path),
                },
            };
            let record = read.as_ref().ok().cloned();
            let known = read.and_then(|record| {
                let digest = record.image()?;
                let made = made.clone();
                let (args, kept) = (record.args.clone(), (Some(upper), Some(record)));
                let (vm, backing) = (vm.clone(), backing.clone());
                Sandbox::build(
                    images, root, volumes, &args, digest, made, vm, park_after, kept, backing,
                )
            });
            match known {
                Ok(sandbox) => kept.known.push(Arc::new(sandbox)),
                Err(e) => {
                    eprintln!("sandbox {id} under {} not known again: {e}", dir.display());
                    // Let go as the sandbox not made was dropped, kept; held again here.
                    if let Some(upper) = Upper::kept_one(&dir, &id) {
                        kept.unknown.push(Unknown {
                            id,
                            record,
                            made,
                            why: e.told(),
                            upper,
                        });
                    }
                }
            }
        }
        Abin::sweep(&Abin::dir(root));
        kept
    }

    /// Sandbox `id`, kept under `root` with its record and its disk as a server leaves them --
    /// one that [let it go](Sandbox::leave), on this machine or another, or a backup's -- known
    /// here as [`kept`](Sandbox::kept) knows each: parked, or exited where its record says so,
    /// with its jobs, each that ran then ended `restarted`. Where `backing` has a backend, its
    /// image is [wanted](crate::StorageBackend::want) and its volumes
    /// [brought up](crate::StorageBackend::bring_up) first. Refused
    /// [`NotFound`](Error::NotFound) where no sandbox `id` is kept there or another process has
    /// it, and as making it is where it cannot be known: its disk and record are left as they
    /// are then.
    #[allow(clippy::too_many_arguments)]
    pub async fn take_in(
        images: &ImageStore,
        root: &Path,
        volumes: &VolumeStore,
        vm: Vec<OsString>,
        park_after: Option<Duration>,
        backing: &Backing,
        id: &str,
    ) -> Result<Arc<Sandbox>, Error> {
        if !crate::is_name(id) {
            return Err(Error::Invalid(format!("{id:?} is not a sandbox's id")));
        }
        let dir = root.join(SANDBOX);
        let upper = Upper::kept_one(&dir, id).ok_or_else(|| {
            Error::NotFound(format!(
                "no sandbox {id} is kept here, or another server has it"
            ))
        })?;
        let mut record = Record::read(&dir, id)?;
        let digest = record.image()?;
        if let Some(backend) = backing.get() {
            backend.want(Wanted::Image(&digest)).await.map_err(failed)?;
            for named in (record.args.volumes.iter()).filter_map(|asked| asked.volume.as_ref()) {
                backend.bring_up(Stored::Volume(named)).await?;
            }
        }
        let (images, root, volumes) = (images.clone(), root.to_owned(), volumes.clone());
        let backing = backing.clone();
        let id = id.to_owned();
        let built = move || {
            let made = Made::of(&mut record, &dir, &id, &upper.path);
            let args = record.args.clone();
            let kept = (Some(upper), Some(record));
            Sandbox::build(
                &images, &root, &volumes, &args, digest, made, vm, park_after, kept, backing,
            )
        };
        Ok(Arc::new(tokio::task::spawn_blocking(built).await??))
    }

    /// Whether a sandbox, of this process or another, lives under `root`: one holds an upper
    /// disk there from before its machine boots until it is closed, and one kept past its
    /// process lives there until it is closed.
    pub fn lives_under(root: &Path) -> bool {
        Upper::lives(&root.join(SANDBOX))
    }
}

/// What a server started again over a root knows of the sandboxes kept there
/// ([`Sandbox::kept`]).
#[derive(Default)]
pub struct Kept {
    /// Each known again, parked or exited.
    pub known: Vec<Arc<Sandbox>>,
    /// Each that could not be.
    pub unknown: Vec<Unknown>,
}

/// A sandbox kept under a root that a server started again over it could not know again: its
/// record not read, or its image, a volume or an abin of it gone. Its disk and record stay
/// held, and its root counted as lived in ([`Sandbox::lives_under`]), until it is
/// [removed](Unknown::remove); dropped, they are let go and kept for the next server.
#[derive(Debug)]
pub struct Unknown {
    id: String,
    /// Its record, where it reads.
    record: Option<Record>,
    made: Made,
    why: String,
    upper: Upper,
}

impl Unknown {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The name it was made with, as its record says, if it reads.
    pub fn name(&self) -> Option<&str> {
        self.record.as_ref()?.args.name.as_deref()
    }

    /// Why it could not be known again, without this host's paths: a failure on this host's
    /// files by its kind. The whole account, which can name them, went to this process's stderr
    /// as [`Sandbox::kept`] found it.
    pub fn why(&self) -> &str {
        &self.why
    }

    /// It as a sandbox is answered, `exited`, why in `error`, with no ports, since none is
    /// open: its image, tag and size as its record says, where it reads -- otherwise no image,
    /// no size, and made when its disk was.
    pub fn answer(&self) -> virtx_core::Sandbox {
        let args = self.record.as_ref().map(|record| &record.args);
        let image = args.and_then(|args| match &args.image {
            ImageName::Digest { digest } => Some(digest.clone()),
            ImageName::Tag { .. } => None,
        });
        let spec = args.map(machine_spec);
        virtx_core::Sandbox {
            id: self.id.clone(),
            name: self.name().map(str::to_owned),
            image: image.unwrap_or_default(),
            tag: self.made.tag.clone(),
            state: SandboxState::Exited,
            running: false,
            vcpus: spec.as_ref().map(|spec| spec.vcpus),
            memory_mib: spec.as_ref().map(|spec| spec.ram_mib),
            disk_gib: args.map(|args| args.disk_gib.unwrap_or(DEFAULT_DISK_GIB)),
            created_at: Some(self.made.created_at.clone()),
            ports: Vec::new(),
            abins: Vec::new(),
            error: Some(format!(
                "not known again since its server restarted: {}",
                self.why
            )),
        }
    }

    /// Delete its disk and record. Blocking work.
    pub fn remove(mut self) {
        self.upper.kept = false;
    }
}

/// `sandbox` as a `PATCH` answers it: with `up`, whether its VM is up now, for clients before
/// its `state`.
pub fn resize_answer(sandbox: &virtx_core::Sandbox) -> serde_json::Value {
    let mut answer = serde_json::to_value(sandbox).expect("a sandbox serializes");
    answer["up"] = (sandbox.state == SandboxState::Up).into();
    answer
}

/// When the file at `path` was made, as an RFC 3339 time in UTC: where the host keeps no such
/// time, when it was last written; the epoch where neither is read.
fn made_at(path: &Path) -> String {
    let metadata = fs::metadata(path);
    let at = metadata
        .and_then(|metadata| metadata.created().or_else(|_| metadata.modified()))
        .unwrap_or(UNIX_EPOCH);
    chrono::DateTime::<chrono::Utc>::from(at).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The host's logical CPUs and total physical memory, in MiB. Temporary
/// shortages are for Admission, which can ask the client to retry.
#[cfg(unix)]
fn host_size() -> (Option<u64>, Option<u64>) {
    let read = |key| {
        // SAFETY: sysconf takes only a configuration key.
        let value = unsafe { libc::sysconf(key) };
        u64::try_from(value).ok().filter(|n| *n != 0)
    };
    let memory =
        read(libc::_SC_PHYS_PAGES).and_then(|pages| pages.checked_mul(read(libc::_SC_PAGESIZE)?));
    (
        read(libc::_SC_NPROCESSORS_ONLN),
        memory.map(|bytes| bytes >> 20),
    )
}

#[cfg(windows)]
fn host_size() -> (Option<u64>, Option<u64>) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount};

    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the group selector covers all processors and the output has its size set.
    let (cpus, ok) = unsafe {
        (
            GetActiveProcessorCount(ALL_PROCESSOR_GROUPS),
            GlobalMemoryStatusEx(&mut status),
        )
    };
    (
        (cpus != 0).then_some(u64::from(cpus)),
        (ok != 0).then_some(status.ullTotalPhys >> 20),
    )
}

/// Refuse a size no machine is given: `0` of anything, memory under what a machine boots in,
/// and a disk over what a sandbox may have.
fn check_size(
    vcpus: Option<u8>,
    memory_mib: Option<u32>,
    disk_gib: Option<u32>,
) -> Result<(), Error> {
    match disk_gib {
        Some(0) => {
            return Err(Error::Invalid(
                "disk_gib: 0 is a disk nothing fits on".into(),
            ));
        }
        Some(gib) if gib > MAX_DISK_GIB => {
            return Err(Error::Invalid(format!(
                "disk_gib: {gib} is over the {MAX_DISK_GIB} a sandbox may have"
            )));
        }
        _ => {}
    }
    if vcpus == Some(0) {
        return Err(Error::Invalid(
            "vcpus: 0 is a machine nothing runs on".into(),
        ));
    }
    if let Some(mib) = memory_mib.filter(|mib| *mib < MIN_MEMORY_MIB) {
        return Err(Error::Invalid(format!(
            "memory_mib: {mib} is under the {MIN_MEMORY_MIB} a machine boots in"
        )));
    }
    Ok(())
}

/// The most CPUs the guest kernel runs, its `CONFIG_NR_CPUS`. It leaves any others unused.
const GUEST_CPUS: u64 = 16;

/// A package can be defined on a different host from the one that runs it.
/// Only check requests to make or resize a sandbox, and only limits the OS or
/// the guest kernel sets.
fn check_host_size(
    vcpus: Option<u8>,
    memory_mib: Option<u32>,
    (cpus, memory): (Option<u64>, Option<u64>),
) -> Result<(), Error> {
    let cpus = Some(cpus.map_or(GUEST_CPUS, |cpus| cpus.min(GUEST_CPUS)));
    for (field, asked, limit) in [
        ("vcpus", vcpus.map(u64::from), cpus),
        ("memory_mib", memory_mib.map(u64::from), memory),
    ] {
        if let (Some(n), Some(max)) = (asked, limit)
            && n > max
        {
            return Err(Error::Invalid(format!(
                "{field}: {n} is over this host's limit of {max}"
            )));
        }
    }
    Ok(())
}

/// The machine a sandbox made as `args` asks boots as, each time.
fn machine_spec(args: &SandboxCreateArgs) -> MachineSpec {
    MachineSpec {
        vcpus: args.vcpus.unwrap_or(DEFAULT_VCPUS),
        ram_mib: args.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
        gpu: args.gpu.unwrap_or(false),
        gpu_memory_mib: args.gpu_memory_mib,
        network: args.network,
        // The embedder's, asked as each of its machines boots ([`Sandbox::wake`]).
        outward: None,
        // The gateway's own filter, carried with the sandbox and reapplied on every boot.
        egress_policy: args.egress_policy.clone(),
    }
}

/// What a storage backend failed with, as making or booting a sandbox fails.
fn failed(e: anyhow::Error) -> Error {
    Error::Backend(crate::backend::Refusal::Failed(e))
}

/// Whether `id` can be a sandbox's id given it: a file's name under `sandbox/` that no suffix
/// there ends, letters, digits, `_` and `-`, the first a letter or digit, 64 at most.
fn is_id(id: &str) -> bool {
    id.len() <= 64
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The refusal of a sandbox asked for under `id`, which one here has, has made or keeps.
fn exists(id: &str) -> Error {
    Error::Exists(format!("a sandbox here has the id {id}"))
}

/// A name for what a client named nothing: eight hex digits for which `taken` is false.
fn pick(taken: impl Fn(&str) -> bool) -> String {
    loop {
        let name = format!("{:08x}", RandomState::new().build_hasher().finish() as u32);
        if !taken(&name) {
            return name;
        }
    }
}

#[cfg(test)]
mod tests {
    use virtx_core::{EgressPolicy, EgressTarget};

    use super::*;

    #[test]
    fn a_sandbox_can_ask_for_the_whole_host_but_no_more() {
        let host = (Some(8), Some(8192));
        let larger = (Some(64), Some(8192));
        check_host_size(Some(8), Some(8192), host).unwrap();
        check_host_size(Some(16), None, larger).unwrap();
        check_host_size(None, None, host).unwrap();
        check_host_size(Some(9), None, (None, Some(8192))).unwrap();
        for (cpus, memory, host, field, limit) in [
            (Some(9), None, host, "vcpus", 8),
            (Some(17), None, larger, "vcpus", 16),
            (Some(17), None, (None, None), "vcpus", 16),
            (None, Some(8193), host, "memory_mib", 8192),
        ] {
            let err = check_host_size(cpus, memory, host).unwrap_err();
            let Error::Invalid(message) = err else {
                panic!("{err}")
            };
            assert!(message.starts_with(field), "{message}");
            assert!(message.ends_with(&format!("limit of {limit}")), "{message}");
        }
    }

    #[test]
    fn an_egress_policy_is_refused_without_a_network_or_with_a_rule_that_does_not_read() {
        let refused = |args: &SandboxCreateArgs| match Sandbox::check(args, &[]) {
            Err(Error::Invalid(said)) => said,
            other => panic!("{other:?}"),
        };
        let allowed = EgressPolicy::new().allow(EgressTarget::Domain("example.com".into()));
        let held = SandboxCreateArgs::new("alpine:3.20").egress_policy(allowed.clone());
        assert!(Sandbox::check(&held, &[]).is_ok());
        let offline = SandboxCreateArgs {
            network: false,
            ..held.clone()
        };
        assert_eq!(
            refused(&offline),
            "egress_policy: a policy is of a network, and this sandbox has none"
        );
        let unread = held.egress_policy(allowed.deny(EgressTarget::Cidr("10.0.0.0/40".into())));
        assert_eq!(
            refused(&unread),
            r#"egress_policy: "10.0.0.0/40" is not a CIDR block: an address, `/`, and a prefix length"#
        );
    }

    #[test]
    fn the_ended_jobs_past_the_limit_go_the_first_ended_first_and_none_that_runs() {
        let job = |id: &str, ended: bool| {
            let job = Job::started(id.into(), 1, vec!["true".into()], false);
            if ended {
                job.end(0, false);
            }
            (id.to_owned(), job)
        };
        let mut jobs = BTreeMap::new();
        // Ended in the reverse of their ids' order, so that the order kept is the ends'.
        for i in (0..5).rev() {
            let (id, job) = job(&format!("e{i}"), true);
            jobs.insert(id, job);
            std::thread::sleep(Duration::from_millis(2));
        }
        let (id, running) = job("r", false);
        jobs.insert(id, running);
        // Room for one more under three ended: the three that ended first go.
        keep_ended(&mut jobs, 3);
        assert_eq!(jobs.keys().collect::<Vec<_>>(), ["e0", "e1", "r"]);
        keep_ended(&mut jobs, 10);
        assert_eq!(jobs.len(), 3, "under the limit, none goes");
    }

    #[test]
    fn an_abin_holds_the_programs_named_with_their_skills_shared_until_swept() {
        let host = tempfile::tempdir().unwrap();
        let programs = host.path().join(ABIN_HOST);
        fs::create_dir_all(programs.join(SKILLS).join("index")).unwrap();
        for program in ["index", "docread", "display"] {
            fs::write(programs.join(program), program).unwrap();
        }
        fs::write(programs.join(SKILLS).join("index").join(SKILL), "skill").unwrap();
        let installed = programs.join(INSTALL).join("docread").join(".models/tf");
        fs::create_dir_all(&installed).unwrap();
        fs::write(installed.join("model.onnx"), "model").unwrap();

        let dir = host.path().join("sandbox").join(ABIN_HOST);
        let names = ["index".to_string(), "display".to_string()];
        let abin = Abin::create(&dir, &programs, &names).unwrap();
        assert_eq!(fs::read(abin.dir.join("index")).unwrap(), b"index");
        assert_eq!(fs::read(abin.dir.join("display")).unwrap(), b"display");
        assert!(!abin.dir.join("docread").exists());
        assert!(!abin.dir.join(".models").exists());
        assert!(!abin.dir.join(INSTALL).exists());
        let skills = abin.dir.join(SKILLS);
        assert_eq!(
            fs::read(skills.join("index").join(SKILL)).unwrap(),
            b"skill"
        );
        assert!(!skills.join("display").exists());

        // What a program installs is beside it, at the path it installed it at.
        let docread = Abin::create(&dir, &programs, &["docread".to_string()]).unwrap();
        assert_eq!(
            fs::read(docread.dir.join(".models/tf/model.onnx")).unwrap(),
            b"model"
        );
        drop(docread);

        // And two programs that install one path are not shown together.
        let clash = programs.join(INSTALL).join("display").join(".models/tf");
        fs::create_dir_all(&clash).unwrap();
        fs::write(clash.join("model.onnx"), "other").unwrap();
        let both = ["docread".to_string(), "display".to_string()];
        assert!(matches!(
            Abin::create(&dir, &programs, &both),
            Err(Error::Invalid(_))
        ));
        fs::remove_dir_all(programs.join(INSTALL).join("display")).unwrap();

        let reversed = ["display".to_string(), "index".to_string()];
        let same = Abin::create(&dir, &programs, &reversed).unwrap();
        assert_eq!(same.dir, abin.dir, "the same programs share one");
        let other = Abin::create(&dir, &programs, &names[..1]).unwrap();
        assert_ne!(other.dir, abin.dir);

        let (made, other_made) = (abin.dir.clone(), other.dir.clone());
        drop((abin, other));
        Abin::sweep(&dir);
        assert!(made.is_dir(), "one a sandbox still holds stays");
        assert!(!other_made.exists());
        drop(same);
        Abin::sweep(&dir);
        assert!(!made.exists());
        assert!(programs.join("index").is_file(), "the server's own stay");
    }
}
