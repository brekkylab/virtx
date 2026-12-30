//! [`Client`] and its methods, one a request.

use std::sync::{PoisonError, RwLock};
#[cfg(not(target_arch = "wasm32"))]
use std::{io, path::PathBuf};

use bytes::Bytes;
use futures_util::Stream;
use http::{HeaderMap, HeaderName, HeaderValue};
#[cfg(not(target_arch = "wasm32"))]
use {
    crate::image::{Event, ImageDownloadOutput, ImageUploadOutput},
    tokio::process::Command,
};

use crate::{
    Auth, Error, LogEntry, PROJECT_HEADER,
    files::{DirEntry, FileRoot, Metadata},
    image::{
        self, ImageJob, ImageJobEntry, ImageListOutputItem, ImagePruneOutput, ImagePullArgs,
        ImagePushArgs, Recipe, RegistryAuth, oci,
    },
    package::{self, Package, PackagePutArgs, PackageSandboxCreateArgs},
    project::{
        self, ProjectCreateArgs, ProjectListOutputItem, ProjectMemberListOutputItem,
        ProjectMemberSetArgs, Role,
    },
    sandbox::{
        self, Sandbox, SandboxCreateArgs, SandboxExecArgs, SandboxExecItem, SandboxJob,
        SandboxJobEntry, SandboxResizeArgs, SandboxSignalArgs, SandboxStdinArgs,
    },
    volume::{
        self, RemoteSource, VolumeCreateArgs, VolumeListOutputItem, VolumeSource,
        VolumeSourceCreateArgs,
    },
};

/// A client of one server, over stdio or HTTP.
pub struct Client {
    wire: http_over_x::Client,
    /// The project every request names, over either transport: the user's own project while
    /// there is none.
    project: RwLock<Option<HeaderValue>>,
}

impl Client {
    fn new(wire: http_over_x::Client) -> Client {
        Client {
            wire,
            project: RwLock::new(None),
        }
    }

    /// Start `command`, a [`std::process::Command`] or a tokio one, as the server, and talk to
    /// it over its stdin and stdout: whatever `command` set for those two is replaced, and it
    /// runs in a process group of its own, out of reach of the terminal's Ctrl-C. The rest of it
    /// (arguments, environment, directory, stderr) is the caller's. Must be called inside a
    /// tokio runtime.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn spawn(command: impl Into<Command>) -> io::Result<Client> {
        http_over_x::Client::spawn(command).map(Client::new)
    }

    /// Talk to the server `wire` reaches, as over a server's stdio. Under the `test-util`
    /// feature, or in this crate's tests: a server served in the test's own process with
    /// [`http_over_x::Client::embed`].
    #[cfg(any(feature = "test-util", all(test, feature = "server")))]
    pub fn over(wire: http_over_x::Client) -> Client {
        Client::new(wire)
    }

    /// Reach the server at `url`, its base `http` or `https` URL, sending `auth`, the
    /// credentials it wants, with every request. Nothing is sent until the first request.
    /// Refused when a token would go in the clear: over `http` to any host but this machine.
    pub fn connect(url: &str, auth: Auth) -> Result<Client, Error> {
        Ok(Client::new(http_over_x::Client::connect(
            url,
            auth_sent(auth),
        )?))
    }

    /// Send `auth` with every request from now on, in place of what was given at
    /// [`connect`](Self::connect): a new token, when the server's are short-lived. A forwarder
    /// already open sends it with its next connection. Over stdio, where none is sent, nothing
    /// changes. Refused as at `connect`, the auth unchanged.
    pub fn set_auth(&self, auth: Auth) -> Result<(), Error> {
        Ok(self.wire.set_auth(auth_sent(auth))?)
    }

    /// Name `project` in every request from now on, over either transport -- a project of the
    /// user's by name, or any by its id. With `None`, none is named, for the user's own project,
    /// [`DEFAULT_PROJECT`](crate::DEFAULT_PROJECT). Refused for a name no header carries, the
    /// project unchanged.
    pub fn set_project(&self, project: Option<&str>) -> Result<(), Error> {
        let project = project
            .map(HeaderValue::from_str)
            .transpose()
            .map_err(|_| Error::Client(format!("{project:?} is no project's name")))?;
        *self.project.write().unwrap_or_else(PoisonError::into_inner) = project;
        Ok(())
    }

    /// What every request carries beside its own: the project, where one is set.
    pub(crate) fn headers(&self) -> HeaderMap {
        let project = self.project.read().unwrap_or_else(PoisonError::into_inner);
        let name = HeaderName::from_static(PROJECT_HEADER);
        HeaderMap::from_iter(project.clone().map(|project| (name, project)))
    }

    /// Send `request` to whichever endpoint its URI, a path under the server's base, names,
    /// naming the project set, as [`http_over_x::Client::send`] sends it.
    pub(crate) async fn send(
        &self,
        mut request: http::Request<http_over_x::Body>,
    ) -> Result<http::Response<http_over_x::Body>, Error> {
        request.headers_mut().extend(self.headers());
        Ok(self.wire.send(request).await?)
    }

    /// The client the requests go by, for what it speaks itself: JSON, a log, a WebSocket.
    pub(crate) fn wire(&self) -> &http_over_x::Client {
        &self.wire
    }

    /// The files of `root`, over WebDAV, naming the project set.
    fn files(&self, root: &FileRoot) -> http_over_x::webdav::Files<'_> {
        let (kind, name) = match root {
            FileRoot::Volume(name) => ("volumes", name),
            FileRoot::Sandbox(id) => ("sandboxes", id),
        };
        let base = format!("/{kind}/{}/files", http_over_x::segment(name));
        self.wire.webdav(&base, self.headers())
    }

    /// Every project the client has a role in, with the role.
    pub async fn list_project(&self) -> Result<Vec<ProjectListOutputItem>, Error> {
        project::client::list(self).await
    }

    /// Make the project `name`, the client its owner.
    pub async fn create_project(
        &self,
        name: impl Into<String>,
    ) -> Result<ProjectListOutputItem, Error> {
        let args = ProjectCreateArgs { name: name.into() };
        project::client::create(self, &args).await
    }

    /// The project `name` names -- a project of the user's by name, or any by its id -- with the
    /// client's role in it.
    pub async fn get_project(&self, name: impl AsRef<str>) -> Result<ProjectListOutputItem, Error> {
        project::client::get(self, name.as_ref()).await
    }

    /// Delete the project `name` names, as [`get_project`](Self::get_project) reads it, and
    /// everything in it.
    pub async fn remove_project(&self, name: impl AsRef<str>) -> Result<(), Error> {
        project::client::remove(self, name.as_ref()).await
    }

    /// The members of `project`, with their roles.
    pub async fn list_project_member(
        &self,
        project: impl AsRef<str>,
    ) -> Result<Vec<ProjectMemberListOutputItem>, Error> {
        project::client::list_member(self, project.as_ref()).await
    }

    /// Give `user` `role` in `project`, adding them if they are no member.
    pub async fn set_project_member(
        &self,
        project: impl AsRef<str>,
        user: impl AsRef<str>,
        role: Role,
    ) -> Result<ProjectMemberListOutputItem, Error> {
        let args = ProjectMemberSetArgs { role };
        project::client::set_member(self, project.as_ref(), user.as_ref(), &args).await
    }

    /// Take `user`'s role in `project` away.
    pub async fn remove_project_member(
        &self,
        project: impl AsRef<str>,
        user: impl AsRef<str>,
    ) -> Result<(), Error> {
        project::client::remove_member(self, project.as_ref(), user.as_ref()).await
    }

    /// Start building `recipe`, to point `reference` at what it builds. Its log is
    /// [`image_job_log`](Self::image_job_log)'s.
    pub async fn build_image(
        &self,
        recipe: Recipe,
        reference: impl Into<String>,
    ) -> Result<ImageJob, Error> {
        self.build_image_with_secrets(recipe, reference, Default::default())
            .await
    }

    /// Build with the contents of the recipe's secret mounts, keyed by id.
    pub async fn build_image_with_secrets(
        &self,
        recipe: Recipe,
        reference: impl Into<String>,
        secrets: std::collections::BTreeMap<String, String>,
    ) -> Result<ImageJob, Error> {
        image::client::build(self, recipe, reference.into(), secrets, None).await
    }

    /// Start pulling `reference` from its registry, to point it at what it pulls; without
    /// `auth` the server pulls anonymously. Its log is [`image_job_log`](Self::image_job_log)'s.
    pub async fn pull_image(
        &self,
        reference: impl Into<String>,
        auth: Option<RegistryAuth>,
    ) -> Result<ImageJob, Error> {
        let args = ImagePullArgs {
            reference: reference.into(),
            auth,
        };
        image::client::pull(self, &args).await
    }

    /// Start pushing the image `reference` points at to the registry `reference` names;
    /// without `auth` the server pushes anonymously. Its log is
    /// [`image_job_log`](Self::image_job_log)'s.
    pub async fn push_image(
        &self,
        reference: impl Into<String>,
        auth: Option<RegistryAuth>,
    ) -> Result<ImageJob, Error> {
        let args = ImagePushArgs {
            reference: reference.into(),
            auth,
        };
        image::client::push(self, &args).await
    }

    /// Every image job the server holds.
    pub async fn list_image_job(&self) -> Result<Vec<ImageJob>, Error> {
        image::client::list_job(self).await
    }

    /// The image job `id`.
    pub async fn get_image_job(&self, id: impl AsRef<str>) -> Result<ImageJob, Error> {
        image::client::get_job(self, id.as_ref()).await
    }

    /// Cancel the image job `id` if it runs, and forget it.
    pub async fn remove_image_job(&self, id: impl AsRef<str>) -> Result<(), Error> {
        image::client::remove_job(self, id.as_ref()).await
    }

    /// The log of the image job `id`, from its start or after its `after`th entry, until its
    /// `end` entry, or [`Error::Job`] in its place if the job failed. Dropping it leaves the
    /// job as it is.
    pub fn image_job_log(
        &self,
        id: &str,
        after: Option<u64>,
    ) -> impl Stream<Item = Result<LogEntry<ImageJobEntry>, Error>> + Unpin + Send + use<'_> {
        Box::pin(image::client::job_log(self, id, after))
    }

    /// Every tag on the server's images, as `name:tag`, with the digest it points at.
    pub async fn list_image(&self) -> Result<Vec<ImageListOutputItem>, Error> {
        oci::list(self).await
    }

    /// Point the tag `target` (`name:tag`) at the image `source` names (`name:tag` or
    /// `name@algorithm:hex`), moving it if it is in use.
    pub async fn tag_image(
        &self,
        source: impl AsRef<str>,
        target: impl AsRef<str>,
    ) -> Result<(), Error> {
        oci::tag(self, source.as_ref(), target.as_ref()).await
    }

    /// Remove the tag `reference` (`name:tag`), leaving the image it points at. The last tag of
    /// an image a sandbox or a build uses is refused `409`, and kept.
    pub async fn untag_image(&self, reference: impl AsRef<str>) -> Result<(), Error> {
        oci::untag(self, reference.as_ref()).await
    }

    /// Remove the image `reference` names (`name:tag` or `name@algorithm:hex`), and every tag on
    /// it in that name. An image a sandbox or a build uses is refused `409`, with nothing removed.
    pub async fn remove_image(&self, reference: impl AsRef<str>) -> Result<(), Error> {
        oci::remove(self, reference.as_ref()).await
    }

    /// Write the image `reference` names to `path`, as an OCI image layout in a tar archive,
    /// replacing what is there once all of it is written. The stream is a line of log a blob,
    /// then what it wrote as its last item, an [`Event::Output`] or the error it failed with.
    /// Dropping it drops the download, and writes nothing.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn download_image(
        &self,
        reference: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> impl Stream<Item = Result<Event<ImageDownloadOutput, String>, Error>> + Unpin + Send + '_
    {
        Box::pin(oci::download(self, reference.into(), path.into()))
    }

    /// Upload the image in the archive at `path`, an OCI image layout in a tar archive, and
    /// point the tag `reference` (`name:tag`) at it: the archive's only image, or the one it
    /// names by that tag. Blobs the server has already are skipped. The stream is a line of log
    /// a blob, then what it uploaded as its last item, an [`Event::Output`] or the error it
    /// failed with. Dropping it drops the upload, and moves no tag.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn upload_image(
        &self,
        path: impl Into<PathBuf>,
        reference: impl Into<String>,
    ) -> impl Stream<Item = Result<Event<ImageUploadOutput, String>, Error>> + Unpin + Send + '_
    {
        Box::pin(oci::upload(self, path.into(), reference.into()))
    }

    /// Delete each image no tag points at and no sandbox uses, and what only such images held.
    pub async fn prune_image(&self) -> Result<ImagePruneOutput, Error> {
        image::client::prune(self).await
    }

    /// Every volume the server holds.
    pub async fn list_volume(&self) -> Result<Vec<VolumeListOutputItem>, Error> {
        volume::client::list(self).await
    }

    /// Keep a new, empty volume under `name`; without one the server picks it.
    pub async fn create_volume(
        &self,
        name: Option<impl Into<String>>,
    ) -> Result<VolumeListOutputItem, Error> {
        let args = VolumeCreateArgs {
            name: name.map(Into::into),
        };
        volume::client::create(self, &args).await
    }

    /// The volume `name`.
    pub async fn get_volume(&self, name: impl AsRef<str>) -> Result<VolumeListOutputItem, Error> {
        volume::client::get(self, name.as_ref()).await
    }

    /// Delete the volume `name` and everything in it.
    pub async fn remove_volume(&self, name: impl AsRef<str>) -> Result<(), Error> {
        volume::client::remove(self, name.as_ref()).await
    }

    /// The sources in `volume`, without their credentials.
    pub async fn list_volume_source(
        &self,
        volume: impl AsRef<str>,
    ) -> Result<Vec<VolumeSource>, Error> {
        volume::client::list_source(self, volume.as_ref()).await
    }

    /// Add `source` at `path` in `volume`, a directory the source creates.
    pub async fn create_volume_source(
        &self,
        volume: impl AsRef<str>,
        path: impl AsRef<str>,
        source: RemoteSource,
    ) -> Result<VolumeSource, Error> {
        let args = VolumeSourceCreateArgs { source };
        volume::client::create_source(self, volume.as_ref(), path.as_ref(), &args).await
    }

    /// Take away the source at `path` in `volume`, leaving what it reaches as it is.
    pub async fn remove_volume_source(
        &self,
        volume: impl AsRef<str>,
        path: impl AsRef<str>,
    ) -> Result<(), Error> {
        volume::client::remove_source(self, volume.as_ref(), path.as_ref()).await
    }

    /// What is at `path` in `root`.
    pub async fn stat_file(&self, root: &FileRoot, path: &str) -> Result<Metadata, Error> {
        Ok(self.files(root).stat(path).await?.into())
    }

    /// Whether anything is at `path` in `root`.
    pub async fn exists(&self, root: &FileRoot, path: &str) -> Result<bool, Error> {
        Ok(self.files(root).exists(path).await?)
    }

    /// Whether a file is at `path` in `root`.
    pub async fn is_file(&self, root: &FileRoot, path: &str) -> Result<bool, Error> {
        Ok(self.files(root).is_file(path).await?)
    }

    /// Whether a directory is at `path` in `root`.
    pub async fn is_dir(&self, root: &FileRoot, path: &str) -> Result<bool, Error> {
        Ok(self.files(root).is_dir(path).await?)
    }

    /// The entries of the directory at `path` in `root`.
    pub async fn read_dir(&self, root: &FileRoot, path: &str) -> Result<Vec<DirEntry>, Error> {
        Ok(self
            .files(root)
            .read_dir(path)
            .await?
            .into_iter()
            .map(|entry| DirEntry {
                name: entry.name,
                metadata: entry.meta.into(),
            })
            .collect())
    }

    /// The file at `path` in `root`, from `offset`, `length` bytes of it or all that is left.
    pub async fn read_file(
        &self,
        root: &FileRoot,
        path: &str,
        offset: u64,
        length: Option<u64>,
    ) -> Result<Bytes, Error> {
        Ok(self.files(root).read(path, offset, length).await?)
    }

    /// The whole file at `path` in `root` as text, which it has to be: UTF-8.
    pub async fn read_text(&self, root: &FileRoot, path: &str) -> Result<String, Error> {
        Ok(self.files(root).read_text(path).await?)
    }

    /// Write `content` as the whole file at `path` in `root`, creating it if it does not
    /// exist. Its parent directory must exist. With `if_match`, the `etag` a [`Metadata`] of
    /// the file gave, the write goes only while the file still has it, and is refused with a
    /// `412` otherwise.
    pub async fn write_file(
        &self,
        root: &FileRoot,
        path: &str,
        content: impl Into<Bytes>,
        if_match: Option<&str>,
    ) -> Result<(), Error> {
        Ok(self.files(root).write(path, content, if_match).await?)
    }

    /// Create the directory at `path` in `root`, whose parent must exist.
    pub async fn create_dir(&self, root: &FileRoot, path: &str) -> Result<(), Error> {
        Ok(self.files(root).create_dir(path).await?)
    }

    /// Have the directory at `path` in `root`, as `mkdir -p`: its parents are created as
    /// needed, and one there already is left as it is. Refused with a `405` when a file is at
    /// `path`.
    pub async fn create_dir_all(&self, root: &FileRoot, path: &str) -> Result<(), Error> {
        Ok(self.files(root).create_dir_all(path).await?)
    }

    /// Remove what is at `path` in `root`: a directory with everything in it. With
    /// `missing_ok`, nothing being there is fine, as `rm -f`; without it, a `404`.
    pub async fn remove_file(
        &self,
        root: &FileRoot,
        path: &str,
        missing_ok: bool,
    ) -> Result<(), Error> {
        Ok(self.files(root).remove(path, missing_ok).await?)
    }

    /// Move what is at `from` in `root` to `to` in it, replacing what is at `to` if
    /// `overwrite`, and refused if not and something is there.
    pub async fn rename_file(
        &self,
        root: &FileRoot,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<(), Error> {
        Ok(self.files(root).rename(from, to, overwrite).await?)
    }

    /// Copy what is at `from` in `root` to `to` in it, a directory with everything in it, as
    /// [`rename_file`](Self::rename_file) replaces what is at `to`.
    pub async fn copy_file(
        &self,
        root: &FileRoot,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<(), Error> {
        Ok(self.files(root).copy(from, to, overwrite).await?)
    }

    /// Every package in the project.
    pub async fn list_package(&self) -> Result<Vec<Package>, Error> {
        package::client::list(self).await
    }

    /// Keep `args` as the package `name`, made or replaced in whole; see [`PackagePutArgs::new`].
    /// Its image and named volumes have to be on the server already.
    pub async fn put_package(
        &self,
        name: impl AsRef<str>,
        args: &PackagePutArgs,
    ) -> Result<Package, Error> {
        package::client::put(self, name.as_ref(), args).await
    }

    /// The package `package` names: by its id, or its name in the project.
    pub async fn get_package(&self, package: impl AsRef<str>) -> Result<Package, Error> {
        package::client::get(self, package.as_ref()).await
    }

    /// Remove the package `package` names. The sandboxes made of it stay, each reached by who
    /// made it.
    pub async fn remove_package(&self, package: impl AsRef<str>) -> Result<(), Error> {
        package::client::remove(self, package.as_ref()).await
    }

    /// Make a sandbox of the package `package` names, by its id or its name, as `args` says.
    pub async fn create_package_sandbox(
        &self,
        package: impl AsRef<str>,
        args: &PackageSandboxCreateArgs,
    ) -> Result<Sandbox, Error> {
        package::client::create_sandbox(self, package.as_ref(), args).await
    }

    /// The sandboxes made of the package `package` names that this client's credentials made:
    /// a member's, every one; one its access let in, those of the same issuer and subject. A
    /// server over stdio answers none of this.
    pub async fn list_package_sandbox(
        &self,
        package: impl AsRef<str>,
    ) -> Result<Vec<Sandbox>, Error> {
        package::client::list_sandbox(self, package.as_ref()).await
    }

    /// Every sandbox the server holds.
    pub async fn list_sandbox(&self) -> Result<Vec<Sandbox>, Error> {
        sandbox::client::list(self).await
    }

    /// Make a sandbox as `args` says; see [`SandboxCreateArgs::new`].
    ///
    /// The image has to be on the server already, pulled or built: this does not pull it, and a
    /// tag the server has no image by is refused with `404`.
    pub async fn create_sandbox(&self, args: &SandboxCreateArgs) -> Result<Sandbox, Error> {
        sandbox::client::create(self, args).await
    }

    /// The sandbox `id`.
    pub async fn get_sandbox(&self, id: impl AsRef<str>) -> Result<Sandbox, Error> {
        sandbox::client::get(self, id.as_ref()).await
    }

    /// The sandbox named `name`, if one is.
    pub async fn find_sandbox(&self, name: impl AsRef<str>) -> Result<Option<Sandbox>, Error> {
        sandbox::client::find(self, name.as_ref()).await
    }

    /// Resize the sandbox `id` as `args` says: its vCPUs and memory from its VM's next boot on,
    /// and its disk grown, never shrunk, to as large as its VM next boots with. Answers the
    /// sandbox, its size as it is to be and its `state` now: one `up` is the size it booted with
    /// until it boots again.
    pub async fn resize_sandbox(
        &self,
        id: impl AsRef<str>,
        args: &SandboxResizeArgs,
    ) -> Result<Sandbox, Error> {
        sandbox::client::resize(self, id.as_ref(), args).await
    }

    /// Stop the sandbox `id`, end its jobs, and forget it, with everything it wrote outside
    /// its named volumes.
    pub async fn remove_sandbox(&self, id: impl AsRef<str>) -> Result<(), Error> {
        sandbox::client::remove(self, id.as_ref()).await
    }

    /// Every job in the sandbox `id`.
    pub async fn list_sandbox_job(&self, id: impl AsRef<str>) -> Result<Vec<SandboxJob>, Error> {
        sandbox::client::list_job(self, id.as_ref()).await
    }

    /// Start a process in the sandbox `id` as `args` says; see [`SandboxExecArgs::new`]. Its
    /// output and how it ended are [`sandbox_job_log`](Self::sandbox_job_log)'s.
    pub async fn exec_sandbox(
        &self,
        id: impl AsRef<str>,
        args: &SandboxExecArgs,
    ) -> Result<SandboxJob, Error> {
        sandbox::client::exec(self, id.as_ref(), args).await
    }

    /// Start a process in the sandbox `id` as `args` says, and read its log: its job, once,
    /// first, then each entry until its `end`. One request where the server answers an exec
    /// with its log, two elsewhere. Dropping it leaves the job running.
    pub fn exec_sandbox_with_log(
        &self,
        id: &str,
        args: &SandboxExecArgs,
    ) -> impl Stream<Item = Result<SandboxExecItem, Error>> + Unpin + Send + use<'_> {
        Box::pin(sandbox::client::exec_log(self, id, args))
    }

    /// The job `job` in the sandbox `id`.
    pub async fn get_sandbox_job(
        &self,
        id: impl AsRef<str>,
        job: impl AsRef<str>,
    ) -> Result<SandboxJob, Error> {
        sandbox::client::get_job(self, id.as_ref(), job.as_ref()).await
    }

    /// Cancel the job `job` in the sandbox `id` if it runs, killing its process, and forget it.
    pub async fn remove_sandbox_job(
        &self,
        id: impl AsRef<str>,
        job: impl AsRef<str>,
    ) -> Result<(), Error> {
        sandbox::client::remove_job(self, id.as_ref(), job.as_ref()).await
    }

    /// Send `signal`, such as `SIGTERM`, to the process of the job `job` in the sandbox `id`
    /// and every process it started.
    pub async fn signal_sandbox_job(
        &self,
        id: impl AsRef<str>,
        job: impl AsRef<str>,
        signal: impl Into<String>,
    ) -> Result<(), Error> {
        let args = SandboxSignalArgs {
            signal: signal.into(),
        };
        sandbox::client::signal_job(self, id.as_ref(), job.as_ref(), &args).await
    }

    /// Write `data` to the stdin of the process of the job `job` in the sandbox `id`, then
    /// close it if `eof`. Answers once it is written: a caller writes again only then, so the
    /// writes land in order.
    pub async fn write_sandbox_job_stdin(
        &self,
        id: impl AsRef<str>,
        job: impl AsRef<str>,
        data: Option<impl Into<String>>,
        eof: bool,
    ) -> Result<(), Error> {
        let args = SandboxStdinArgs {
            data: data.map(Into::into),
            eof,
        };
        sandbox::client::write_job_stdin(self, id.as_ref(), job.as_ref(), &args).await
    }

    /// The log of the job `job` in the sandbox `id`, its process's output, from its start or
    /// after its `after`th entry, until its `end` entry. Dropping it leaves the job as it is.
    pub fn sandbox_job_log(
        &self,
        id: &str,
        job: &str,
        after: Option<u64>,
    ) -> impl Stream<Item = Result<LogEntry<SandboxJobEntry>, Error>> + Unpin + Send + use<'_> {
        Box::pin(sandbox::client::job_log(self, id, job, after))
    }

    /// Forward the port `args` names, on either side of its sandbox: the forwarder, and what
    /// forwards, a future that runs until the forwarder ends and stops it when dropped. See
    /// [`PortForwarder::open`](crate::PortForwarder::open).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn forward_port(
        &self,
        args: crate::PortForwarderArgs,
    ) -> (
        crate::PortForwarder,
        impl std::future::Future<Output = ()> + Send + use<'_>,
    ) {
        crate::PortForwarder::open(self, args)
    }

    /// End the session. Over stdio, close the server's stdin and kill it if it has not exited
    /// within five seconds; over HTTP there is nothing to end.
    pub async fn close(self) {
        self.wire.close().await;
    }
}

/// `auth` as the wire sends it.
fn auth_sent(auth: Auth) -> http_over_x::Auth {
    match auth {
        Auth::None => http_over_x::Auth::None,
        Auth::Bearer { token } => http_over_x::Auth::bearer(token),
        Auth::Command { program, args } => http_over_x::Auth::command(program, args),
    }
}
