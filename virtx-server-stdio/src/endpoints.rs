//! The endpoints the protocol names, but the images' registry: those in a project ([`router`]),
//! answered from the [`Home`] of the project a request names, and those of the projects themselves
//! ([`projects`]), answered from the [`Host`]. One client is on the other end of stdio, so all of
//! it is its.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Display;
use std::future::Future;
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{WebSocketUpgrade, rejection::WebSocketUpgradeRejection};
use axum::extract::{Extension, FromRequest, FromRequestParts, RawQuery, Request};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use http::{HeaderMap, StatusCode, header};
use http_body_util::BodyExt as _;
use serde::{Serialize, de::DeserializeOwned};
use tokio::net::TcpListener;
use tokio::task::{AbortHandle, JoinSet};

use http_over_x::{described_type, from_body, sse::Log, sse::accepts_event_stream};
use virtx_core::{
    DEFAULT_PROJECT, ImageBuildArgs, ImageJob, ImageJobEnd, ImageJobEntry, ImageJobKind, ImageName,
    ImagePruneOutput, ImagePullArgs, ImagePushArgs, PackagePutArgs, PackageSandboxCreateArgs,
    PortSide, ProjectCreateArgs, ProjectListOutputItem, Role, SandboxCreateArgs, SandboxExecArgs,
    SandboxExecItem, SandboxPort, SandboxResizeArgs, SandboxSignalArgs, SandboxStdinArgs, Step,
    VolumeCreateArgs, VolumeListOutputItem, VolumeSource, VolumeSourceCreateArgs,
};
use virtx_uvm::backend::Backing;
use virtx_uvm::{
    DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, Digest, Files, HostPaths, ImageConfiguration, ImageHold,
    ImageStore, ImageStoreError, LOG_LIMIT, MachineError, MachineSpec, Os, Project, ProjectError,
    Reference, RegistryClient, RegistryServer, Sandbox, SandboxError, Volume, VolumeError,
    VolumeStore, based_on, build_step_with_secrets, park_after, signal_number,
};
use virtx_uvm::{PackageStore, ProjectId};

use crate::Host;

/// An image job, with the entries its log carries.
type ImageJobOf = Job<ImageJob, ImageJobEntry>;

/// How old what nothing needs has to be before a prune takes it: a pull, push or build in
/// flight has put it there and not yet pointed a reference at it.
const PRUNE_GRACE: Duration = Duration::from_secs(60 * 60);

/// What the endpoints answer from, for one project: the stores, and the sandboxes and jobs made
/// from them.
pub struct Home {
    /// The project it is the home of.
    project: ProjectId,
    images: ImageStore,
    registry: Arc<RegistryServer>,
    /// The home, under whose `sandbox/` the sandboxes keep their upper disks.
    root: PathBuf,
    volumes: VolumeStore,
    packages: PackageStore,
    /// The files of the volumes and sandboxes, over WebDAV.
    files: Files,
    /// This binary, as each machine is spawned.
    vm: Vec<OsString>,
    /// The sandboxes, by id, until each is removed.
    sandboxes: Mutex<HashMap<String, Held>>,
    /// The names sandboxes being made have taken, each until it is made or is not.
    naming: Mutex<HashSet<String>>,
    /// The image jobs, by id, and what cancels each, until each is removed.
    image_jobs: Mutex<HashMap<String, (Arc<ImageJobOf>, Stop)>>,
    /// Set once its project is to be removed: no sandbox or image job is added after.
    closed: AtomicBool,
}

impl Home {
    /// Project `project`'s home: the images in `images`, which `registry` answers for, and the
    /// volumes, the packages and the sandboxes' upper disks under `root`.
    pub fn new(
        project: ProjectId,
        images: ImageStore,
        registry: Arc<RegistryServer>,
        root: &Path,
    ) -> anyhow::Result<Home> {
        Sandbox::sweep(root);
        let volumes = VolumeStore::new(root)?;
        let packages = PackageStore::new(root)?;
        registry.keeping(packages.kept_tags());
        Ok(Home {
            project,
            packages,
            images,
            registry,
            files: Files::new(volumes.clone()).with_host_paths(HostPaths::Named),
            root: root.to_owned(),
            volumes,
            vm: vec![
                std::env::current_exe()?.into(),
                crate::MACHINE_SUBCOMMAND.into(),
            ],
            sandboxes: Mutex::default(),
            naming: Mutex::default(),
            image_jobs: Mutex::default(),
            closed: AtomicBool::default(),
        })
    }

    /// What answers this home's `/images/oci/v2/`.
    pub fn registry(&self) -> &Arc<RegistryServer> {
        &self.registry
    }

    /// Close it to every sandbox and image job from now on, for its project to be removed:
    /// `false`, and left open, while a sandbox of this process or another lives here. Decided
    /// under the sandboxes' lock, which a sandbox is added under once it holds its upper disk:
    /// one made meanwhile is either seen here or sees it closed.
    pub fn close(&self) -> bool {
        let _sandboxes = self.sandboxes.lock().unwrap();
        if Sandbox::lives_under(&self.root) {
            return false;
        }
        self.closed.store(true, Ordering::SeqCst);
        true
    }

    /// Cancel every image job here, and close every sandbox, as removing each does, side by
    /// side: blocks until each machine has stopped and synced what it wrote.
    pub fn close_all(&self) {
        for (_, (job, stop)) in self.image_jobs.lock().unwrap().drain() {
            cancel_now(&job, &stop);
        }
        let closed: Vec<_> = self
            .sandboxes
            .lock()
            .unwrap()
            .drain()
            .map(|(_, held)| held.sandbox)
            .collect();
        std::thread::scope(|scope| {
            for sandbox in &closed {
                scope.spawn(|| sandbox.close());
            }
        });
    }

    /// Take `name` for a sandbox being made, until what this answers drops: refused `409`
    /// `exists` where a sandbox here has it, or one being made has taken it.
    fn naming(&self, name: Option<&str>) -> Result<Naming<'_>, Refused> {
        let Some(name) = name else {
            return Ok(Naming(self, None));
        };
        let sandboxes = self.sandboxes.lock().unwrap();
        let mut naming = self.naming.lock().unwrap();
        let held = sandboxes
            .values()
            .any(|held| held.sandbox.name() == Some(name));
        if held || !naming.insert(name.to_owned()) {
            return Err(refused(
                StatusCode::CONFLICT,
                "exists",
                format!("a sandbox here is named {name} already"),
            ));
        }
        Ok(Naming(self, Some(name.to_owned())))
    }

    /// A sandbox made of `args`, each of its ports in the sandbox on this host's loopback, which
    /// only this machine reaches, taken to the sandbox's machine while it runs; each on local as
    /// it was asked for.
    async fn create(&self, args: SandboxCreateArgs) -> Result<virtx_core::Sandbox, Refused> {
        let _naming = self.naming(args.name.as_deref())?;
        let mut opened = Vec::new();
        let mut listeners = Vec::new();
        for spec in &args.ports {
            let port = spec.port;
            if spec.on == PortSide::Local {
                opened.push(SandboxPort {
                    port,
                    on: PortSide::Local,
                    url: None,
                    label: spec.label.clone(),
                });
                continue;
            }
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|e| internal(format!("opening port {port}: {e}")))?;
            let at = listener
                .local_addr()
                .map_err(|e| internal(format!("opening port {port}: {e}")))?;
            opened.push(SandboxPort {
                port,
                on: PortSide::Sandbox,
                url: Some(format!("http://{at}")),
                label: spec.label.clone(),
            });
            listeners.push((port, listener));
        }

        let sandbox = Sandbox::create(
            &self.images,
            &self.root,
            &self.volumes,
            &args,
            self.vm.clone(),
            park_after(),
            None,
            false,
            &Backing::default(),
        )
        .await?;
        let mut listening = JoinSet::new();
        for (port, listener) in listeners {
            let sandbox = Arc::clone(&sandbox);
            listening.spawn(async move {
                while let Ok((mut accepted, _)) = listener.accept().await {
                    let activity = sandbox.activity();
                    tokio::spawn(async move {
                        // Closed at once when the machine has ended, as a port nothing listens on is.
                        if let Ok(mut reached) = activity.sandbox().connect(port).await {
                            let _ =
                                tokio::io::copy_bidirectional(&mut accepted, &mut reached).await;
                        }
                    });
                }
            });
        }
        let id = sandbox.id().to_owned();
        let held = Held {
            sandbox: Arc::clone(&sandbox),
            ports: opened,
            _listening: listening,
        };
        let answer = held.answer();
        let closed = {
            let mut sandboxes = self.sandboxes.lock().unwrap();
            let closed = self.closed.load(Ordering::SeqCst);
            if !closed {
                sandboxes.insert(id.clone(), held);
            }
            closed
        };
        if closed {
            tokio::task::spawn_blocking(move || sandbox.close()).await?;
            return Err(forbidden("this project is being removed"));
        }
        Ok(answer)
    }

    /// Remove sandbox `id`: `404` for an id no sandbox here has. Blocks until its machine has
    /// stopped.
    pub async fn remove_sandbox(&self, id: &str) -> Result<(), Refused> {
        let removed = self.sandboxes.lock().unwrap().remove(id);
        let removed =
            removed.ok_or_else(|| not_found(format!("no sandbox here has the id {id}")))?;
        tokio::task::spawn_blocking(move || removed.sandbox.close()).await?;
        Ok(())
    }

    fn sandbox(&self, id: &str) -> Result<Arc<Sandbox>, Refused> {
        let sandboxes = self.sandboxes.lock().unwrap();
        sandboxes
            .get(id)
            .map(|held| Arc::clone(&held.sandbox))
            .ok_or_else(|| not_found(format!("no sandbox here has the id {id}")))
    }
}

/// A name a sandbox being made has taken, given back as this drops: once the sandbox is among
/// [`Home`]'s, which holds it from there, or once its making failed.
struct Naming<'a>(&'a Home, Option<String>);

impl Drop for Naming<'_> {
    fn drop(&mut self) {
        if let Some(name) = &self.1 {
            self.0.naming.lock().unwrap().remove(name);
        }
    }
}

/// A sandbox, its ports with the loopback address each is reached at, and what takes each of
/// their connections, until the sandbox goes.
struct Held {
    sandbox: Arc<Sandbox>,
    ports: Vec<SandboxPort>,
    _listening: JoinSet<()>,
}

impl Held {
    /// The sandbox as it is answered: each port with its `url`, which only this machine
    /// reaches, so no secret.
    fn answer(&self) -> virtx_core::Sandbox {
        virtx_core::Sandbox {
            ports: self.ports.clone(),
            ..self.sandbox.answer()
        }
    }
}

/// A job, as it is answered, and its log, kept to [`LOG_LIMIT`] entries before its end.
struct Job<T, E> {
    job: Mutex<T>,
    log: Arc<Log<E>>,
}

impl<T: Clone + Serialize + Send + 'static, E: Clone + Serialize + Send + Sync + 'static>
    Job<T, E>
{
    /// `job`, with an empty log that keeps `truncated` once past its limit.
    fn new(job: T, truncated: E) -> Arc<Self> {
        Arc::new(Job {
            job: Mutex::new(job),
            log: Log::new(LOG_LIMIT, truncated),
        })
    }

    fn write(&self, entry: E) {
        self.log.push(entry);
    }

    /// End it, as `ended` changes the job, with `end` last in its log; nothing if it has ended.
    fn end(&self, ended: impl FnOnce(&mut T), end: E) {
        self.log.end(end, || ended(&mut self.job.lock().unwrap()));
    }

    fn remove(&self) {
        self.log.remove();
    }

    fn answer(&self) -> Response {
        json(&*self.job.lock().unwrap())
    }

    fn events(&self, headers: &HeaderMap) -> Response {
        events(&self.log, headers)
    }
}

/// `log` after the entry `Last-Event-ID` in `headers` names, as an event stream.
fn events<E: Clone + Serialize + Send + Sync + 'static>(
    log: &Arc<Log<E>>,
    headers: &HeaderMap,
) -> Response {
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(Arc::clone(log).events(headers)),
    )
        .into_response()
}

/// Every endpoint but the images' registry, each answered from the [`Home`] in its request's
/// extensions.
pub fn router() -> Router {
    Router::new()
        .route("/images/jobs/", get(image_job_list))
        .route("/images/jobs/pull/", post(image_pull))
        .route("/images/jobs/push/", post(image_push))
        .route(
            "/images/contexts/{digest}",
            axum::routing::head(copy_context).put(copy_context),
        )
        .route("/images/jobs/build/", post(image_build))
        .route(
            "/images/jobs/{id}",
            get(image_job_get).delete(image_job_remove),
        )
        .route("/images/jobs/{id}/events", get(image_job_events))
        .route("/images/prune", post(image_prune))
        .route("/volumes/", get(volume_list).post(volume_create))
        .route("/volumes/{name}", get(volume_get).delete(volume_remove))
        .route("/volumes/{name}/sources/", get(volume_source_list))
        .route(
            "/volumes/{name}/sources/{*path}",
            put(volume_source_create).delete(volume_source_remove),
        )
        .route("/volumes/{name}/files", any(volume_files))
        .route("/volumes/{name}/files/", any(volume_files))
        .route("/volumes/{name}/files/{*path}", any(volume_files))
        .route("/sandboxes/{id}/files", any(sandbox_files))
        .route("/sandboxes/{id}/files/", any(sandbox_files))
        .route("/sandboxes/{id}/files/{*path}", any(sandbox_files))
        .route("/sandboxes/", get(sandbox_list).post(sandbox_create))
        .route(
            "/sandboxes/{id}",
            get(sandbox_get)
                .patch(sandbox_resize)
                .delete(sandbox_remove),
        )
        .route("/sandboxes/{id}/ports/{port}", any(sandbox_port))
        .route(
            "/sandboxes/{id}/client-ports/{port}",
            any(sandbox_client_port),
        )
        .route("/sandboxes/{id}/jobs/", get(sandbox_job_list))
        .route("/sandboxes/{id}/jobs/exec/", post(sandbox_exec))
        .route(
            "/sandboxes/{id}/jobs/{job}",
            get(sandbox_job_get).delete(sandbox_job_remove),
        )
        .route(
            "/sandboxes/{id}/jobs/{job}/signal",
            post(sandbox_job_signal),
        )
        .route("/sandboxes/{id}/jobs/{job}/stdin", post(sandbox_job_stdin))
        .route("/sandboxes/{id}/jobs/{job}/events", get(sandbox_job_events))
        .route("/packages/", get(package_list))
        .route(
            "/packages/{package}",
            get(package_get).put(package_put).delete(package_remove),
        )
        .method_not_allowed_fallback(async || {
            refused(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "this path takes no such method",
            )
        })
        .fallback(async || not_found("no endpoint here"))
}

/// The projects, each the client's, answered from the [`Host`] in each request's extensions.
/// Making a sandbox of a package, answered from the [`Host`] in its extensions: in the project
/// its id names, or by its name in the one the request names.
pub fn package_sandboxes() -> Router {
    Router::new()
        .route(
            "/packages/{package}/sandboxes/",
            post(package_sandbox_create),
        )
        .method_not_allowed_fallback(async || {
            refused(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "this path takes no such method",
            )
        })
}

pub fn projects() -> Router {
    Router::new()
        .route("/projects/", get(project_list).post(project_create))
        .route(
            "/projects/{project}",
            get(project_get).delete(project_remove),
        )
}

type Answer = Result<Response, Refused>;

/// The client's project `named` names: `403` for one not here.
async fn here(host: &Host, named: &str) -> Result<Project, Refused> {
    host.project(Some(named))?
        .ok_or_else(|| forbidden(format!("no project here is {named}")))
}

/// `project` as the server answers it: the admin's to own, whoever's it is, and a user's of a
/// server over the same cache named so.
fn answer(project: Project) -> ProjectListOutputItem {
    ProjectListOutputItem {
        id: project.id.to_string(),
        owner: project.owner.user().map(str::to_owned),
        name: project.name,
        role: Role::Owner,
    }
}

/// Every project, the client's own among them, made if it is not there.
async fn project_list(Extension(host): Extension<Arc<Host>>) -> Answer {
    host.project(None)?;
    let listed = host.projects()?;
    Ok(json(&listed.into_iter().map(answer).collect::<Vec<_>>()))
}

/// Make a project: refused for [`DEFAULT_PROJECT`], the client's own.
async fn project_create(Extension(host): Extension<Arc<Host>>, request: Bytes) -> Answer {
    let args: ProjectCreateArgs = body(&request)?;
    if args.name == DEFAULT_PROJECT {
        return Err(invalid(format!(
            "{DEFAULT_PROJECT:?} is the client's own project, made for it"
        )));
    }
    let made = answer(host.create(&args.name)?);
    Ok(created(format!("/projects/{}", made.id), &made))
}

async fn project_get(
    Extension(host): Extension<Arc<Host>>,
    Segments(named): Segments<String>,
) -> Answer {
    Ok(json(&answer(here(&host, &named).await?)))
}

/// Remove a project and everything in it, its image jobs cancelled: refused while a sandbox
/// lives in it. The client's own is made again, empty, as it is next reached.
async fn project_remove(
    Extension(host): Extension<Arc<Host>>,
    Segments(named): Segments<String>,
) -> Answer {
    let id = here(&host, &named).await?.id;
    if !host.close(&id) {
        return Err(refused(
            StatusCode::CONFLICT,
            "in_use",
            format!("a sandbox lives in project {named}"),
        ));
    }
    // Forgotten under the lock a record changes under, so that no change of a server beside
    // this one writes it back.
    let store = host.store().clone();
    let removed = tokio::task::spawn_blocking(move || {
        {
            let _lock = store.lock()?;
            store.forget(&id)?;
        }
        store.remove(&id)
    })
    .await;
    // Once removed, its id stays taken: no id is given again, and a request that read the
    // record before it was forgotten makes no home for it.
    if !matches!(removed, Ok(Ok(()))) {
        host.release(&id);
    }
    removed.map_err(internal)??;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn image_job_list(Extension(home): Extension<Arc<Home>>) -> Answer {
    let jobs = home.image_jobs.lock().unwrap();
    let listed: Vec<_> = jobs
        .values()
        .map(|(job, _)| job.job.lock().unwrap().clone())
        .collect();
    Ok(json(&listed))
}

/// Start a job of `kind` for `reference`: `work`, given what logs a line of it, run until it
/// ends or is cancelled, the image it makes then tagged `tags` where it names one. Its tag's
/// change and its end run to their end once begun, a cancel waiting for them ([`cancel`]); a
/// job cancelled first leaves its tag be.
fn image_job<Fut>(
    home: &Home,
    kind: ImageJobKind,
    reference: String,
    tags: Option<Reference>,
    work: impl FnOnce(Box<dyn FnMut(String) + Send>) -> Fut,
) -> Answer
where
    Fut: Future<Output = Result<Digest, Failure>> + Send + 'static,
{
    let mut jobs = home.image_jobs.lock().unwrap();
    // Under the jobs' lock, which closing the home cancels them under after.
    if home.closed.load(Ordering::SeqCst) {
        return Err(forbidden("this project is being removed"));
    }
    let id = pick(|id| jobs.contains_key(id));
    let job = Job::new(
        ImageJob {
            id: id.clone(),
            kind,
            reference,
            running: true,
            digest: None,
            error: None,
        },
        ImageJobEntry::Truncated {},
    );
    let logged = Arc::clone(&job);
    let work = work(Box::new(move |line| logged.write(ImageJobEntry::Log(line))));
    let ended = Arc::clone(&job);
    let gate = Arc::new(tokio::sync::Mutex::new(false));
    let (closed, images) = (Arc::clone(&gate), home.images.clone());
    let task = tokio::spawn(async move {
        let worked = work.await;
        let ending = tokio::spawn(async move {
            let cancelled = closed.lock().await;
            if *cancelled {
                return;
            }
            let done = match (worked, tags) {
                (Ok(digest), Some(reference)) => {
                    let tagged = digest.clone();
                    let tagging = move || images.insert_tag(&reference, &tagged);
                    match tokio::task::spawn_blocking(tagging).await {
                        Ok(Ok(())) => Ok(digest),
                        Ok(Err(e)) => Err(e.into()),
                        Err(e) => Err(e.into()),
                    }
                }
                (worked, _) => worked,
            };
            let end = match done {
                Ok(digest) => ImageJobEnd {
                    digest: Some(digest.to_string()),
                    error: None,
                },
                Err(e) => ImageJobEnd {
                    digest: None,
                    error: Some(e.to_string()),
                },
            };
            ended.end(
                |job| {
                    job.running = false;
                    job.digest.clone_from(&end.digest);
                    job.error.clone_from(&end.error);
                },
                ImageJobEntry::End(end.clone()),
            );
        });
        (ending.await).unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
    });
    let stop = Stop {
        task: task.abort_handle(),
        gate,
    };
    jobs.insert(id.clone(), (Arc::clone(&job), stop));
    Ok(created(
        format!("/images/jobs/{id}"),
        &*job.job.lock().unwrap(),
    ))
}

async fn image_pull(Extension(home): Extension<Arc<Home>>, Whole(request): Whole) -> Answer {
    let args: ImagePullArgs = body(&request)?;
    let reference = reference(&args.reference)?;
    let images = home.images.clone();
    image_job(
        &home,
        ImageJobKind::Pull,
        args.reference,
        Some(reference.clone()),
        move |report| async move {
            let registry = RegistryClient::new(images.clone(), args.auth);
            let (_, image) = registry.pull(&reference, report).await?;
            Ok(image)
        },
    )
}

async fn image_push(Extension(home): Extension<Arc<Home>>, Whole(request): Whole) -> Answer {
    let args: ImagePushArgs = body(&request)?;
    let reference = reference(&args.reference)?;
    let images = home.images.clone();
    image_job(
        &home,
        ImageJobKind::Push,
        args.reference,
        None,
        move |report| async move {
            let registry = RegistryClient::new(images, args.auth);
            Ok(registry.push(&reference, report).await?)
        },
    )
}

async fn copy_context(
    Extension(home): Extension<Arc<Home>>,
    axum::extract::Path(digest): axum::extract::Path<String>,
    request: Request,
) -> Result<StatusCode, Refused> {
    let (parts, body) = request.into_parts();
    home.images
        .copy_context(parts.method, digest, body)
        .await
        .map_err(|(status, code, message)| refused(status, code, message))
}

async fn image_build(Extension(home): Extension<Arc<Home>>, Whole(request): Whole) -> Answer {
    let args: ImageBuildArgs = body(&request)?;
    args.check_secrets().map_err(invalid)?;
    let reference = reference(&args.reference)?;
    if args.recipe.base != "scratch" {
        self::reference(&args.recipe.base)?;
    }
    // A COPY reads this machine's files, the client's own, from where the client names them.
    for step in &args.recipe.steps {
        if let Step::Copy { from, .. } = step
            && !Path::new(from).is_absolute()
        {
            return Err(invalid(format!(
                "COPY {from}: a source is an absolute path on this machine"
            )));
        }
    }
    let (images, vm) = (home.images.clone(), home.vm.clone());
    let recipe = args.recipe;
    let contexts = images.hold_contexts(&recipe.steps).await.map_err(invalid)?;
    image_job(
        &home,
        ImageJobKind::Build,
        args.reference,
        Some(reference),
        move |mut report| async move {
            let _contexts = contexts;
            let (mut image, mut layers, _base) = base(&images, &recipe.base, &mut report).await?;
            let steps = recipe.steps.len();
            for (index, step) in recipe.steps.iter().enumerate() {
                report(format!("STEP {}/{steps}: {step}", index + 1));
                build_step_with_secrets(
                    &images,
                    &mut image,
                    &mut layers,
                    step,
                    &args.secrets,
                    (
                        &vm,
                        &MachineSpec {
                            vcpus: DEFAULT_VCPUS,
                            ram_mib: DEFAULT_MEMORY_MIB,
                            gpu: false,
                            gpu_memory_mib: None,
                            network: true,
                            outward: None,
                            egress_policy: None,
                        },
                    ),
                    &mut report,
                )
                .await?;
            }
            let digest =
                tokio::task::spawn_blocking(move || images.insert_image(&image, &layers)).await??;
            Ok(digest)
        },
    )
}

/// A build's base: its config and layers, and its image held for as long as the build runs.
/// Nothing for `scratch`, as in a Dockerfile; else the image tagged `base` here, or the one
/// pulled into the store now, anonymously, and left untagged: a build tags only what it builds.
/// Its config names it as what the build is based on ([`based_on`]).
async fn base(
    images: &ImageStore,
    base: &str,
    report: &mut (impl FnMut(String) + Send),
) -> Result<(ImageConfiguration, Vec<Digest>, Option<ImageHold>), Failure> {
    if base == "scratch" {
        let mut image = ImageConfiguration::default();
        image.set_os(Os::Linux);
        return Ok((image, Vec::new(), None));
    }
    let reference: Reference = base.parse().map_err(|e| format!("base {base}: {e}"))?;
    let image = match images.get_tag(&reference)? {
        Some(digest) if images.get_image(&digest)?.is_some() => digest,
        _ => {
            RegistryClient::new(images.clone(), None)
                .pull(&reference, report)
                .await?
                .1
        }
    };
    let held = images.hold_image(&image)?;
    let (mut config, layers) = images
        .get_image(&image)?
        .ok_or_else(|| ImageStoreError::Missing(image.clone()))?;
    based_on(&mut config, base, &image);
    Ok((config, layers, Some(held)))
}

async fn image_job_get(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
) -> Answer {
    let jobs = home.image_jobs.lock().unwrap();
    match jobs.get(&id) {
        Some((job, _)) => Ok(job.answer()),
        None => Err(not_found(format!("no image job here has the id {id}"))),
    }
}

/// Cancel it if it runs, leaving no tag changed, and remove it.
async fn image_job_remove(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
) -> Answer {
    let removed = home.image_jobs.lock().unwrap().remove(&id);
    let (job, stop) =
        removed.ok_or_else(|| not_found(format!("no image job here has the id {id}")))?;
    cancel(&job, &stop).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// What stops an image job: its task, and the gate its tag's change and its end pass, closed
/// (`true`) once it is cancelled.
struct Stop {
    task: AbortHandle,
    gate: Arc<tokio::sync::Mutex<bool>>,
}

/// Stop `job`, leaving no tag changed, end it as cancelled, and remove its log. One whose tag's
/// change is under way is waited for and ends as that does, the cancel coming after it.
async fn cancel(job: &ImageJobOf, stop: &Stop) {
    stop.task.abort();
    *stop.gate.lock().await = true;
    end_cancelled(job);
}

/// [`cancel`], as its home closes: a tag's change under way goes on, not waited for.
fn cancel_now(job: &ImageJobOf, stop: &Stop) {
    stop.task.abort();
    if let Ok(mut gate) = stop.gate.try_lock() {
        *gate = true;
    }
    end_cancelled(job);
}

/// End `job` as cancelled, if it has not ended, and remove its log.
fn end_cancelled(job: &ImageJobOf) {
    job.end(
        |job| (job.running, job.error) = (false, Some("cancelled".into())),
        ImageJobEntry::End(ImageJobEnd {
            digest: None,
            error: Some("cancelled".into()),
        }),
    );
    job.remove();
}

async fn image_job_events(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
    headers: HeaderMap,
) -> Answer {
    let job = home
        .image_jobs
        .lock()
        .unwrap()
        .get(&id)
        .map(|(job, _)| Arc::clone(job));
    let job = job.ok_or_else(|| not_found(format!("no image job here has the id {id}")))?;
    Ok(job.events(&headers))
}

/// Delete what no reference and no sandbox needs, once it is too old to be what a pull, push
/// or build in flight is putting together.
async fn image_prune(Extension(home): Extension<Arc<Home>>) -> Answer {
    let pruned = tokio::task::spawn_blocking(move || {
        let pruned = home.registry.prune(PRUNE_GRACE);
        // A snapshot of an image pruned is restored from no more.
        Sandbox::sweep_snapshots(&home.root, &home.vm);
        pruned
    })
    .await??;
    Ok(json(&ImagePruneOutput {
        images: pruned.images.iter().map(Digest::to_string).collect(),
        reclaimed: pruned.reclaimed,
    }))
}

fn volume(volume: &Volume) -> VolumeListOutputItem {
    VolumeListOutputItem {
        name: volume.name().to_owned(),
        size: volume.size(),
    }
}

async fn volume_list(Extension(home): Extension<Arc<Home>>) -> Answer {
    let mut listed = Vec::new();
    for opened in home.volumes.volumes()? {
        listed.push(volume(&opened?));
    }
    Ok(json(&listed))
}

async fn volume_create(Extension(home): Extension<Arc<Home>>, Whole(request): Whole) -> Answer {
    let args: VolumeCreateArgs = body(&request)?;
    let name = args
        .name
        .unwrap_or_else(|| pick(|name| home.volumes.open(name).is_ok()));
    let name = home.volumes.create(&name)?.name().to_owned();
    Ok(created(
        format!("/volumes/{name}"),
        &volume(&home.volumes.open(&name)?),
    ))
}

async fn volume_get(
    Extension(home): Extension<Arc<Home>>,
    Segments(name): Segments<String>,
) -> Answer {
    Ok(json(&volume(&home.volumes.open(&name)?)))
}

async fn volume_remove(
    Extension(home): Extension<Arc<Home>>,
    Segments(name): Segments<String>,
) -> Answer {
    home.volumes.remove(&name)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn volume_source_list(
    Extension(home): Extension<Arc<Home>>,
    Segments(name): Segments<String>,
) -> Answer {
    let volume = home.volumes.open(&name)?;
    let listed: Vec<_> = volume
        .sources()
        .iter()
        .map(|source| VolumeSource {
            path: source.path.clone(),
            source_type: source.source.source_type(),
        })
        .collect();
    Ok(json(&listed))
}

async fn volume_source_create(
    Extension(home): Extension<Arc<Home>>,
    Segments((name, path)): Segments<(String, String)>,
    Whole(request): Whole,
) -> Answer {
    let args: VolumeSourceCreateArgs = body(&request)?;
    let source_type = args.source.source_type();
    home.volumes
        .open(&name)?
        .add_source(path.clone(), args.source)?;
    let location = format!("/volumes/{name}/sources/{path}");
    Ok(created(location, &VolumeSource { path, source_type }))
}

async fn volume_source_remove(
    Extension(home): Extension<Arc<Home>>,
    Segments((name, path)): Segments<(String, String)>,
) -> Answer {
    home.volumes.open(&name)?.remove_source(&path)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A request to the files of a volume, over WebDAV.
async fn volume_files(
    Extension(home): Extension<Arc<Home>>,
    Segments(segments): Segments<HashMap<String, String>>,
    request: axum::extract::Request,
) -> Response {
    home.files.volume(&segments["name"], request).await
}

/// A request to the files of a sandbox, over WebDAV, asked of its machine, booted again if it
/// was parked: one whose machine has exited answers `409`.
async fn sandbox_files(
    Extension(home): Extension<Arc<Home>>,
    Segments(segments): Segments<HashMap<String, String>>,
    request: axum::extract::Request,
) -> Answer {
    let id = &segments["id"];
    let sandbox = home.sandbox(id)?;
    // In use from here until the answer has been sent, booting it again if it was parked.
    let activity = sandbox.activity();
    let machine = sandbox.machine().await?;
    Ok(home.files.sandbox(id, machine, activity, request).await)
}

/// Every sandbox; with `?name=`, the one named so, if any.
async fn sandbox_list(Extension(home): Extension<Arc<Home>>, RawQuery(query): RawQuery) -> Answer {
    let name = query.as_deref().and_then(|query| {
        form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "name")
            .map(|(_, name)| name.into_owned())
    });
    let sandboxes = home.sandboxes.lock().unwrap();
    let listed: Vec<_> = sandboxes
        .values()
        .filter(|held| name.is_none() || held.sandbox.name() == name.as_deref())
        .map(Held::answer)
        .collect();
    Ok(json(&listed))
}

async fn sandbox_create(Extension(home): Extension<Arc<Home>>, Whole(request): Whole) -> Answer {
    let args: SandboxCreateArgs = body(&request)?;
    let answer = home.create(args).await?;
    Ok(created(format!("/sandboxes/{}", answer.id), &answer))
}

async fn package_list(Extension(home): Extension<Arc<Home>>) -> Answer {
    Ok(json(&home.packages.list()?))
}

async fn package_get(
    Extension(home): Extension<Arc<Home>>,
    Segments(named): Segments<String>,
) -> Answer {
    let package = home.packages.get(&named)?;
    Ok(json(&package.ok_or_else(|| {
        not_found(format!("no package here is {named}"))
    })?))
}

/// `PUT /packages/{name}`: refused for an image or a volume not here, as a sandbox's `POST` is,
/// before it is kept.
async fn package_put(
    Extension(home): Extension<Arc<Home>>,
    Segments(name): Segments<String>,
    Whole(request): Whole,
) -> Answer {
    let args: PackagePutArgs = body(&request)?;
    // The tag is asked of once the packages hold still, as the package is kept.
    let steady = home.packages.steady();
    let here = match &args.sandbox.image {
        ImageName::Tag { tag } => {
            let reference: Reference = tag
                .parse()
                .map_err(|e| invalid(format!("sandbox: image: {tag}: {e}")))?;
            home.images.get_tag(&reference)?.is_some()
        }
        ImageName::Digest { digest } => {
            let digest: Digest = digest
                .parse()
                .map_err(|e| invalid(format!("sandbox: image: {digest}: {e}")))?;
            let digest = home.images.get_image_origin(&digest)?.unwrap_or(digest);
            home.images.get_image(&digest)?.is_some()
        }
    };
    if !here {
        return Err(not_found("no image here is the package's: pull it first"));
    }
    for named in (args.sandbox.volumes.iter()).filter_map(|asked| asked.volume.as_ref()) {
        home.volumes.open(named)?;
    }
    let project = home.project;
    let (package, made) = steady.put(&name, args, &home.vm, || {
        format!("{project}.{}", uuid::Uuid::new_v4().simple())
    })?;
    Ok(match made {
        true => created(format!("/packages/{}", package.id), &package),
        false => json(&package),
    })
}

async fn package_remove(
    Extension(home): Extension<Arc<Home>>,
    Segments(named): Segments<String>,
) -> Answer {
    match home.packages.remove(&named)? {
        true => Ok(StatusCode::NO_CONTENT.into_response()),
        false => Err(not_found(format!("no package here is {named}"))),
    }
}

/// `POST /packages/{package}/sandboxes/`: the sandbox, made as the package says, by the one client
/// stdio has.
async fn package_sandbox_create(
    Extension(host): Extension<Arc<Host>>,
    Segments(named): Segments<String>,
    headers: HeaderMap,
    Whole(request): Whole,
) -> Answer {
    let by_id = (named.split_once('.')).and_then(|(project, _)| project.parse::<ProjectId>().ok());
    let home = match by_id {
        // A project not here is given no home.
        Some(project) if host.store().read(&project).map_err(internal)?.is_none() => {
            return Err(not_found(format!("no package here is {named}")));
        }
        Some(project) => host
            .home_of(&project)
            .map_err(|e| internal(format!("making project {project}'s home: {e:#}")))?
            .ok_or_else(|| not_found(format!("no package here is {named}")))?,
        None => host.home(&headers).await?,
    };
    let package = home.packages.get(&named)?;
    let package = package.ok_or_else(|| not_found(format!("no package here is {named}")))?;
    let args: PackageSandboxCreateArgs = body(&request)?;
    let made = virtx_uvm::package_sandbox_args(&package, args)?;
    let sandbox = home.create(made).await?;
    Ok(created(format!("/sandboxes/{}", sandbox.id), &sandbox))
}

async fn sandbox_get(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
) -> Answer {
    let sandboxes = home.sandboxes.lock().unwrap();
    let held = sandboxes
        .get(&id)
        .ok_or_else(|| not_found(format!("no sandbox here has the id {id}")))?;
    Ok(json(&held.answer()))
}

/// `PATCH /sandboxes/{id}`: its vCPUs and memory from its VM's next boot on, its VM parked now
/// if it is up and nothing uses it, and refused `409`, `in_use`, if something does; its disk
/// grown, never shrunk, as its VM next boots, without parking it. Answered as `GET` answers it,
/// with `up` ([`virtx_uvm::resize_answer`]).
async fn sandbox_resize(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
    Whole(request): Whole,
) -> Answer {
    let args: SandboxResizeArgs = body(&request)?;
    let (sandbox, ports) = {
        let sandboxes = home.sandboxes.lock().unwrap();
        let held = sandboxes
            .get(&id)
            .ok_or_else(|| not_found(format!("no sandbox here has the id {id}")))?;
        (Arc::clone(&held.sandbox), held.ports.clone())
    };
    let resized = sandbox.resize(&args).await?;
    Ok(json(&virtx_uvm::resize_answer(&virtx_core::Sandbox {
        ports,
        ..resized
    })))
}

async fn sandbox_remove(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
) -> Answer {
    home.remove_sandbox(&id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `/sandboxes/{id}/ports/{port}`, a WebSocket to the port in the sandbox, as
/// [`virtx_uvm::ports::port`] answers it: beside the port's `url`, for a client that carries its
/// connections over its own connection to this server.
async fn sandbox_port(
    Extension(home): Extension<Arc<Home>>,
    Segments((id, port)): Segments<(String, u16)>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Answer {
    let sandbox = home.sandbox(&id)?;
    Ok(virtx_uvm::ports::port(&sandbox, port, upgrade)?)
}

/// `/sandboxes/{id}/client-ports/{port}`, a WebSocket of `virtx.tcp` that takes the port on
/// local, as [`virtx_uvm::ports::client_port`] answers it.
async fn sandbox_client_port(
    Extension(home): Extension<Arc<Home>>,
    Segments((id, port)): Segments<(String, u16)>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Answer {
    let sandbox = home.sandbox(&id)?;
    Ok(virtx_uvm::ports::client_port(sandbox, port, upgrade)?)
}

async fn sandbox_job_list(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
) -> Answer {
    Ok(json(&home.sandbox(&id)?.jobs()))
}

/// `POST /sandboxes/{id}/jobs/exec/`, answered with the job -- or, to a request that accepts
/// `text/event-stream`, `201` with the job as the first event and then its log, and its path in
/// `Location`: its output and end with no second request.
async fn sandbox_exec(
    Extension(home): Extension<Arc<Home>>,
    Segments(id): Segments<String>,
    headers: HeaderMap,
    Whole(request): Whole,
) -> Answer {
    let args: SandboxExecArgs = body(&request)?;
    if args.cmd.is_empty() {
        return Err(invalid("cmd: an exec names a command"));
    }
    let sandbox = home.sandbox(&id)?;
    let job = sandbox.exec(args).await?;
    let answered = job.get();
    let location = format!("/sandboxes/{id}/jobs/{}", answered.id);
    if !accepts_event_stream(&headers) {
        return Ok(created(location, &answered));
    }
    let log = Arc::clone(job.log()).events_led_by(&SandboxExecItem::Job(answered));
    Ok((
        StatusCode::CREATED,
        [
            (header::LOCATION, location),
            (header::CONTENT_TYPE, "text/event-stream".to_owned()),
        ],
        Body::from_stream(log),
    )
        .into_response())
}

async fn sandbox_job_get(
    Extension(home): Extension<Arc<Home>>,
    Segments((id, job)): Segments<(String, String)>,
) -> Answer {
    Ok(json(&home.sandbox(&id)?.job(&job)?.get()))
}

/// Kill it if it runs, and remove it.
async fn sandbox_job_remove(
    Extension(home): Extension<Arc<Home>>,
    Segments((id, job)): Segments<(String, String)>,
) -> Answer {
    home.sandbox(&id)?.remove_job(&job)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn sandbox_job_signal(
    Extension(home): Extension<Arc<Home>>,
    Segments((id, job)): Segments<(String, String)>,
    Whole(request): Whole,
) -> Answer {
    let args: SandboxSignalArgs = body(&request)?;
    let signal = signal_number(&args.signal)
        .ok_or_else(|| invalid(format!("signal: no signal is named {}", args.signal)))?;
    home.sandbox(&id)?.signal(&job, signal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The seconds a write to a job's stdin turned away for now asks to wait: room comes as its
/// process reads.
const STDIN_FULL_RETRY: u16 = 1;

/// Write to the stdin of a job started with one, and close it if `eof`: answered once it is in
/// the process's stdin, which takes a pipe's worth before the process reads any. Refused `409`,
/// `ended`, for one started without, one whose stdin is closed, one that has ended, and a write
/// its process closed its stdin under, which says how much of it went in. Turned away for now,
/// `503`, `capacity`, where the machine already holds as many writes to it as it takes, none of
/// it taken.
async fn sandbox_job_stdin(
    Extension(home): Extension<Arc<Home>>,
    Segments((id, job)): Segments<(String, String)>,
    Whole(request): Whole,
) -> Answer {
    let args: SandboxStdinArgs = body(&request)?;
    let sandbox = home.sandbox(&id)?;
    sandbox
        .write_stdin(&job, args.data.unwrap_or_default(), args.eof)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn sandbox_job_events(
    Extension(home): Extension<Arc<Home>>,
    Segments((id, job)): Segments<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    Ok(events(home.sandbox(&id)?.job(&job)?.log(), &headers))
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

fn reference(reference: &str) -> Result<Reference, Refused> {
    reference
        .parse()
        .map_err(|e| invalid(format!("{reference}: {e}")))
}

/// The most a request's body may be, but a file's, which is streamed: `413` `too_large` past it.
const BODY_LIMIT: usize = 2 << 20;

/// A request's body, whole: refused `413` `too_large` past [`BODY_LIMIT`], and `400` `invalid` if
/// it broke off, as any refusal here is, in the protocol's envelope rather than as text.
///
/// A body past the limit is still read to its end, and what comes after the limit let go of as
/// it comes, before it is refused, as `virtx-server-tcp` reads one: there a connection closed
/// with a body unread is reset, and a client still sending never sees the `413`. This server's
/// one connection is HTTP/2 over the process's pipes, where that does not happen; the body is
/// read to its end here too, so the two servers answer it alike.
struct Whole(Bytes);

impl<S: Send + Sync> FromRequest<S> for Whole {
    type Rejection = Refused;

    async fn from_request(request: Request, _: &S) -> Result<Self, Refused> {
        let mut body = request.into_body();
        let mut whole = Vec::new();
        let mut over = false;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| invalid(format!("the body broke off: {e}")))?;
            let Ok(data) = frame.into_data() else {
                continue;
            };
            if over {
                continue;
            }
            if whole.len() + data.len() > BODY_LIMIT {
                over = true;
                whole = Vec::new();
                continue;
            }
            whole.extend_from_slice(&data);
        }
        if over {
            return Err(refused(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                format!(
                    "the body is over the server's limit of {} MiB",
                    BODY_LIMIT >> 20
                ),
            ));
        }
        Ok(Whole(Bytes::from(whole)))
    }
}

/// A path's segments read as a `T`, as axum's `Path` reads them: refused `400` `invalid` when they
/// do not read as one, in the protocol's envelope and the server's words.
struct Segments<T>(T);

impl<T, S> FromRequestParts<S> for Segments<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = Refused;

    async fn from_request_parts(
        parts: &mut http::request::Parts,
        state: &S,
    ) -> Result<Self, Refused> {
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(segments)) => Ok(Segments(segments)),
            Err(e) if e.status().is_server_error() => Err(internal(e.body_text())),
            Err(e) => Err(invalid(unread_path(&e))),
        }
    }
}

/// Why a path's segments did not read, naming the segment and what it takes.
fn unread_path(rejection: &axum::extract::rejection::PathRejection) -> String {
    use axum::extract::path::ErrorKind;
    use axum::extract::rejection::PathRejection;
    let PathRejection::FailedToDeserializePathParams(failed) = rejection else {
        return "the path does not read".to_owned();
    };
    match failed.kind() {
        ErrorKind::ParseErrorAtKey {
            key,
            value,
            expected_type,
        } => format!("{key}: {}, not {value:?}", described_type(expected_type)),
        ErrorKind::ParseErrorAtIndex {
            value,
            expected_type,
            ..
        }
        | ErrorKind::ParseError {
            value,
            expected_type,
        } => format!("the path: {}, not {value:?}", described_type(expected_type)),
        ErrorKind::InvalidUtf8InPathParam { key } => {
            format!("{key}: UTF-8 once its escapes are read, and it is not")
        }
        _ => "the path does not read".to_owned(),
    }
}

/// `request` read as a `T`; refused naming the member that does not read and what it takes, or
/// one it does not know.
fn body<T: DeserializeOwned>(request: &Bytes) -> Result<T, Refused> {
    let args = from_body(request).map_err(invalid)?;
    match virtx_core::unknown_member::<T>(request) {
        Some(member) => Err(invalid(format!("{member}: not a member"))),
        None => Ok(args),
    }
}

/// `value` as a JSON body.
fn json(value: &impl Serialize) -> Response {
    let body = serde_json::to_vec(value).expect("an answer serializes");
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// `value`, made at `location`.
fn created(location: String, value: &impl Serialize) -> Response {
    (
        StatusCode::CREATED,
        [(header::LOCATION, location)],
        json(value),
    )
        .into_response()
}

/// Why an image job failed, for a person.
type Failure = Box<dyn std::error::Error + Send + Sync>;

/// A refusal: its status, `code` and `message`, the members its error has beside them, and the
/// seconds its `Retry-After` asks, if any.
pub struct Refused(
    StatusCode,
    &'static str,
    String,
    serde_json::Map<String, serde_json::Value>,
    Option<u16>,
);

pub fn refused(status: StatusCode, code: &'static str, message: impl Display) -> Refused {
    Refused(
        status,
        code,
        message.to_string(),
        serde_json::Map::new(),
        None,
    )
}

impl Refused {
    /// It with `name` beside its `code` and `message`.
    fn with(mut self, name: &str, value: impl Into<serde_json::Value>) -> Refused {
        self.3.insert(name.to_owned(), value.into());
        self
    }

    /// It asking to be sent again after `seconds`.
    fn after(mut self, seconds: u16) -> Refused {
        self.4 = Some(seconds);
        self
    }
}

pub fn forbidden(message: impl Display) -> Refused {
    refused(StatusCode::FORBIDDEN, "forbidden", message)
}

pub fn invalid(message: impl Display) -> Refused {
    refused(StatusCode::BAD_REQUEST, "invalid", message)
}

fn not_found(message: impl Display) -> Refused {
    refused(StatusCode::NOT_FOUND, "not_found", message)
}

pub fn internal(message: impl Display) -> Refused {
    refused(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let Refused(status, code, message, members, after) = self;
        let mut error = serde_json::json!({"code": code, "message": message});
        error.as_object_mut().unwrap().extend(members);
        let body = serde_json::json!({ "error": error });
        let mut response = (status, json(&body)).into_response();
        if let Some(seconds) = after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

/// The refusal an operation on the host's files that failed with `e` is.
fn io_refused(e: &std::io::Error, message: impl Display) -> Refused {
    match e.kind() {
        std::io::ErrorKind::NotFound => not_found(message),
        std::io::ErrorKind::AlreadyExists => refused(StatusCode::CONFLICT, "exists", message),
        _ => internal(message),
    }
}

impl From<ProjectError> for Refused {
    fn from(e: ProjectError) -> Refused {
        match &e {
            ProjectError::InvalidName(_) => invalid(e),
            ProjectError::Unknown(_) => forbidden(e),
            ProjectError::AlreadyExists(_) => refused(StatusCode::CONFLICT, "exists", e),
            ProjectError::NoOwner(_) => refused(StatusCode::CONFLICT, "in_use", e),
            ProjectError::Io { .. } | ProjectError::Other(_) => internal(e),
        }
    }
}

impl From<VolumeError> for Refused {
    fn from(e: VolumeError) -> Refused {
        match &e {
            VolumeError::InvalidName(_)
            | VolumeError::InvalidPath(_)
            | VolumeError::Refused(_)
            | VolumeError::Source(_) => invalid(e),
            VolumeError::Unknown(_) | VolumeError::NoSource { .. } => not_found(e),
            VolumeError::AlreadyExists(_) | VolumeError::SourceExists(_) => {
                refused(StatusCode::CONFLICT, "exists", e)
            }
            VolumeError::InUse(_) => refused(StatusCode::CONFLICT, "in_use", e),
            VolumeError::Io { source, .. } => io_refused(source, &e),
            VolumeError::Origins(..) => internal(e),
        }
    }
}

impl From<ImageStoreError> for Refused {
    fn from(e: ImageStoreError) -> Refused {
        match &e {
            ImageStoreError::Missing(_) => not_found(e),
            ImageStoreError::InUse(..) => refused(StatusCode::CONFLICT, "in_use", e),
            ImageStoreError::Io { source, .. } => io_refused(source, &e),
            ImageStoreError::Fstree(_) | ImageStoreError::Malformed(_) => internal(e),
        }
    }
}

/// What booting a sandbox's machine, or sending it a command or a signal, fails with.
impl From<MachineError> for Refused {
    fn from(e: MachineError) -> Refused {
        match &e {
            MachineError::NoCommand | MachineError::MountPoint { .. } => invalid(e),
            MachineError::DidNotStart { .. } => {
                refused(StatusCode::INTERNAL_SERVER_ERROR, "boot_failed", e)
            }
            _ => internal(e),
        }
    }
}

impl From<SandboxError> for Refused {
    fn from(e: SandboxError) -> Refused {
        match e {
            SandboxError::Invalid(_) => invalid(e),
            SandboxError::NotFound(_) => not_found(e),
            SandboxError::Exists(_) => refused(StatusCode::CONFLICT, "exists", e),
            SandboxError::Unsupported(_) => {
                refused(StatusCode::UNPROCESSABLE_ENTITY, "unsupported", e)
            }
            SandboxError::NotStarted(_) => {
                refused(StatusCode::UNPROCESSABLE_ENTITY, "not_started", e)
            }
            SandboxError::Ended | SandboxError::JobEnded(_) => {
                refused(StatusCode::CONFLICT, "ended", e)
            }
            SandboxError::StdinCut { bytes, .. } => {
                refused(StatusCode::CONFLICT, "ended", e).with("written", bytes)
            }
            // Nothing was taken, and room comes as the process reads: sent again, as any
            // `capacity` is.
            SandboxError::StdinFull => {
                refused(StatusCode::SERVICE_UNAVAILABLE, "capacity", e).after(STDIN_FULL_RETRY)
            }
            SandboxError::Image(e) => e.into(),
            SandboxError::Io { .. } => internal(e),
            SandboxError::Volume(e) => e.into(),
            SandboxError::Backend(e) => internal(e),
            SandboxError::Machine(e) => e.into(),
            SandboxError::Join(e) => e.into(),
            // Where whatever embeds this sets an admission: the protocol's refusal.
            SandboxError::NoRoom(_) => refused(StatusCode::SERVICE_UNAVAILABLE, "capacity", e),
            SandboxError::InUse(_) => refused(StatusCode::CONFLICT, "in_use", e),
        }
    }
}

impl From<tokio::task::JoinError> for Refused {
    fn from(e: tokio::task::JoinError) -> Refused {
        internal(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_volume_refused_at_its_mount_point_names_the_invalid_path() {
        let error = MachineError::MountPoint {
            volume: "data".into(),
            at: "/var/run".into(),
            why: "the path crosses a symbolic link",
        };
        let response = Refused::from(SandboxError::Machine(error)).into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "invalid");
        assert_eq!(
            body["error"]["message"],
            "volume data at /var/run: the path crosses a symbolic link"
        );
    }

    /// A write its process closed its stdin under part-way is `409`, `ended`, with how much of
    /// it went in as `written`; no other refusal carries it.
    #[tokio::test]
    async fn a_write_cut_part_way_says_how_much_went_in() {
        let answered = async |refusal: Refused| {
            let response = refusal.into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };
        let cut = answered(SandboxError::StdinCut { bytes: 5, of: 9 }.into()).await;
        assert_eq!(
            cut,
            serde_json::json!({"error": {
                "code": "ended",
                "message": "the job's stdin closed after 5 of the 9 bytes written to it",
                "written": 5,
            }})
        );
        let ended = answered(SandboxError::JobEnded("the job has ended").into()).await;
        assert_eq!(
            ended,
            serde_json::json!({"error": {"code": "ended", "message": "the job has ended"}})
        );
    }

    /// A write the machine holds no room for is turned away for now, as `capacity`, with a
    /// `Retry-After`: not `ended`, which would say the stdin takes nothing more.
    #[tokio::test]
    async fn a_write_with_no_room_for_it_is_turned_away_for_now() {
        let response = Refused::from(SandboxError::StdinFull).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "capacity");
        assert_eq!(body["error"].as_object().unwrap().len(), 2, "{body}");
    }
}
