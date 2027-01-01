//! The client's end of `/images/jobs/` and `/images/prune`.

use futures_util::{Stream, StreamExt};

use super::{
    ImageBuildArgs, ImageJob, ImageJobEnd, ImageJobEntry, ImagePruneOutput, ImagePullArgs,
    ImagePushArgs,
};
use http_over_x::segment;

use crate::{Client, Error, LogEntry};

/// The path of the image job `id`.
fn job(id: &str) -> String {
    format!("/images/jobs/{}", segment(id))
}

/// Every image job the server holds.
pub(crate) async fn list_job(client: &Client) -> Result<Vec<ImageJob>, Error> {
    client.get("/images/jobs/").await
}

/// Start a pull as `args` says.
pub(crate) async fn pull(client: &Client, args: &ImagePullArgs) -> Result<ImageJob, Error> {
    client
        .json(http::Method::POST, "/images/jobs/pull/", args)
        .await
}

/// Start a push as `args` says.
pub(crate) async fn push(client: &Client, args: &ImagePushArgs) -> Result<ImageJob, Error> {
    client
        .json(http::Method::POST, "/images/jobs/push/", args)
        .await
}

/// Upload local COPY sources before starting the build.
pub(crate) async fn build(
    client: &Client,
    recipe: super::Recipe,
    reference: String,
    secrets: std::collections::BTreeMap<String, String>,
    _context: Option<(&std::path::Path, Option<&std::path::Path>)>,
) -> Result<ImageJob, Error> {
    #[cfg(not(target_arch = "wasm32"))]
    let original = recipe
        .steps
        .iter()
        .any(|step| matches!(step, super::Step::Copy { .. }))
        .then(|| recipe.clone());
    #[cfg(not(target_arch = "wasm32"))]
    let recipe = super::context::upload(client, recipe, _context).await?;
    let args = ImageBuildArgs {
        recipe,
        reference,
        secrets,
    };
    let start = || {
        // Both attempts name the same COPY digests, even after a fresh upload.
        client.json(http::Method::POST, "/images/jobs/build/", &args)
    };
    let result = start().await;
    // A long upload can outlive the first source's prune grace. Retry only before a job is accepted.
    #[cfg(not(target_arch = "wasm32"))]
    if let Err(Error::Status(400, message, _)) = &result
        && message == "invalid: missing COPY context"
        && let Some(original) = original
    {
        let renewed = super::context::upload(client, original, _context).await?;
        if renewed != args.recipe {
            return Err(Error::Client("a COPY source changed during upload".into()));
        }
        return start().await;
    }
    result
}

/// The image job `id`.
pub(crate) async fn get_job(client: &Client, id: &str) -> Result<ImageJob, Error> {
    client.get(&job(id)).await
}

/// Cancel the image job `id` if it runs, and forget it.
pub(crate) async fn remove_job(client: &Client, id: &str) -> Result<(), Error> {
    client
        .empty(http::Method::DELETE, &job(id), None::<&()>)
        .await
}

/// The log of the image job `id`, after its `after`th entry if given, until its end: an
/// `end` entry if it succeeded, [`Error::Job`] in its place if it failed.
pub(crate) fn job_log<'a>(
    client: &'a Client,
    id: &str,
    after: Option<u64>,
) -> impl Stream<Item = Result<LogEntry<ImageJobEntry>, Error>> + Send + use<'a> {
    crate::log_entry::log(client, job(id), after).map(failed)
}

/// `entry`, or the error a failed job's `end` entry gives.
fn failed(entry: Result<LogEntry<ImageJobEntry>, Error>) -> Result<LogEntry<ImageJobEntry>, Error> {
    match entry? {
        LogEntry {
            entry:
                ImageJobEntry::End(ImageJobEnd {
                    error: Some(error), ..
                }),
            ..
        } => Err(Error::Job(error)),
        entry => Ok(entry),
    }
}

/// Delete each image no tag points at and no sandbox uses, and what only such images held.
pub(crate) async fn prune(client: &Client) -> Result<ImagePruneOutput, Error> {
    client
        .json(http::Method::POST, "/images/prune", &serde_json::json!({}))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_end_is_its_error_and_every_other_entry_is_as_read() {
        let end = |digest: Option<&str>, error: Option<&str>| {
            Ok(LogEntry {
                id: 2,
                entry: ImageJobEntry::End(ImageJobEnd {
                    digest: digest.map(Into::into),
                    error: error.map(Into::into),
                }),
            })
        };
        let error = failed(end(None, Some("step 1 exited 3"))).unwrap_err();
        assert!(
            matches!(&error, Error::Job(why) if why == "step 1 exited 3"),
            "{error:?}"
        );
        assert_eq!(error.to_string(), "step 1 exited 3");

        let succeeded = failed(end(Some("sha256:0"), None)).unwrap();
        assert_eq!(succeeded, end(Some("sha256:0"), None).unwrap());
        let line = LogEntry {
            id: 1,
            entry: ImageJobEntry::Log("hi".into()),
        };
        assert_eq!(failed(Ok(line.clone())).unwrap(), line);
    }

    /// The path of an image job is `/images/jobs/` and its id as one segment, a slash in it
    /// percent-encoded.
    #[test]
    fn an_image_job_path_is_its_id_as_one_segment() {
        assert_eq!(job("j1"), "/images/jobs/j1");
        assert_eq!(job("a/b"), "/images/jobs/a%2Fb");
    }
}
