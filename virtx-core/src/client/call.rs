//! Each of the client's calls by name, taking its arguments as JSON and answering as JSON: what
//! the C ABI ([`ffi`](super::ffi)) calls, and a package with no C ABI to call, as in a browser.
//! A call's name is its C function's, `virtx_client_` left off, and its arguments are as that
//! function's documentation says.

use std::sync::Arc;

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream::BoxStream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::Client;
#[cfg(not(target_arch = "wasm32"))]
use crate::image::{ImageDownloadArgs, ImageUploadArgs};
use crate::{
    Error, PortSpec,
    files::{FileMoveArgs, FilePathArgs, FileReadArgs, FileRemoveArgs, FileWriteArgs},
    image::{
        ImageBuildArgs, ImagePullArgs, ImagePushArgs, ImageRemoveArgs, ImageTagArgs, ImageUntagArgs,
    },
    package::{PackagePutArgs, PackageSandboxCreateArgs},
    project::{ProjectCreateArgs, Role},
    sandbox::{SandboxCreateArgs, SandboxExecArgs, SandboxResizeArgs},
    volume::{RemoteSource, VolumeCreateArgs},
};

/// What names a project or a volume: `{"name": "..."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    name: String,
}

/// What names a project's members, or one of them, and the role to give them:
/// `{"project": "...", "user": "...", "role": "owner" or "member"}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    project: String,
    user: Option<String>,
    role: Option<Role>,
}

/// What names a sandbox or an image job: `{"id": "..."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
}

/// A package, by its id or its name: `{"package": "..."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageNamed {
    package: String,
}

/// What keeping a package takes: `{"name": "...", "args": {...}}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackagePut {
    name: String,
    args: PackagePutArgs,
}

/// What making a sandbox of a package takes: `{"package": "...", "name": "...", "ports":
/// [...]}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageSandboxCreate {
    package: String,
    name: Option<String>,
    #[serde(default)]
    ports: Vec<PortSpec>,
}

/// What resizing a sandbox takes: `{"id": "...", "vcpus": n, "memory_mib": n,
/// "disk_gib": n}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxResize {
    id: String,
    vcpus: Option<u8>,
    memory_mib: Option<u32>,
    disk_gib: Option<u32>,
}

/// What reading an image job's log takes: `{"id": "...", "after": n}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageJobLogArgs {
    id: String,
    after: Option<u64>,
}

/// What names a volume's sources, or one of them, and what adding one takes:
/// `{"volume": "...", "path": "...", "source": {...}}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceArgs {
    volume: String,
    #[serde(default)]
    path: String,
    source: Option<RemoteSource>,
}

/// What starting a process takes: its sandbox beside what `SandboxExecArgs` holds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exec {
    sandbox: String,
    cmd: Vec<String>,
    #[serde(default)]
    stdin: bool,
    timeout_ms: Option<u64>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// What names a sandbox's jobs, or one of them, and what each request to one takes beside:
/// `{"sandbox": "...", "job": "...", "signal": "...", "data": "...", "eof": bool,
/// "after": n}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    sandbox: String,
    job: Option<String>,
    signal: Option<String>,
    data: Option<String>,
    #[serde(default)]
    eof: bool,
    after: Option<u64>,
}

/// The argument that names no `field`, which the call takes.
fn missing(field: &str) -> Error {
    Error::Client(format!("missing field `{field}`"))
}

/// `args` read as a call's arguments: refused for a member `T` passes over, as for one
/// misspelled.
pub(crate) fn read<T: DeserializeOwned>(args: &[u8]) -> Result<T, Error> {
    let read = serde_json::from_slice(args).map_err(|e| Error::Client(e.to_string()))?;
    match crate::unknown_member::<T>(args) {
        Some(member) => Err(Error::Client(format!("{member}: not a member"))),
        None => Ok(read),
    }
}

/// `output` as JSON.
fn json<T: Serialize>(output: Result<T, Error>) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(&output?).map_err(|e| Error::Client(e.to_string()))
}

/// Each of `items` as a JSON value.
fn values<'a, T: Serialize>(
    items: impl Stream<Item = Result<T, Error>> + Send + 'a,
) -> BoxStream<'a, Result<Value, Error>> {
    items
        .map(|item| serde_json::to_value(item?).map_err(|e| Error::Client(e.to_string())))
        .boxed()
}

impl Client {
    /// The call `name`, given `args`, its arguments as JSON (none for a call that takes none),
    /// and `data`, the content `write_file` writes (none for any other): answered as JSON, but
    /// for `read_file`, answered with the file's bytes as they are. Refused for a name that is
    /// not a call, or one that answers item by item, which [`call_stream`](Client::call_stream)
    /// makes.
    pub async fn call(&self, name: &str, args: &[u8], data: &[u8]) -> Result<Vec<u8>, Error> {
        match name {
            "build_image" => {
                let ImageBuildArgs {
                    recipe,
                    reference,
                    secrets,
                } = read(args)?;
                json(
                    self.build_image_with_secrets(recipe, reference, secrets)
                        .await,
                )
            }
            "pull_image" => {
                let ImagePullArgs { reference, auth } = read(args)?;
                json(self.pull_image(reference, auth).await)
            }
            "push_image" => {
                let ImagePushArgs { reference, auth } = read(args)?;
                json(self.push_image(reference, auth).await)
            }
            "list_image_job" => json(self.list_image_job().await),
            "get_image_job" => json(self.get_image_job(read::<Id>(args)?.id).await),
            "remove_image_job" => json(self.remove_image_job(read::<Id>(args)?.id).await),
            "list_image" => json(self.list_image().await),
            "tag_image" => {
                let ImageTagArgs { source, target } = read(args)?;
                json(self.tag_image(source, target).await)
            }
            "untag_image" => json(
                self.untag_image(read::<ImageUntagArgs>(args)?.reference)
                    .await,
            ),
            "remove_image" => json(
                self.remove_image(read::<ImageRemoveArgs>(args)?.reference)
                    .await,
            ),
            "prune_image" => json(self.prune_image().await),
            "list_project" => json(self.list_project().await),
            "create_project" => json(
                self.create_project(read::<ProjectCreateArgs>(args)?.name)
                    .await,
            ),
            "get_project" => json(self.get_project(read::<Name>(args)?.name).await),
            "remove_project" => json(self.remove_project(read::<Name>(args)?.name).await),
            "list_project_member" => json(
                self.list_project_member(read::<Member>(args)?.project)
                    .await,
            ),
            "set_project_member" => {
                let Member {
                    project,
                    user,
                    role,
                } = read(args)?;
                let user = user.ok_or_else(|| missing("user"))?;
                let role = role.ok_or_else(|| missing("role"))?;
                json(self.set_project_member(project, user, role).await)
            }
            "remove_project_member" => {
                let Member { project, user, .. } = read(args)?;
                let user = user.ok_or_else(|| missing("user"))?;
                json(self.remove_project_member(project, user).await)
            }
            "list_volume" => json(self.list_volume().await),
            "create_volume" => json(
                self.create_volume(read::<VolumeCreateArgs>(args)?.name)
                    .await,
            ),
            "get_volume" => json(self.get_volume(read::<Name>(args)?.name).await),
            "remove_volume" => json(self.remove_volume(read::<Name>(args)?.name).await),
            "list_volume_source" => json(
                self.list_volume_source(read::<SourceArgs>(args)?.volume)
                    .await,
            ),
            "create_volume_source" => {
                let SourceArgs {
                    volume,
                    path,
                    source,
                } = read(args)?;
                let source = source.ok_or_else(|| missing("source"))?;
                json(self.create_volume_source(volume, path, source).await)
            }
            "remove_volume_source" => {
                let SourceArgs { volume, path, .. } = read(args)?;
                json(self.remove_volume_source(volume, path).await)
            }
            "stat_file" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.stat_file(&root, &path).await)
            }
            "file_exists" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.exists(&root, &path).await)
            }
            "is_file" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.is_file(&root, &path).await)
            }
            "is_dir" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.is_dir(&root, &path).await)
            }
            "read_dir" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.read_dir(&root, &path).await)
            }
            "read_file" => {
                let FileReadArgs {
                    root,
                    path,
                    offset,
                    length,
                } = read(args)?;
                self.read_file(&root, &path, offset, length)
                    .await
                    .map(|bytes| bytes.to_vec())
            }
            "read_text" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.read_text(&root, &path).await)
            }
            "write_file" => {
                let FileWriteArgs {
                    root,
                    path,
                    if_match,
                } = read(args)?;
                let content = Bytes::copy_from_slice(data);
                json(
                    self.write_file(&root, &path, content, if_match.as_deref())
                        .await,
                )
            }
            "create_dir" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.create_dir(&root, &path).await)
            }
            "create_dir_all" => {
                let FilePathArgs { root, path } = read(args)?;
                json(self.create_dir_all(&root, &path).await)
            }
            "remove_file" => {
                let FileRemoveArgs {
                    root,
                    path,
                    missing_ok,
                } = read(args)?;
                json(self.remove_file(&root, &path, missing_ok).await)
            }
            "rename_file" => {
                let FileMoveArgs {
                    root,
                    from,
                    to,
                    overwrite,
                } = read(args)?;
                json(self.rename_file(&root, &from, &to, overwrite).await)
            }
            "copy_file" => {
                let FileMoveArgs {
                    root,
                    from,
                    to,
                    overwrite,
                } = read(args)?;
                json(self.copy_file(&root, &from, &to, overwrite).await)
            }
            "list_package" => json(self.list_package().await),
            "put_package" => {
                let PackagePut { name, args } = read(args)?;
                json(self.put_package(name, &args).await)
            }
            "get_package" => json(self.get_package(read::<PackageNamed>(args)?.package).await),
            "remove_package" => json(
                self.remove_package(read::<PackageNamed>(args)?.package)
                    .await,
            ),
            "create_package_sandbox" => {
                let PackageSandboxCreate {
                    package,
                    name,
                    ports,
                } = read(args)?;
                let args = PackageSandboxCreateArgs { name, ports };
                json(self.create_package_sandbox(package, &args).await)
            }
            "list_package_sandbox" => json(
                self.list_package_sandbox(read::<PackageNamed>(args)?.package)
                    .await,
            ),
            "list_sandbox" => json(self.list_sandbox().await),
            "create_sandbox" => json(self.create_sandbox(&read::<SandboxCreateArgs>(args)?).await),
            "get_sandbox" => json(self.get_sandbox(read::<Id>(args)?.id).await),
            "find_sandbox" => json(self.find_sandbox(read::<Name>(args)?.name).await),
            "resize_sandbox" => {
                let SandboxResize {
                    id,
                    vcpus,
                    memory_mib,
                    disk_gib,
                } = read(args)?;
                let args = SandboxResizeArgs {
                    vcpus,
                    memory_mib,
                    disk_gib,
                };
                json(self.resize_sandbox(id, &args).await)
            }
            "remove_sandbox" => json(self.remove_sandbox(read::<Id>(args)?.id).await),
            "list_sandbox_job" => json(self.list_sandbox_job(read::<Job>(args)?.sandbox).await),
            "exec_sandbox" => {
                let Exec {
                    sandbox,
                    cmd,
                    stdin,
                    timeout_ms,
                    env,
                    cwd,
                } = read(args)?;
                let args = SandboxExecArgs {
                    cmd,
                    stdin,
                    timeout_ms,
                    env,
                    cwd,
                };
                json(self.exec_sandbox(sandbox, &args).await)
            }
            "get_sandbox_job" => {
                let Job { sandbox, job, .. } = read(args)?;
                let job = job.ok_or_else(|| missing("job"))?;
                json(self.get_sandbox_job(sandbox, job).await)
            }
            "remove_sandbox_job" => {
                let Job { sandbox, job, .. } = read(args)?;
                let job = job.ok_or_else(|| missing("job"))?;
                json(self.remove_sandbox_job(sandbox, job).await)
            }
            "signal_sandbox_job" => {
                let Job {
                    sandbox,
                    job,
                    signal,
                    ..
                } = read(args)?;
                let job = job.ok_or_else(|| missing("job"))?;
                let signal = signal.ok_or_else(|| missing("signal"))?;
                json(self.signal_sandbox_job(sandbox, job, signal).await)
            }
            "write_sandbox_job_stdin" => {
                let Job {
                    sandbox,
                    job,
                    data,
                    eof,
                    ..
                } = read(args)?;
                let job = job.ok_or_else(|| missing("job"))?;
                json(self.write_sandbox_job_stdin(sandbox, job, data, eof).await)
            }
            _ => Err(Error::Client(format!("`{name}` is not a call"))),
        }
    }

    /// The call `name` that answers item by item, given `args` as [`call`](Client::call) is:
    /// each item as a JSON value. A refusal of its arguments, or of `name`, is its one item.
    pub fn call_stream(
        self: Arc<Self>,
        name: &str,
        args: &[u8],
    ) -> impl Stream<Item = Result<Value, Error>> + Send + use<> {
        let (name, args) = (name.to_owned(), args.to_vec());
        async_stream::stream! {
            let mut items = match self.items(&name, &args) {
                Ok(items) => items,
                Err(error) => {
                    yield Err(error);
                    return;
                }
            };
            while let Some(item) = items.next().await {
                yield item;
            }
        }
    }

    /// The items of the call `name` given `args`, or why it is refused.
    fn items(&self, name: &str, args: &[u8]) -> Result<BoxStream<'_, Result<Value, Error>>, Error> {
        Ok(match name {
            "image_job_log" => {
                let ImageJobLogArgs { id, after } = read(args)?;
                values(self.image_job_log(&id, after))
            }
            #[cfg(not(target_arch = "wasm32"))]
            "download_image" => {
                let ImageDownloadArgs { reference, path } = read(args)?;
                values(self.download_image(reference, path))
            }
            #[cfg(not(target_arch = "wasm32"))]
            "upload_image" => {
                let ImageUploadArgs { path, reference } = read(args)?;
                values(self.upload_image(path, reference))
            }
            "exec_sandbox_log" => {
                let Exec {
                    sandbox,
                    cmd,
                    stdin,
                    timeout_ms,
                    env,
                    cwd,
                } = read(args)?;
                let args = SandboxExecArgs {
                    cmd,
                    stdin,
                    timeout_ms,
                    env,
                    cwd,
                };
                values(self.exec_sandbox_with_log(&sandbox, &args))
            }
            "sandbox_job_log" => {
                let Job {
                    sandbox,
                    job,
                    after,
                    ..
                } = read(args)?;
                let job = job.ok_or_else(|| missing("job"))?;
                values(self.sandbox_job_log(&sandbox, &job, after))
            }
            _ => {
                return Err(Error::Client(format!(
                    "`{name}` is not a call that streams"
                )));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_s_arguments_read_with_their_defaults() {
        let source: SourceArgs = serde_json::from_str(r#"{"volume": "v"}"#).unwrap();
        assert_eq!((source.volume.as_str(), source.path.as_str()), ("v", ""));
        assert!(source.source.is_none());

        let exec: Exec = serde_json::from_str(r#"{"sandbox": "s", "cmd": ["true"]}"#).unwrap();
        assert_eq!(
            (exec.sandbox.as_str(), exec.cmd.as_slice()),
            ("s", &["true".to_owned()][..])
        );
        assert!(!exec.stdin && exec.timeout_ms.is_none());

        let job: Job = serde_json::from_str(r#"{"sandbox": "s", "job": "j"}"#).unwrap();
        assert_eq!(job.job.as_deref(), Some("j"));
        assert!(!job.eof && job.signal.is_none() && job.data.is_none() && job.after.is_none());

        let log: ImageJobLogArgs = serde_json::from_str(r#"{"id": "j", "after": 3}"#).unwrap();
        assert_eq!((log.id.as_str(), log.after), ("j", Some(3)));
    }

    #[test]
    fn a_request_s_arguments_with_a_member_misspelled_or_missing_are_refused() {
        assert!(serde_json::from_str::<Name>(r#"{"nmae": "v"}"#).is_err());
        assert!(serde_json::from_str::<Name>(r#"{"name": "v", "extra": 1}"#).is_err());
        assert!(serde_json::from_str::<Id>("{}").is_err());
        assert!(serde_json::from_str::<Exec>(r#"{"sandbox": "s"}"#).is_err());
        assert!(
            serde_json::from_str::<Exec>(r#"{"sandbox": "s", "cmd": [], "timeout": 1}"#).is_err()
        );
        assert!(serde_json::from_str::<Job>(r#"{"sandbox": "s", "signal": 9}"#).is_err());
    }
}
