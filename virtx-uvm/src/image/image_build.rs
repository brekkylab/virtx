//! Building an image a [`Step`] at a time, over a base the caller has.
//!
//! A `RUN` is a machine booted over the image so far and an upper disk made empty for it,
//! running the command. What the command wrote is the overlay's upper directory on the
//! upper disk, which is a changeset already -- whiteouts and opaque directories included --
//! and becomes a layer as it is. A `COPY` is a layer made with no machine, of files uploaded
//! by the client. `ENV` and `WORKDIR` change only the config, which every later `RUN` runs under
//! and the image keeps.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use oci_spec::image::{
    ANNOTATION_BASE_IMAGE_DIGEST, ANNOTATION_BASE_IMAGE_NAME, Digest, HistoryBuilder,
    ImageConfiguration,
};
use virtx_core::Step;

use super::store::{self, Store};
use crate::fstree::{self, Entry, FsTree, Meta, Span};
use crate::machine::wire::CtrlResp;
use crate::machine::{self, Machine, MachineConfig, MachineSpec};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A command that did not exit 0.
    #[error("`{command}` exited with {code}")]
    Failed { command: String, code: i32 },

    #[error(transparent)]
    Store(#[from] store::Error),

    #[error(transparent)]
    Machine(#[from] machine::Error),

    #[error(transparent)]
    Fstree(#[from] fstree::Error),

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },

    /// A `COPY` whose source cannot be put in the image.
    #[error("COPY {from}: {why}")]
    Copy { from: String, why: String },

    /// Blocking work moved off the runtime that panicked or was cancelled.
    #[error("building a layer: {0}")]
    Join(#[from] tokio::task::JoinError),
}

pub type Result<T> = std::result::Result<T, Error>;

/// `image` marked as built on the image `name` -- the reference a recipe names it by -- which
/// is `digest` in the store it was built in: under the OCI's `base.name` and `base.digest`
/// labels, in place of any its base had.
pub fn based_on(image: &mut ImageConfiguration, name: &str, digest: &Digest) {
    let mut config = image.config().clone().unwrap_or_default();
    let mut labels = config.labels().clone().unwrap_or_default();
    labels.insert(ANNOTATION_BASE_IMAGE_NAME.into(), name.into());
    labels.insert(ANNOTATION_BASE_IMAGE_DIGEST.into(), digest.to_string());
    config.set_labels(Some(labels));
    image.set_config(Some(config));
}

/// Take the image of `layers` and `image`'s config one `step` further: an `ENV` or a
/// `WORKDIR` into the config, and what a `RUN` wrote or a `COPY` put onto `layers`, filed in
/// `store` -- nothing, for a command that wrote nothing.
///
/// A `RUN` runs through `/bin/sh -c`, in the config's working directory -- made if it is
/// not there -- and in a machine as `spec` says, spawned as `vm` (see [`Machine::start`]).
/// Each line it writes goes to `report`. One that exits with anything but 0, or whose working
/// directory cannot be made, is [`Error::Failed`], and changes nothing.
///
/// The step is kept in the image's history, as `docker history` reads it: its instruction as
/// `created_by`, and whether it added a layer. Not where the history did not already tell each
/// layer apart -- a base that kept none -- as it would then name the wrong ones. No time is
/// kept, so the same steps over the same base make the same image.
pub async fn build_step(
    store: &Store,
    image: &mut ImageConfiguration,
    layers: &mut Vec<Digest>,
    step: &Step,
    vm: &[OsString],
    spec: &MachineSpec,
    report: impl FnMut(String) + Send,
) -> Result<()> {
    build_step_with_secrets(
        store,
        image,
        layers,
        step,
        &BTreeMap::new(),
        (vm, spec),
        report,
    )
    .await
}

/// Like [`build_step`], with a build's secrets available only to the steps that
/// mount them. Such a step's output stays out of the build log.
pub async fn build_step_with_secrets(
    store: &Store,
    image: &mut ImageConfiguration,
    layers: &mut Vec<Digest>,
    step: &Step,
    secrets: &BTreeMap<String, String>,
    machine: (&[OsString], &MachineSpec),
    report: impl FnMut(String) + Send,
) -> Result<()> {
    let before = layers.len();
    step_further(store, image, layers, step, secrets, machine, report).await?;
    let layered = layers.len() > before;
    let mut history = image.history().clone().unwrap_or_default();
    let told = history
        .iter()
        .filter(|h| !h.empty_layer().unwrap_or(false))
        .count();
    if told + usize::from(layered) == layers.len() {
        history.push(
            HistoryBuilder::default()
                .created_by(step.to_string())
                .comment("virtx")
                .empty_layer(!layered)
                .build()
                .expect("every field is optional"),
        );
        image.set_history(Some(history));
    }
    Ok(())
}

async fn step_further(
    store: &Store,
    image: &mut ImageConfiguration,
    layers: &mut Vec<Digest>,
    step: &Step,
    secrets: &BTreeMap<String, String>,
    (vm, spec): (&[OsString], &MachineSpec),
    mut report: impl FnMut(String) + Send,
) -> Result<()> {
    let mut config = image.config().clone().unwrap_or_default();
    let mut files = BTreeMap::new();
    let command = match step {
        Step::Env { key, value } => {
            let mut env = config.env().clone().unwrap_or_default();
            env.retain(|var| var.split_once('=').map_or(var.as_str(), |(name, _)| name) != key);
            env.push(format!("{key}={value}"));
            config.set_env(Some(env));
            image.set_config(Some(config));
            return Ok(());
        }
        Step::Workdir(dir) => {
            config.set_working_dir(Some(under_workdir(&config, dir)));
            image.set_config(Some(config));
            return Ok(());
        }
        Step::Uploaded { copy } => {
            let to = under_workdir(&config, &copy.to);
            let (store, below, digest) = (store.clone(), layers.clone(), copy.digest.clone());
            let layer = tokio::task::spawn_blocking(move || uploaded(&store, &below, &digest, &to))
                .await??;
            layers.push(layer);
            return Ok(());
        }
        Step::Copy { from, to } => {
            let to = under_workdir(&config, to);
            let (store, below, from) = (store.clone(), layers.clone(), from.clone());
            let layer =
                tokio::task::spawn_blocking(move || copied(&store, &below, &from, &to)).await??;
            layers.push(layer);
            return Ok(());
        }
        Step::Run(command) => command,
        Step::RunWithSecrets { mounts, command } => {
            for mount in mounts {
                let Some(value) = secrets.get(&mount.id) else {
                    return Err(Error::Machine(machine::Error::NotStarted(format!(
                        "missing build secret {}",
                        mount.id
                    ))));
                };
                files.insert(mount.path(), value.clone());
            }
            report("output withheld: this step mounts a secret".into());
            command
        }
    };

    let rootfs = {
        let (store, layers) = (store.clone(), layers.clone());
        tokio::task::spawn_blocking(move || store.insert_rootfs(&layers)).await??
    };
    let scratch = Scratch::new()?;
    let upper = scratch.0.join("layer.ext4");
    let made = upper.clone();
    tokio::task::spawn_blocking(move || machine::create_upper(&made, crate::DEFAULT_DISK_GIB))
        .await??;

    // Into the config's working directory, which the guest's agent has made: where it could
    // not, the agent stands in the root, and the step fails here rather than run there. Synced
    // before it is done, since the machine is killed after and what the guest had not put on
    // the upper disk would be lost.
    let workdir = machine::workdir(&config);
    let cmd = [
        "/bin/sh",
        "-c",
        r#"cd "$1" && /bin/sh -c "$2"; code=$?; sync; exit $code"#,
        "sh",
        workdir.as_str(),
        command,
    ];
    let config = MachineConfig {
        rootfs,
        config,
        upper: upper.clone(),
        spec: spec.clone(),
        volumes: Vec::new(),
        legacy_mount_paths: false,
        abin: None,
        ports: Vec::new(),
        client_ports: None,
        sandbox_disk: None,
        // A step's root image is its own, which no later machine boots again.
        snapshots: None,
        samples: None,
    };
    let vm = vm.to_vec();
    let machine =
        Arc::new(tokio::task::spawn_blocking(move || Machine::start(config, &vm)).await??);
    // Killed when this is dropped before the command has ended -- a build cancelled -- which
    // the thread waiting on the machine below would not see.
    struct Kill(Arc<Machine>);
    impl Drop for Kill {
        fn drop(&mut self) {
            self.0.kill();
        }
    }
    let kill = Kill(Arc::clone(&machine));
    let cmd = cmd.map(str::to_owned).to_vec();
    let (lines, mut said) = tokio::sync::mpsc::unbounded_channel();
    let ran = tokio::task::spawn_blocking(move || {
        let private = !files.is_empty();
        machine.exec_with_secrets(cmd, false, Default::default(), None, files)?;
        let id = loop {
            match machine.recv() {
                Some(CtrlResp::Started(started)) => {
                    break started.map_err(machine::Error::NotStarted)?;
                }
                Some(_) => {}
                None => {
                    return Err(machine::Error::Died(
                        "the machine's process ended before the command started".into(),
                    ));
                }
            }
        };
        loop {
            match machine.recv() {
                Some(CtrlResp::Stdout { id: of, line } | CtrlResp::Stderr { id: of, line })
                    if of == id =>
                {
                    // Output can contain the file verbatim, even across several lines.
                    if !private {
                        let _ = lines.send(line);
                    }
                }
                Some(CtrlResp::Exited { id: of, code, .. }) if of == id => return Ok(code),
                Some(_) => {}
                None => {
                    return Err(machine::Error::Died(
                        "the machine's process ended before the command did".into(),
                    ));
                }
            }
        }
    });
    while let Some(line) = said.recv().await {
        report(line);
    }
    let code = ran.await??;
    drop(kill);
    if code != 0 {
        return Err(Error::Failed {
            command: command.clone(),
            code,
        });
    }

    let store = store.clone();
    let layer = tokio::task::spawn_blocking(move || written(&store, &upper)).await??;
    layers.extend(layer);
    Ok(())
}

/// `path` relative to the config's working directory, or to the root where it names none, as
/// a Dockerfile's is.
fn under_workdir(config: &oci_spec::image::Config, path: &str) -> String {
    match path.starts_with('/') {
        true => path.to_owned(),
        false => {
            let at = config.working_dir().as_deref().unwrap_or("/");
            format!("{}/{path}", at.trim_end_matches('/'))
        }
    }
}

/// What is at `from` on this machine, put at `to` in the image of `layers` and filed in
/// `store` as a layer: a file at `to`, or in it where `to` ends with `/` or is a directory; a
/// directory's contents under `to`. Owned by root, with each file's mode and no time, so the
/// same files make the same layer.
///
/// `to`'s directories are followed through the symlinks `layers` have, as a path in the image
/// is, and keep the metadata they have there: the layer puts nothing in place of them.
fn copied(store: &Store, layers: &[Digest], from: &str, to: &str) -> Result<Digest> {
    let refused = |why: String| Error::Copy {
        from: from.to_owned(),
        why,
    };
    let source = Path::new(from);
    if !source.is_absolute() {
        return Err(refused(
            "not an absolute path on the server's machine".into(),
        ));
    }
    let found = fs::metadata(source).map_err(|e| refused(e.to_string()))?;

    let name = name_bytes(source.file_name().unwrap_or_default()).map_err(refused)?;
    let (below, mut tree, path) = destination(store, layers, from, to, name, found.is_file())?;
    if found.is_dir() {
        let meta = match below.entry(&path)? {
            Some(Entry::Directory { meta, .. }) => meta.clone(),
            _ => meta_of(&found),
        };
        tree.insert(
            &path,
            Entry::Directory {
                meta,
                opaque: false,
            },
        )?;
        copy_dir(&mut tree, source, &path).map_err(|e| refused(e.to_string()))?;
    } else if found.is_file() {
        let data = fs::read(source).map_err(|e| refused(e.to_string()))?;
        let meta = meta_of(&found);
        tree.insert(&path, Entry::File { meta, data })?;
    } else {
        return Err(refused("neither a file nor a directory".into()));
    }
    Ok(store.insert_layer(&tree)?)
}

/// Resolve the destination against the image, sharing the same rules with
/// clients that still send a local path over stdio.
fn destination(
    store: &Store,
    layers: &[Digest],
    from: &str,
    to: &str,
    name: Vec<u8>,
    file: bool,
) -> Result<(FsTree<Span>, FsTree, Vec<u8>)> {
    let refused = |why| Error::Copy {
        from: from.to_owned(),
        why,
    };
    let mut below = FsTree::<Span>::new();
    for layer in layers {
        below.stack(FsTree::from_erofs_meta(&store.layer_path(layer))?);
    }
    let resolved = followed(&below, to.as_bytes(), true).map_err(refused)?;
    let into_dir = matches!(
        below.entry(&resolved.join(&b'/'))?,
        Some(Entry::Directory { .. })
    );
    let dest = if into_dir || (file && to.ends_with('/')) {
        let mut dest = resolved;
        if file {
            dest.push(name);
        }
        dest
    } else {
        followed(&below, to.as_bytes(), false).map_err(refused)?
    };

    let mut tree = FsTree::new();
    for depth in 0..dest.len() {
        let at = dest[..depth].join(&b'/');
        if let Some(Entry::Directory { meta, .. }) = below.entry(&at)? {
            let meta = meta.clone();
            tree.insert(
                &at,
                Entry::Directory {
                    meta,
                    opaque: false,
                },
            )?;
        }
    }
    let path = dest.join(&b'/');
    Ok((below, tree, path))
}

/// Read entries straight into the layer. No archive path is opened on the host.
fn uploaded(store: &Store, layers: &[Digest], digest: &str, to: &str) -> Result<Digest> {
    use std::io::Read as _;
    let refused = |why: &str| Error::Copy {
        from: digest.to_owned(),
        why: why.into(),
    };
    let invalid = |e: std::io::Error| refused(&e.to_string());
    let file = File::open(
        store
            .context_path(digest)
            .ok_or_else(|| refused("invalid digest"))?,
    )
    .map_err(invalid)?;
    let mut archive = tar::Archive::new(file);
    let mut entries = archive.entries().map_err(invalid)?.peekable();
    let first = entries
        .peek()
        .ok_or_else(|| refused("empty tar"))?
        .as_ref()
        .map_err(|e| refused(&e.to_string()))?;
    let directory = first.header().entry_type().is_dir();
    let name = first.path_bytes().into_owned();
    if directory && name != b"." || !directory && name.contains(&b'/') {
        return Err(refused("expected a file name or the root directory"));
    }
    let (below, mut tree, root) = destination(store, layers, digest, to, name, !directory)?;
    let mut remaining = virtx_core::MAX_COPY_BYTES as u64;
    for (index, entry) in entries.enumerate() {
        let mut entry = entry.map_err(invalid)?;
        let name = entry.path_bytes();
        let relative = name.strip_prefix(b"./").unwrap_or(&name);
        if index >= virtx_core::MAX_COPY_ENTRIES {
            return Err(refused("COPY exceeds 250,000 entries"));
        }
        if index > 0 && !directory
            || name.len() > 4096
            || !(index == 0 && directory)
                && (relative.split(|b| *b == b'/').count() > 256
                    || relative
                        .split(|b| *b == b'/')
                        .any(|part| matches!(part, b"" | b"." | b"..")))
        {
            return Err(refused("invalid COPY entry path"));
        }
        let mut at = root.clone();
        if index != 0 {
            if !at.is_empty() {
                at.push(b'/');
            }
            at.extend_from_slice(relative);
        }
        let mut meta = Meta {
            mode: (entry.header().mode().map_err(invalid)? & 0o7777) as u16,
            ..Meta::default()
        };
        let kind = entry.header().entry_type();
        let item = if kind.is_dir() {
            if let Some(Entry::Directory { meta: kept, .. }) = below.entry(&at)? {
                meta = kept.clone();
            }
            Entry::Directory {
                meta,
                opaque: false,
            }
        } else if kind.is_file() {
            remaining = remaining
                .checked_sub(entry.size())
                .ok_or_else(|| refused("COPY too large"))?;
            let mut data = Vec::new();
            entry.read_to_end(&mut data).map_err(invalid)?;
            if data.len() as u64 != entry.size() {
                return Err(refused("truncated file"));
            }
            Entry::File { meta, data }
        } else if kind.is_symlink() {
            let target = entry
                .link_name_bytes()
                .ok_or_else(|| refused("missing link target"))?
                .into_owned();
            Entry::Symlink { meta, target }
        } else {
            return Err(refused("unsupported COPY entry"));
        };
        tree.insert(&at, item)?;
    }
    Ok(store.insert_layer(&tree)?)
}

/// `path`'s names in `below`, each but the last followed through a symlink there, and the last
/// one too where `last`. A symlink's target is under the image's root, never past it.
fn followed(
    below: &FsTree<Span>,
    path: &[u8],
    last: bool,
) -> std::result::Result<Vec<Vec<u8>>, String> {
    let names = |path: &[u8]| -> Vec<Vec<u8>> {
        path.split(|byte| *byte == b'/')
            .filter(|name| !name.is_empty() && *name != b".")
            .map(<[u8]>::to_vec)
            .collect()
    };
    let mut at: Vec<Vec<u8>> = Vec::new();
    let mut rest: VecDeque<Vec<u8>> = names(path).into();
    let mut hops = 0;
    while let Some(name) = rest.pop_front() {
        if name == b".." {
            at.pop();
            continue;
        }
        at.push(name);
        if rest.is_empty() && !last {
            break;
        }
        let entry = below.entry(&at.join(&b'/')).map_err(|e| e.to_string())?;
        if let Some(Entry::Symlink { target, .. }) = entry {
            hops += 1;
            if hops > 40 {
                return Err(format!(
                    "{} goes through too many symlinks",
                    String::from_utf8_lossy(path)
                ));
            }
            at.pop();
            if target.starts_with(b"/") {
                at.clear();
            }
            for name in names(target).into_iter().rev() {
                rest.push_front(name);
            }
        }
    }
    Ok(at)
}

/// A directory's contents on this machine, put under `path` in `tree`.
fn copy_dir(tree: &mut FsTree, dir: &Path, path: &[u8]) -> std::io::Result<()> {
    let invalid = |e: fstree::Error| std::io::Error::other(e.to_string());
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let mut at = path.to_vec();
        if !at.is_empty() {
            at.push(b'/');
        }
        at.extend(name_bytes(&entry.file_name()).map_err(std::io::Error::other)?);
        let found = entry.metadata()?;
        let kind = found.file_type();
        if kind.is_symlink() {
            let target = fs::read_link(entry.path())?;
            let target = name_bytes(target.as_os_str()).map_err(std::io::Error::other)?;
            let meta = meta_of(&found);
            tree.insert(&at, Entry::Symlink { meta, target })
                .map_err(invalid)?;
        } else if kind.is_dir() {
            let meta = meta_of(&found);
            tree.insert(
                &at,
                Entry::Directory {
                    meta,
                    opaque: false,
                },
            )
            .map_err(invalid)?;
            copy_dir(tree, &entry.path(), &at)?;
        } else if kind.is_file() {
            let data = fs::read(entry.path())?;
            let meta = meta_of(&found);
            tree.insert(&at, Entry::File { meta, data })
                .map_err(invalid)?;
        } else {
            return Err(std::io::Error::other(format!(
                "{} is neither a file, a directory nor a symlink",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

/// A file's mode as this machine has it, owned by root and with no time. A host with no modes
/// gives every file and directory `0755`, as `docker build` on Windows does.
fn meta_of(found: &fs::Metadata) -> Meta {
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt as _;
        (found.permissions().mode() & 0o7777) as u16
    };
    #[cfg(not(unix))]
    let mode = {
        let _ = found;
        0o755
    };
    Meta {
        mode,
        ..Meta::default()
    }
}

/// A name on this machine as the image's bytes: as it is on Unix, as UTF-8 with `/` for `\`
/// elsewhere.
fn name_bytes(name: &OsStr) -> std::result::Result<Vec<u8>, String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Ok(name.as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        let name = name
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", name.to_string_lossy()))?;
        Ok(name.replace('\\', "/").into_bytes())
    }
}

/// What a machine wrote to the upper disk `disk`, filed as a layer: the overlay's upper
/// directory, without what the overlay said of itself. `None` for a command that wrote nothing.
fn written(store: &Store, disk: &Path) -> Result<Option<Digest>> {
    let file = File::open(disk).map_err(|e| Error::Io {
        context: format!("opening {}", disk.display()),
        source: e,
    })?;
    // The guest's init makes it on every boot, so only a disk no machine booted over
    // has none.
    let Some(mut upper) = FsTree::from_upper(file)?.subtree(b"upper")? else {
        return Ok(None);
    };
    if upper.walk().len() == 1 {
        return Ok(None);
    }
    upper.strip_overlay();
    let layer = store.write_layer(|file| {
        crate::machine::mark_sparse(file);
        Ok(upper.write_layer(file)?)
    })?;
    Ok(Some(layer))
}

/// The upper disk a layer's machine writes to, in a directory of the temp directory's that
/// goes with it.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch> {
        static LAYERS: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "virtx-uvm-layer-{}-{}",
            std::process::id(),
            LAYERS.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).map_err(|e| Error::Io {
            context: format!("making {}", dir.display()),
            source: e,
        })?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_layer_keeps_a_files_holes_and_reads_as_the_same_image() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("images")).unwrap();
        let disk = dir.path().join("upper.ext4");
        let mut tree = FsTree::new();
        // APFS can allocate smaller gaps in full even when the writer seeks over them.
        const GAP: usize = 32 << 20;
        let mut data = vec![0; GAP + 3];
        data[4096] = 1;
        data[GAP] = 2;
        for (name, data) in [("upper/a", data), ("upper/z", vec![0; GAP])] {
            tree.insert(
                name.as_bytes(),
                Entry::File {
                    meta: Meta::default(),
                    data,
                },
            )
            .unwrap();
        }
        tree.link(b"upper/link", b"upper/a").unwrap();
        tree.to_ext4(File::create(&disk).unwrap(), 64 << 20)
            .unwrap();
        let layer = written(&store, &disk).unwrap().unwrap();
        let path = store.layer_path(&layer);
        let metadata = fs::metadata(&path).unwrap();
        assert!(metadata.len() >= 2 * GAP as u64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            assert!(metadata.blocks() * 512 < 1 << 20, "{metadata:?}");
        }
        let mut whole = FsTree::from_ext4(File::open(&disk).unwrap())
            .unwrap()
            .subtree(b"upper")
            .unwrap()
            .unwrap();
        whole.strip_overlay();
        assert_eq!(store.insert_layer(&whole).unwrap(), layer);
    }

    #[tokio::test]
    async fn a_workdir_is_under_the_one_before_and_an_env_set_again_takes_the_last_value() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("images")).unwrap();
        let mut image = ImageConfiguration::default();
        let mut layers = Vec::new();
        let spec = MachineSpec {
            vcpus: 1,
            ram_mib: 512,
            gpu: false,
            gpu_memory_mib: None,
            network: false,
            outward: None,
            egress_policy: None,
        };
        let steps = [
            Step::Workdir("/app".into()),
            Step::Workdir("src".into()),
            Step::Env {
                key: "MODE".into(),
                value: "dev".into(),
            },
            Step::Env {
                key: "MODE_X".into(),
                value: "kept".into(),
            },
            Step::Env {
                key: "MODE".into(),
                value: "prod".into(),
            },
        ];
        for step in &steps {
            build_step(&store, &mut image, &mut layers, step, &[], &spec, |_| {})
                .await
                .unwrap();
        }
        let config = image.config().clone().unwrap();
        assert_eq!(config.working_dir().as_deref(), Some("/app/src"));
        // In no order it promises.
        let mut env = config.env().clone().unwrap();
        env.sort();
        assert_eq!(env, ["MODE=prod", "MODE_X=kept"]);
        // Neither boots a machine nor makes a layer.
        assert!(layers.is_empty());

        let absolute = Step::Workdir("/srv".into());
        build_step(
            &store,
            &mut image,
            &mut layers,
            &absolute,
            &[],
            &spec,
            |_| {},
        )
        .await
        .unwrap();
        let config = image.config().clone().unwrap();
        assert_eq!(config.working_dir().as_deref(), Some("/srv"));
    }

    /// A relative `WORKDIR` over a config that names no working directory, or names the root
    /// or an empty one, is under the root.
    #[tokio::test]
    async fn a_relative_workdir_over_no_working_directory_is_under_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("images")).unwrap();
        let spec = MachineSpec {
            vcpus: 1,
            ram_mib: 512,
            gpu: false,
            gpu_memory_mib: None,
            network: false,
            outward: None,
            egress_policy: None,
        };
        for before in [None, Some(""), Some("/")] {
            let mut image = ImageConfiguration::default();
            let mut config = image.config().clone().unwrap_or_default();
            config.set_working_dir(before.map(str::to_owned));
            image.set_config(Some(config));
            let step = Step::Workdir("left".into());
            build_step(
                &store,
                &mut image,
                &mut Vec::new(),
                &step,
                &[],
                &spec,
                |_| {},
            )
            .await
            .unwrap();
            let config = image.config().clone().unwrap();
            assert_eq!(config.working_dir().as_deref(), Some("/left"), "{before:?}");
        }
    }

    /// Each step is kept after the base's history, as its instruction and with no layer of
    /// its own; over a base whose history does not tell its layers apart, none is.
    #[tokio::test]
    async fn a_step_is_kept_in_the_history_where_the_history_tells_the_layers_apart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("images")).unwrap();
        let spec = MachineSpec {
            vcpus: 1,
            ram_mib: 512,
            gpu: false,
            gpu_memory_mib: None,
            network: false,
            outward: None,
            egress_policy: None,
        };
        let steps = [Step::env("TZ", "UTC"), Step::workdir("/app")];
        let layer: Digest = format!("sha256:{}", "a".repeat(64)).parse().unwrap();
        let built = async |history: serde_json::Value| {
            let mut image: ImageConfiguration = serde_json::from_value(serde_json::json!({
                "architecture": "arm64",
                "os": "linux",
                "rootfs": {"type": "layers", "diff_ids": []},
                "history": history,
            }))
            .unwrap();
            let mut layers = vec![layer.clone()];
            for step in &steps {
                build_step(&store, &mut image, &mut layers, step, &[], &spec, |_| {})
                    .await
                    .unwrap();
            }
            image
                .history()
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(|h| {
                    (
                        h.created_by().clone().unwrap_or_default(),
                        h.empty_layer().unwrap_or(false),
                    )
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            built(serde_json::json!([{"created_by": "ADD rootfs /"}])).await,
            [
                ("ADD rootfs /".to_string(), false),
                ("ENV TZ=UTC".to_string(), true),
                ("WORKDIR /app".to_string(), true),
            ]
        );
        assert_eq!(built(serde_json::json!([])).await, []);
    }

    #[test]
    fn an_uploaded_copy_rejects_bad_paths_and_non_file_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let path = store.context_path(&digest).unwrap();
        for (name, kind) in [
            ("../outside", tar::EntryType::Regular),
            ("/absolute", tar::EntryType::Regular),
            ("device", tar::EntryType::Char),
            ("hardlink", tar::EntryType::Link),
        ] {
            let mut tar = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);
            header.set_size(0);
            header.set_entry_type(tar::EntryType::Directory);
            tar.append_data(&mut header, ".", std::io::empty()).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(0);
            header.set_entry_type(kind);
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            tar.append(&header, std::io::empty()).unwrap();
            fs::write(&path, tar.into_inner().unwrap()).unwrap();
            assert!(
                matches!(
                    uploaded(&store, &[], &digest, "/app"),
                    Err(Error::Copy { .. })
                ),
                "{name}"
            );
        }
        fs::write(&path, b"truncated").unwrap();
        assert!(uploaded(&store, &[], &digest, "/app").is_err());
    }

    /// A `COPY` makes a layer of the files at its source and boots nothing: a file into the
    /// directory a symlink of the image's names, whose directories keep what the image has for
    /// them, and a directory's contents, symlinks included, under a path relative to the
    /// working directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_copy_layers_the_files_at_its_source_through_the_images_symlinks() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::fstree::Timestamp;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("images")).unwrap();
        let spec = MachineSpec {
            vcpus: 1,
            ram_mib: 512,
            gpu: false,
            gpu_memory_mib: None,
            network: false,
            outward: None,
            egress_policy: None,
        };
        let mut base = FsTree::new();
        let kept = Meta {
            mode: 0o700,
            uid: 7,
            ..Meta::default()
        };
        base.insert(
            b"usr/bin",
            Entry::Directory {
                meta: kept.clone(),
                opaque: false,
            },
        )
        .unwrap();
        base.insert(
            b"bin",
            Entry::Symlink {
                meta: Meta::default(),
                target: b"usr/bin".to_vec(),
            },
        )
        .unwrap();
        let mut layers = vec![store.insert_layer(&base).unwrap()];
        let mut image = ImageConfiguration::default();

        let files = dir.path().join("files");
        fs::create_dir_all(files.join("app/lib")).unwrap();
        fs::write(files.join("tool"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(files.join("tool"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(files.join("app/lib/data"), b"data").unwrap();
        std::os::unix::fs::symlink("lib/data", files.join("app/current")).unwrap();

        let from = |name: &str| files.join(name).to_str().unwrap().to_owned();
        let steps = [
            Step::copy(from("tool"), "/bin/"),
            Step::workdir("/opt"),
            Step::copy(from("app"), "app"),
        ];
        for step in &steps {
            build_step(&store, &mut image, &mut layers, step, &[], &spec, |_| {})
                .await
                .unwrap();
        }
        assert_eq!(layers.len(), 3);

        let tool = store.get_layer(&layers[1]).unwrap().unwrap();
        match tool.entry(b"usr/bin/tool").unwrap() {
            Some(Entry::File { meta, data }) => {
                assert_eq!(
                    (meta.mode, meta.uid, meta.mtime),
                    (0o750, 0, Timestamp::ZERO)
                );
                assert_eq!(data, b"#!/bin/sh\n");
            }
            other => panic!("usr/bin/tool is {other:?}"),
        }
        assert!(matches!(
            tool.entry(b"usr/bin").unwrap(),
            Some(Entry::Directory { meta, .. }) if *meta == kept
        ));
        assert!(tool.entry(b"bin").unwrap().is_none());

        let app = store.get_layer(&layers[2]).unwrap().unwrap();
        assert!(matches!(
            app.entry(b"opt/app/lib/data").unwrap(),
            Some(Entry::File { data, .. }) if data == b"data"
        ));
        assert!(matches!(
            app.entry(b"opt/app/current").unwrap(),
            Some(Entry::Symlink { target, .. }) if target == b"lib/data"
        ));
    }

    /// A `COPY` from a relative path, or one with nothing at it, fails and adds no layer.
    #[tokio::test]
    async fn a_copy_from_a_relative_or_missing_path_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("images")).unwrap();
        let spec = MachineSpec {
            vcpus: 1,
            ram_mib: 512,
            gpu: false,
            gpu_memory_mib: None,
            network: false,
            outward: None,
            egress_policy: None,
        };
        let missing = dir.path().join("missing").to_str().unwrap().to_owned();
        for from in ["relative/file".to_owned(), missing] {
            let mut layers = Vec::new();
            let step = Step::copy(from.clone(), "/to");
            let failed = build_step(
                &store,
                &mut ImageConfiguration::default(),
                &mut layers,
                &step,
                &[],
                &spec,
                |_| {},
            )
            .await;
            assert!(
                matches!(failed, Err(Error::Copy { .. })),
                "{from}: {failed:?}"
            );
            assert!(layers.is_empty());
        }
    }
}
