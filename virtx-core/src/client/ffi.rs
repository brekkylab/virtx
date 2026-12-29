//! [`Client`] behind the C ABI: opening one, sharing it by reference count, and its methods,
//! each of which starts the request and hands C its [`VirtxFuture`] or [`VirtxStream`].

use std::{
    ffi::{CStr, c_char, c_int},
    slice,
};

use futures_util::{StreamExt, stream};
use tokio::process::Command;

use super::Client;
use crate::{
    Auth, Error,
    ffi::{
        self, Runtime, VIRTX_OK, VirtxBytes, VirtxFuture, VirtxStream, done, encode, failure, json,
        release, retain, share, start_on_thread, write,
    },
};

/// Start the call `name` on `client`, given the `args_len` bytes at `args` and `data`, and hand
/// C its future, answered as [`Client::call`] answers.
///
/// # Safety
///
/// As `virtx_client_build_image`.
unsafe fn call(
    client: *mut VirtxClient,
    name: &'static str,
    args: *const u8,
    args_len: usize,
    data: &[u8],
) -> *mut VirtxFuture {
    let args = unsafe { ffi::args(args, args_len) }.map(<[u8]>::to_vec);
    let data = data.to_vec();
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call(name, &args?, &data).await })
}

/// Start the call `name` on `client` that answers item by item, given the `args_len` bytes at
/// `args`, and hand C its stream, as [`Client::call_stream`] makes it.
///
/// # Safety
///
/// As `virtx_client_build_image`.
unsafe fn call_stream(
    client: *mut VirtxClient,
    name: &'static str,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxStream {
    let args = unsafe { ffi::args(args, args_len) }.map(<[u8]>::to_vec);
    unsafe { &(*client).0 }.stream(|client| match args {
        Ok(args) => client.call_stream(name, &args).left_stream(),
        Err(error) => stream::once(async { Err(error) }).right_stream(),
    })
}

/// A `Client`, as C holds it.
pub struct VirtxClient(pub(crate) Runtime<Client>);

/// Start `program` with `args_len` arguments from `args` as the server, over its stdin and
/// stdout, and write the client, held once, to `client`. `virtx_ensure_virtx` answers the
/// path of `virtx-stdio`, the server of this library's version.
///
/// # Safety
///
/// `program` is NUL-terminated UTF-8, as each of the `args_len` pointers in `args` is; a
/// null one is refused.
/// `client` is writable. `error` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_spawn(
    program: *const c_char,
    args: *const *const c_char,
    args_len: usize,
    client: *mut *mut VirtxClient,
    error: *mut VirtxBytes,
) -> c_int {
    let opened = (|| {
        let program = unsafe { utf8(program) }?.to_string();
        let args = (0..args_len)
            .map(|i| unsafe { utf8(*args.add(i)) }.map(str::to_string))
            .collect::<Result<Vec<_>, _>>()?;
        Runtime::open(|| {
            let mut command = Command::new(program);
            command.args(args);
            Client::spawn(command).map_err(|e| Error::Client(format!("starting the server: {e}")))
        })
    })();
    unsafe { share(opened.map(VirtxClient), client, error) }
}

/// Fetch `virtx-stdio`, the server of this library's version, into this host's cache if it
/// is not there, and answer its path as a JSON string: what `virtx_client_spawn` is given
/// to start it. Answered off any client's runtime, so this is called before one is opened.
///
/// The server is kept one directory per version, so a library that is upgraded fetches
/// its own. `$VIRTX_STDIO` names a server to use as it is; `$VIRTX_STDIO_VERSION` another
/// version; `$VIRTX_DIST_URL` where releases are fetched from; `$VIRTX_HOME` the cache.
#[unsafe(no_mangle)]
pub extern "C" fn virtx_ensure_virtx() -> *mut VirtxFuture {
    start_on_thread(async {
        encode(
            crate::ensure_virtx()
                .await
                .map(|path| path.to_string_lossy().into_owned()),
        )
    })
}

/// `ptr` as a `&str`; a null one is refused.
///
/// # Safety
///
/// `ptr` is null or NUL-terminated, kept for `'a`.
unsafe fn utf8<'a>(ptr: *const c_char) -> Result<&'a str, Error> {
    if ptr.is_null() {
        return Err(Error::Client("a string argument is null".into()));
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|e| Error::Client(e.to_string()))
}

/// The `auth_len` bytes at `auth`: `{"type": "bearer", "token": "..."}`, `{"type":
/// "command", "program": "...", "args": [...]}` for the token a command prints, or null for
/// none.
///
/// # Safety
///
/// `auth` is null, or `auth_len` readable bytes.
unsafe fn auth(auth: *const u8, auth_len: usize) -> Result<Auth, Error> {
    if auth.is_null() || auth_len == 0 {
        return Ok(Auth::None);
    }
    unsafe { json(auth, auth_len) }
}

/// Reach the server at `url`, its base `http` or `https` URL (every endpoint is under it), sending
/// `auth`, the credentials it wants as the `auth_len` bytes of `{"type": "bearer", "token":
/// "..."}`, of `{"type": "command", "program": "...", "args": [...]}` or null for none, with
/// every request, and write the client, held once, to `client`. Refused when a token would go
/// in the clear: over `http` to any host but this machine.
///
/// # Safety
///
/// `url` is NUL-terminated UTF-8. `auth` is null or `auth_len` readable bytes. `client` is
/// writable. `error` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_connect(
    url: *const c_char,
    auth: *const u8,
    auth_len: usize,
    client: *mut *mut VirtxClient,
    error: *mut VirtxBytes,
) -> c_int {
    let opened = (|| {
        let url = unsafe { utf8(url) }?;
        let auth = unsafe { self::auth(auth, auth_len) }?;
        Runtime::open(|| Client::connect(url, auth))
    })();
    unsafe { share(opened.map(VirtxClient), client, error) }
}

/// Send `auth`, as `virtx_client_connect` takes it, with every request from now on, in
/// place of what was sent until now: a new token, when the server's are short-lived. A
/// forwarder already open sends it with its next connection. Over stdio, where none is
/// sent, nothing changes. Answers `VIRTX_OK`, or `VIRTX_ERROR` with why it is refused
/// written to `error`, the auth unchanged.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held. `auth`
/// is null or `auth_len` readable bytes. `error` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_set_auth(
    client: *mut VirtxClient,
    auth: *const u8,
    auth_len: usize,
    error: *mut VirtxBytes,
) -> c_int {
    let set = unsafe { self::auth(auth, auth_len) }
        .and_then(|auth| unsafe { &(*client).0 }.value().set_auth(auth));
    match set {
        Ok(()) => VIRTX_OK,
        Err(failed) => {
            let (status, message) = failure(failed);
            unsafe { write(error, message) };
            status
        }
    }
}

/// Name `project`, NUL-terminated UTF-8, in every request from now on, over either
/// transport. With a null one, none is named, for the user's own project. Answers `VIRTX_OK`, or `VIRTX_ERROR` with why it is refused written to `error`,
/// the project unchanged.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held.
/// `project` is null or NUL-terminated. `error` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_set_project(
    client: *mut VirtxClient,
    project: *const c_char,
    error: *mut VirtxBytes,
) -> c_int {
    let set = match project.is_null() {
        true => Ok(None),
        false => unsafe { utf8(project) }.map(Some),
    }
    .and_then(|project| unsafe { &(*client).0 }.value().set_project(project));
    match set {
        Ok(()) => VIRTX_OK,
        Err(failed) => {
            let (status, message) = failure(failed);
            unsafe { write(error, message) };
            status
        }
    }
}

/// Hold `client` once more, for another holder to release.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_retain(client: *mut VirtxClient) {
    unsafe { retain(client) };
}

/// Let go of `client`, and answer, with `VIRTX_OK` and nothing, once it is let go of. The
/// last holder's release answers every request not yet answered with `VIRTX_ERROR`, ends
/// the session, and frees it, answering once that is done; its futures and streams stay to
/// be polled and freed. Any other release answers at once. Freeing the future does not
/// stop the ending. Null is let go of at once.
///
/// # Safety
///
/// `client` is null, or held by the caller, who does not use it again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_release(client: *mut VirtxClient) -> *mut VirtxFuture {
    match unsafe { release(client) } {
        Some(VirtxClient(runtime)) => runtime.close(Client::close),
        None => done(),
    }
}

/// Starts building `recipe`, to point `reference` (`name:tag`) at it, given
/// `{"recipe": {"v": 1, "base": "alpine:3.20", "steps": [{"run": "..."}]}, "reference": "name:tag"}`.
/// Answers with the job, as `{"id": "...", "kind": "build", "reference": "name:tag",
/// "running": bool, "digest": "algorithm:hex", "error": "..."}`, `digest` once it has
/// succeeded and `error` once it has failed. Its log is `virtx_client_image_job_log`'s.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held. `args`
/// is `args_len` readable bytes, not read after this returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_build_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "build_image", args, args_len, &[]) }
}

/// Starts pulling `reference` from its registry, to point it at what it pulls, given
/// `{"reference": "alpine:3.20", "auth": {...}}`, the optional auth as
/// `{"type": "basic", "username": "...", "password": "..."}` or
/// `{"type": "bearer", "token": "..."}`. Answers with the job, as
/// `virtx_client_build_image` does, its `kind` `"pull"`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_pull_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "pull_image", args, args_len, &[]) }
}

/// Starts pushing the image `reference` points at to the registry `reference` names, given
/// `{"reference": "ghcr.io/owner/name:tag", "auth": {...}}`, the optional auth as in
/// `virtx_client_pull_image`. Answers with the job, as `virtx_client_build_image` does, its
/// `kind` `"push"`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_push_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "push_image", args, args_len, &[]) }
}

/// Answers with every image job, each as `virtx_client_build_image` answers one.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_image_job(client: *mut VirtxClient) -> *mut VirtxFuture {
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call("list_image_job", &[], &[]).await })
}

/// Answers with the image job `id`, given `{"id": "..."}`, as `virtx_client_build_image`
/// answers one.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_get_image_job(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "get_image_job", args, args_len, &[]) }
}

/// Cancels the image job `id` if it runs, and forgets it, given `{"id": "..."}`. Answers
/// with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_image_job(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_image_job", args, args_len, &[]) }
}

/// The log of the image job `id`, given `{"id": "...", "after": n}`, `after` optional: from
/// its start, or after its `after`th entry. Its items are the entries, each with its number
/// beside it: `{"id": n, "log": "..."}`, `{"id": n, "truncated": {}}` once if the log
/// reached the server's limit, then `{"id": n, "end": {"digest": "..."}}` last, or, if the
/// job failed, its error in that entry's place. Freeing it leaves the job as it is.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_image_job_log(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxStream {
    unsafe { call_stream(client, "image_job_log", args, args_len) }
}

/// Answers with every tag on the server's images, as
/// `[{"reference": "name:tag", "digest": "algorithm:hex"}, ...]`.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_image(client: *mut VirtxClient) -> *mut VirtxFuture {
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call("list_image", &[], &[]).await })
}

/// Points the tag `target` at the image `source` names, given
/// `{"source": "name:tag" or "name@algorithm:hex", "target": "name:tag"}`. Answers with
/// `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_tag_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "tag_image", args, args_len, &[]) }
}

/// Removes the tag `reference`, leaving its image, given `{"reference": "name:tag"}`.
/// Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_untag_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "untag_image", args, args_len, &[]) }
}

/// Removes the image `reference` names and every tag on it in that name, given
/// `{"reference": "name:tag" or "name@algorithm:hex"}`. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_image", args, args_len, &[]) }
}

/// Writes the image `reference` names to `path` as an OCI image layout in a tar archive,
/// given `{"reference": "name:tag" or "name@algorithm:hex", "path": "..."}`. Its items are
/// its log, a line a blob, as `{"progress": {"progress": n, "total": n, "content": "..."}}`
/// (`total` and `content` each optional), then what it wrote, as
/// `{"output": {"digest": "algorithm:hex"}}`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_download_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxStream {
    unsafe { call_stream(client, "download_image", args, args_len) }
}

/// Uploads the image in the OCI image layout archive at `path` and points the tag
/// `reference` at it, given `{"path": "...", "reference": "name:tag"}`. Its items are its
/// log, a line a blob, as `virtx_client_download_image`'s are, then what it uploaded, as
/// `{"output": {"digest": "algorithm:hex"}}`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_upload_image(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxStream {
    unsafe { call_stream(client, "upload_image", args, args_len) }
}

/// Deletes each image no tag points at and no sandbox uses, and what only such images held.
/// Answers with `{"images": ["algorithm:hex", ...], "reclaimed": n}`, the digests deleted
/// and the bytes freed.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_prune_image(client: *mut VirtxClient) -> *mut VirtxFuture {
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call("prune_image", &[], &[]).await })
}

/// Answers with each project the client has a role in, as
/// `[{"id": "...", "name": "...", "owner": "...", "role": "owner" or "member"}, ...]`, with no
/// `owner` for one of no user's, such as one made over stdio.
///
/// # Safety
///
/// `client` is as in `virtx_client_list_volume`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_project(client: *mut VirtxClient) -> *mut VirtxFuture {
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call("list_project", &[], &[]).await })
}

/// Makes the project `name`, the client its owner, given `{"name": "..."}`. Answers with
/// the project, as `virtx_client_list_project` answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_create_project(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "create_project", args, args_len, &[]) }
}

/// Answers with the project `name` names, a project of the user's by name or any by its id,
/// given `{"name": "..."}`, as `virtx_client_list_project` answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_get_project(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "get_project", args, args_len, &[]) }
}

/// Deletes the project `name` and everything in it, given `{"name": "..."}`. Answers with
/// `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_project(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_project", args, args_len, &[]) }
}

/// Given `{"project": "..."}`, answers with the project's members, as
/// `[{"user": "...", "role": "owner" or "member"}, ...]`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_project_member(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "list_project_member", args, args_len, &[]) }
}

/// Given `{"project": "...", "user": "...", "role": "owner" or "member"}`, gives the user
/// the role in the project. Answers with the member, as `virtx_client_list_project_member`
/// answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_set_project_member(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "set_project_member", args, args_len, &[]) }
}

/// Given `{"project": "...", "user": "..."}`, takes the user's role in the project away.
/// Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_project_member(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_project_member", args, args_len, &[]) }
}

/// Answers with the volumes, as `[{"name": "...", "size": n}, ...]`.
///
/// Every value here is JSON. A request that takes arguments takes them as `args`, the
/// `args_len` bytes of one object.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_volume(client: *mut VirtxClient) -> *mut VirtxFuture {
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call("list_volume", &[], &[]).await })
}

/// Keeps a new, empty volume under `name`, or a name the server picks if there is none,
/// given `{"name": "..."}` or `{}`. Answers with the volume, as `virtx_client_list_volume`
/// answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_create_volume(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "create_volume", args, args_len, &[]) }
}

/// Answers with the volume `name`, given `{"name": "..."}`, as `virtx_client_list_volume`
/// answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_get_volume(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "get_volume", args, args_len, &[]) }
}

/// Deletes the volume `name` and everything in it, given `{"name": "..."}`. Answers with
/// `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_volume(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_volume", args, args_len, &[]) }
}

/// Given `{"volume": "..."}`, answers with the volume's sources, as
/// `[{"path": "...", "source_type": "notion" or "gdrive" or "onedrive"}, ...]`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_volume_source(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "list_volume_source", args, args_len, &[]) }
}

/// Given `{"volume": "...", "path": "...", "source": {...}}`, the source as
/// `{"type": "notion", "api_key": "..."}`,
/// `{"type": "gdrive", "client_id": "...", "client_secret": "...", "refresh_token": "..."}`
/// or `{"type": "onedrive", "client_id": "...", "refresh_token": "..."}` (and
/// `"client_secret"` if it has one), adds it. Answers with the source, as
/// `virtx_client_list_volume_source` answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_create_volume_source(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "create_volume_source", args, args_len, &[]) }
}

/// Given `{"volume": "...", "path": "..."}`, takes the source away. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_volume_source(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_volume_source", args, args_len, &[]) }
}

/// The files of a volume or a sandbox: what is at `path`, given
/// `{"volume": "...", "path": "..."}` or `{"sandbox": "...", "path": "..."}`, the path
/// relative to its root as `dir/file.txt`. Answers with
/// `{"is_dir": bool, "size": n, "modified": n, "etag": "..."}`, `modified` in seconds since
/// the Unix epoch and `etag` as the server spells it, each only if the server says.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_stat_file(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "stat_file", args, args_len, &[]) }
}

/// Whether anything is at `path`, given as `virtx_client_stat_file` takes it. Answers
/// with `true` or `false`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_file_exists(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "file_exists", args, args_len, &[]) }
}

/// Whether a file is at `path`, given as `virtx_client_stat_file` takes it. Answers with
/// `true` or `false`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_is_file(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "is_file", args, args_len, &[]) }
}

/// Whether a directory is at `path`, given as `virtx_client_stat_file` takes it. Answers
/// with `true` or `false`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_is_dir(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "is_dir", args, args_len, &[]) }
}

/// The entries of the directory at `path`, given as `virtx_client_stat_file` takes it.
/// Answers with `[{"name": "...", "metadata": {...}}, ...]`, each metadata as
/// `virtx_client_stat_file` answers it.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_read_dir(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "read_dir", args, args_len, &[]) }
}

/// The file at `path`, given `{"volume": "...", "path": "...", "offset": n, "length": n}`,
/// `offset` and `length` optional: from `offset`, `length` bytes of it or all that is
/// left. Answers with the bytes read as they are, not as JSON.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_read_file(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "read_file", args, args_len, &[]) }
}

/// The whole file at `path`, given as `virtx_client_stat_file` takes it, as text: refused
/// unless it is UTF-8. Answers with the text as a JSON string.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_read_text(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "read_text", args, args_len, &[]) }
}

/// Writes the `data_len` bytes at `data` as the whole file at `path`, given
/// `{"volume": "...", "path": "...", "if_match": "..."}`, `if_match` optional: the `etag`
/// `virtx_client_stat_file` gave, which the file has to have still, or the write is refused
/// with a `412`. The file is created if it does not exist; its parent directory must exist.
/// Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`; `data` is `data_len` readable bytes, not read after this
/// returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_write_file(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
    data: *const u8,
    data_len: usize,
) -> *mut VirtxFuture {
    let data = match data.is_null() {
        true => &[][..],
        false => unsafe { slice::from_raw_parts(data, data_len) },
    };
    unsafe { call(client, "write_file", args, args_len, data) }
}

/// Creates the directory at `path`, given as `virtx_client_stat_file` takes it, whose
/// parent must exist. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_create_dir(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "create_dir", args, args_len, &[]) }
}

/// Has the directory at `path`, given as `virtx_client_stat_file` takes it, as `mkdir -p`:
/// its parents are created as needed, and one there already is left as it is. Refused with
/// a `405` when a file is at `path`. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_create_dir_all(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "create_dir_all", args, args_len, &[]) }
}

/// Removes what is at `path`, given `{"volume": "...", "path": "...", "missing_ok": bool}`,
/// `missing_ok` optional and false without it: a directory with everything in it. With
/// `missing_ok`, nothing being there is fine, as `rm -f`; without it, a `404`. Answers with
/// `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_file(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_file", args, args_len, &[]) }
}

/// Moves what is at `from` to `to` in the same volume or sandbox, given
/// `{"volume": "...", "from": "...", "to": "...", "overwrite": bool}`, `overwrite` optional
/// and false without it: whether to replace what is at `to`, which is otherwise refused.
/// Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_rename_file(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "rename_file", args, args_len, &[]) }
}

/// Copies what is at `from` to `to`, a directory with everything in it, given as
/// `virtx_client_rename_file` takes it. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_copy_file(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "copy_file", args, args_len, &[]) }
}

/// Answers with the sandboxes, as
/// `[{"id": "...", "name"?: "...", "image": "algorithm:hex", "tag"?: "name:tag",
/// "state": "up" | "parked" | "exited", "running": bool, "vcpus"?: n, "memory_mib"?: n,
/// "disk_gib"?: n, "created_at"?: "RFC 3339",
/// "ports"?: [{"port": n, "on": "sandbox" | "local", "url"?: "...", "label"?}],
/// "abins"?: ["..."], "volumes"?: [{"volume": "...", "path": "/...", "readonly": bool}],
/// "error"?: "..."}, ...]`, a port in the sandbox's `url` the loopback address a server on this
/// machine answers for it, and `"volumes"` its named ones alone.
///
/// # Safety
///
/// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_sandbox(client: *mut VirtxClient) -> *mut VirtxFuture {
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call("list_sandbox", &[], &[]).await })
}

/// Makes a sandbox, given
/// `{"image": {...}, "name": "...", "network": bool,
/// "ports": [n | {"port": n, "on": "sandbox" | "local", "label": "..."}],
/// "vcpus": n, "memory_mib": n, "disk_gib": n, "gpu": bool, "gpu_memory_mib": n,
/// "volumes": [{"volume": "...", "path": "/...", "readonly": bool}], "abins": ["..."]}`,
/// the image as `{"type": "tag", "tag": "name:tag"}` or
/// `{"type": "digest", "digest": "algorithm:hex"}` and all but it optional. A volume without
/// `"volume"` is an anonymous one. Answers with the sandbox as `virtx_client_list_sandbox`
/// answers each. Its ports, on either side, are forwarded with `virtx_port_forwarder_open`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_create_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "create_sandbox", args, args_len, &[]) }
}

/// Answers with each package in the project, as `[{"id": "...", "name": "...", "sandbox":
/// {...}, "max": {...}, "access": [...], "origins": ["..."], "limits": {...}}, ...]`,
/// `sandbox` as `virtx_client_create_sandbox` takes it and `max` and `limits` only where set.
///
/// # Safety
///
/// `client` is as in `virtx_client_list_volume`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_package(client: *mut VirtxClient) -> *mut VirtxFuture {
    unsafe { &(*client).0 }
        .future_raw(|client| async move { client.call("list_package", &[], &[]).await })
}

/// Keeps the package `name`, made or replaced in whole, given `{"name": "...", "args":
/// {"sandbox": {...}, "max": {"vcpus": n, "memory_mib": n, "disk_gib": n}, "access":
/// [{"type": "jwt", "issuer": "...", "audience": "...", "jwks": "...", "claims": {...}}],
/// "origins": ["..."], "limits": {"sandboxes": n, "per_subject": n}}}`,
/// all of `args` but `sandbox` optional. Answers with the package, as
/// `virtx_client_list_package` answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_put_package(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "put_package", args, args_len, &[]) }
}

/// Answers with the package `package` names, by its id or its name, given
/// `{"package": "..."}`, as `virtx_client_list_package` answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_get_package(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "get_package", args, args_len, &[]) }
}

/// Removes the package `package` names, given `{"package": "..."}`. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_package(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_package", args, args_len, &[]) }
}

/// Makes a sandbox of the package `package` names, given `{"package": "...", "name": "...",
/// "ports": [{"port": n, "on": "local", "label": "..."}]}`, `name` optional and a member's
/// alone to give, and `ports` its ports on local beside the package's in the sandbox. Answers
/// with the sandbox, as `virtx_client_list_sandbox` answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_create_package_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "create_package_sandbox", args, args_len, &[]) }
}

/// Answers with the sandboxes made of the package `package` names that the client's
/// credentials made, given `{"package": "..."}`, as `virtx_client_list_sandbox` answers
/// each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_package_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "list_package_sandbox", args, args_len, &[]) }
}

/// Answers with the sandbox `id`, given `{"id": "..."}`, as `virtx_client_list_sandbox`
/// answers each.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_get_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "get_sandbox", args, args_len, &[]) }
}

/// Answers with the sandbox named `name`, given `{"name": "..."}`, as
/// `virtx_client_list_sandbox` answers each, or `null` if none is.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_find_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "find_sandbox", args, args_len, &[]) }
}

/// Resizes the sandbox `id`, given `{"id": "...", "vcpus": n, "memory_mib": n,
/// "disk_gib": n}`, all but `id` optional. Answers with the sandbox, as
/// `virtx_client_list_sandbox` answers each, its size as it is to be.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_resize_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "resize_sandbox", args, args_len, &[]) }
}

/// Stops the sandbox `id`, ends its jobs and forgets it, given `{"id": "..."}`. Answers
/// with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_sandbox", args, args_len, &[]) }
}

/// Given `{"sandbox": "..."}`, answers with its jobs, each as `virtx_client_exec_sandbox`
/// answers one.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_list_sandbox_job(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "list_sandbox_job", args, args_len, &[]) }
}

/// Starts a process, given `{"sandbox": "...", "cmd": ["..."], "stdin": bool,
/// "timeout_ms": n}`, `stdin` and `timeout_ms` optional. Answers with its job, as
/// `{"id": "...", "kind": "exec", "pid": n, "cmd": ["..."], "running": bool,
/// "started_at": "...", "ended_at": "...", "code": n}`, `ended_at` and `code` once it has
/// ended, the times RFC 3339 in UTC. Its output is `virtx_client_sandbox_job_log`'s.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_exec_sandbox(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "exec_sandbox", args, args_len, &[]) }
}

/// Starts a process as `virtx_client_exec_sandbox` does, given the same, and reads its log:
/// its first item is `{"job": {...}}`, the job as that answers it, and the rest are the
/// log's entries as `virtx_client_sandbox_job_log` gives them. One request where the server
/// answers an exec with its log, two elsewhere. Freeing it leaves the job as it is.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_exec_sandbox_log(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxStream {
    unsafe { call_stream(client, "exec_sandbox_log", args, args_len) }
}

/// Answers with the job `job` in the sandbox `sandbox`, given
/// `{"sandbox": "...", "job": "..."}`, as `virtx_client_exec_sandbox` answers one.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_get_sandbox_job(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "get_sandbox_job", args, args_len, &[]) }
}

/// Cancels the job if it runs, killing its process, and forgets it, given
/// `{"sandbox": "...", "job": "..."}`. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_remove_sandbox_job(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "remove_sandbox_job", args, args_len, &[]) }
}

/// Sends `signal`, a name such as `"SIGTERM"`, to the job's process and every process it
/// started, given `{"sandbox": "...", "job": "...", "signal": "..."}`. Answers with `null`.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_signal_sandbox_job(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "signal_sandbox_job", args, args_len, &[]) }
}

/// Writes `data` to the stdin of the job's process, then closes it if `eof`, given
/// `{"sandbox": "...", "job": "...", "data": "...", "eof": bool}`, `data` and `eof`
/// optional. Answers with `null` once it is written: the next write is sent only then.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_write_sandbox_job_stdin(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxFuture {
    unsafe { call(client, "write_sandbox_job_stdin", args, args_len, &[]) }
}

/// The log of the job, given `{"sandbox": "...", "job": "...", "after": n}`, `after`
/// optional: from its start, or after its `after`th entry. Its items are the entries, each
/// with its number beside it: `{"id": n, "stdout": "..."}` or `{"id": n, "stderr": "..."}`,
/// a line as it is written, `{"id": n, "truncated": {}}` once if the log reached the
/// server's limit, then `{"id": n, "end": {"code": n}}` last. Freeing it leaves the job as
/// it is.
///
/// # Safety
///
/// As `virtx_client_build_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_client_sandbox_job_log(
    client: *mut VirtxClient,
    args: *const u8,
    args_len: usize,
) -> *mut VirtxStream {
    unsafe { call_stream(client, "sandbox_job_log", args, args_len) }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;
    use crate::ffi::virtx_bytes_free;

    #[test]
    fn spawning_nothing_fails_with_a_message() {
        let mut client = ptr::null_mut();
        let mut error = VirtxBytes {
            data: ptr::null_mut(),
            len: 0,
        };
        let program = c"/nonexistent/virtx-server";
        let status = unsafe {
            virtx_client_spawn(program.as_ptr(), ptr::null(), 0, &mut client, &mut error)
        };
        assert_eq!(status, crate::ffi::VIRTX_ERROR);
        assert!(client.is_null());
        assert!(!error.data.is_null());
        unsafe { virtx_bytes_free(error) };
    }

    #[test]
    fn an_auth_is_taken_as_json_and_refused_as_at_connect() {
        let mut client = ptr::null_mut();
        let url = c"http://127.0.0.1:9/";
        let bearer = br#"{"type": "bearer", "token": "t"}"#;
        let status = unsafe {
            virtx_client_connect(
                url.as_ptr(),
                bearer.as_ptr(),
                bearer.len(),
                &mut client,
                ptr::null_mut(),
            )
        };
        assert_eq!(status, VIRTX_OK);
        let mut error = VirtxBytes {
            data: ptr::null_mut(),
            len: 0,
        };
        let basic = br#"{"type": "basic", "username": "u", "password": "p"}"#;
        let status =
            unsafe { virtx_client_set_auth(client, basic.as_ptr(), basic.len(), &mut error) };
        assert_eq!(status, crate::ffi::VIRTX_ERROR);
        let message = unsafe { std::slice::from_raw_parts(error.data, error.len) };
        assert!(String::from_utf8_lossy(message).contains("basic"));
        unsafe { virtx_bytes_free(error) };
        unsafe { virtx_client_release(client) };

        let url = c"http://example.com/";
        let mut error = VirtxBytes {
            data: ptr::null_mut(),
            len: 0,
        };
        let status = unsafe {
            virtx_client_connect(
                url.as_ptr(),
                bearer.as_ptr(),
                bearer.len(),
                &mut client,
                &mut error,
            )
        };
        assert_eq!(status, crate::ffi::VIRTX_ERROR);
        let message = unsafe { std::slice::from_raw_parts(error.data, error.len) };
        assert!(String::from_utf8_lossy(message).contains("in the clear"));
        unsafe { virtx_bytes_free(error) };
    }
}
