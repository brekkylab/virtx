//! Building an image a [`Step`] at a time, over a base the caller has.
//!
//! A `RUN` is a machine booted over the image so far and an upper disk made empty for it,
//! running the command. What the command wrote is the overlay's upper directory on the
//! upper disk, which is a changeset already -- whiteouts and opaque directories included --
//! and becomes a layer as it is. `ENV` and `WORKDIR` change only the config, which every
//! later `RUN` runs under and the image keeps.

use std::ffi::OsString;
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
use crate::fstree::{self, FsTree};
use crate::lock::Locked;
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
/// `WORKDIR` into the config, and what a `RUN` wrote onto `layers`, filed in `store` --
/// nothing, for a command that wrote nothing.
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
    let before = layers.len();
    step_further(store, image, layers, step, vm, spec, report).await?;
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
    vm: &[OsString],
    spec: &MachineSpec,
    mut report: impl FnMut(String) + Send,
) -> Result<()> {
    let mut config = image.config().clone().unwrap_or_default();
    let command = match step {
        Step::Env { key, value } => {
            let mut env = config.env().clone().unwrap_or_default();
            env.retain(|var| var.split_once('=').map_or(var.as_str(), |(name, _)| name) != key);
            env.push(format!("{key}={value}"));
            config.set_env(Some(env));
            image.set_config(Some(config));
            return Ok(());
        }
        // Relative to the one before, or to the root where the config names none, as a
        // Dockerfile's is.
        Step::Workdir(dir) => {
            let dir = match dir.starts_with('/') {
                true => dir.clone(),
                false => {
                    let at = config.working_dir().as_deref().unwrap_or("/");
                    format!("{}/{dir}", at.trim_end_matches('/'))
                }
            };
            config.set_working_dir(Some(dir));
            image.set_config(Some(config));
            return Ok(());
        }
        Step::Run(command) => command,
    };

    let rootfs = {
        let (store, layers) = (store.clone(), layers.clone());
        tokio::task::spawn_blocking(move || store.insert_rootfs(&layers)).await??
    };
    let scratch = tokio::task::spawn_blocking(Scratch::new).await??;
    let upper = scratch.dir.join("layer.ext4");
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
        machine.exec(cmd, false, Default::default(), None)?;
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
                    let _ = lines.send(line);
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

/// What a machine wrote to the upper disk `disk`, filed as a layer: the overlay's upper
/// directory, without what the overlay said of itself. `None` for a command that wrote nothing.
fn written(store: &Store, disk: &Path) -> Result<Option<Digest>> {
    let file = File::open(disk).map_err(|e| Error::Io {
        context: format!("opening {}", disk.display()),
        source: e,
    })?;
    // The guest's init makes it on every boot, so only a disk no machine booted over
    // has none.
    let Some(mut upper) = FsTree::from_ext4(file)?.subtree(b"upper")? else {
        return Ok(None);
    };
    if upper.walk().len() == 1 {
        return Ok(None);
    }
    upper.strip_overlay();
    Ok(Some(store.insert_layer(&upper)?))
}

/// A build step's upper disk, in a directory of the temp directory that is this process's and
/// this step's, removed as the step ends. Its `lock`, held for as long as the step runs, says
/// whether the process that made it is gone: [`sweep`](Scratch::sweep) removes those a crash
/// left, which hold a whole layer's disk each.
struct Scratch {
    dir: PathBuf,
    lock: Option<Locked>,
}

/// Where in the temp directory a build step's scratch is.
const SCRATCH: &str = "virtx-uvm-layer-";

/// How old a scratch with no `lock` -- one made before scratches had one -- is before it is
/// taken as left.
const SCRATCH_GRACE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

impl Scratch {
    fn new() -> Result<Scratch> {
        static LAYERS: AtomicU64 = AtomicU64::new(0);
        let temp = std::env::temp_dir();
        Scratch::sweep(&temp);
        loop {
            let dir = temp.join(format!(
                "{SCRATCH}{}-{}",
                std::process::id(),
                LAYERS.fetch_add(1, Ordering::Relaxed)
            ));
            let made = |e| Error::Io {
                context: format!("making {}", dir.display()),
                source: e,
            };
            fs::create_dir_all(&dir).map_err(made)?;
            let lock = File::create(dir.join("lock"))
                .and_then(|file| file.lock().map(|()| Locked::new(file)))
                .map_err(made)?;
            // One a sweep found before it was locked, and removed, is a lock on nothing.
            if dir.join("lock").exists() {
                let lock = Some(lock);
                return Ok(Scratch { dir, lock });
            }
        }
    }

    /// Each scratch in `temp` whose process is gone removed: its `lock` free, and held as it is
    /// removed, or, with none, [`SCRATCH_GRACE`] old.
    fn sweep(temp: &Path) {
        let Ok(entries) = fs::read_dir(temp) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with(SCRATCH) {
                continue;
            }
            let dir = entry.path();
            let _held = match File::open(dir.join("lock")) {
                Ok(lock) if lock.try_lock().is_ok() => Some(Locked::new(lock)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && old(&dir) => None,
                _ => continue,
            };
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// Whether `path` was last changed [`SCRATCH_GRACE`] ago or more.
fn old(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= SCRATCH_GRACE))
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Let go of first: Windows removes no file still open.
        drop(self.lock.take());
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build step's scratch a crashed process left -- its lock free -- is swept, and one whose
    /// step still runs is not.
    #[test]
    fn a_scratch_whose_process_is_gone_is_swept_and_one_in_use_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join(format!("{SCRATCH}1-0"));
        fs::create_dir_all(&left).unwrap();
        File::create(left.join("lock")).unwrap();
        let running = temp.path().join(format!("{SCRATCH}2-0"));
        fs::create_dir_all(&running).unwrap();
        let held = File::create(running.join("lock")).unwrap();
        held.lock().unwrap();
        let other = temp.path().join("someone-else");
        fs::create_dir_all(&other).unwrap();

        Scratch::sweep(temp.path());
        assert!(!left.exists());
        assert!(running.exists());
        assert!(other.exists());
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
}
