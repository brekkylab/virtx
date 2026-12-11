//! What a client does to the server's images through its OCI registry at `/images/oci/v2/`, not
//! through a job: listing, tagging, removing, and moving an image to and from a file on
//! this machine. The args and outputs are those the C ABI takes and answers.
//!
//! A reference here is the server's: `name:tag`, or `name@algorithm:hex` for an image by its
//! digest, `name` as the server keeps it (`alpine`, `ghcr.io/owner/name`). A file is an OCI
//! image layout in a tar archive, as `skopeo` writes for `oci-archive:`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What a stream of the client's own gives, such as a download's: each step, then its output
/// last. As JSON, `{"progress": {"progress": 1, "total": 3, "content": ...}}` or
/// `{"output": ...}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event<R, C> {
    Progress(Progress<C>),
    Output(R),
}

/// One step of a stream: how far it has got, what that will reach when known, and what the
/// step says, if anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress<C> {
    pub progress: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<C>,
}

/// One tag in what listing images answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageListOutputItem {
    /// The tag, as `name:tag`.
    pub reference: String,

    /// The digest of the manifest it points at, as `algorithm:hex`.
    pub digest: String,
}

/// What tagging an image takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageTagArgs {
    /// The image to tag, as `name:tag` or `name@algorithm:hex`.
    pub source: String,

    /// The tag to point at it, as `name:tag`; one already in use is moved.
    pub target: String,
}

/// What untagging takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageUntagArgs {
    /// The tag to remove, as `name:tag`. The image it points at stays.
    pub reference: String,
}

/// What removing an image takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRemoveArgs {
    /// The image to remove, as `name:tag` or `name@algorithm:hex`. Every tag on it in `name`
    /// goes with it.
    pub reference: String,
}

/// What downloading an image takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageDownloadArgs {
    /// The image to download, as `name:tag` or `name@algorithm:hex`.
    pub reference: String,

    /// The archive to write, replaced if it exists. Nothing is written there unless the
    /// download succeeds.
    pub path: PathBuf,
}

/// What downloading an image answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageDownloadOutput {
    /// The digest of the manifest written, as `algorithm:hex`.
    pub digest: String,
}

/// What uploading an image takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageUploadArgs {
    /// The archive to read.
    pub path: PathBuf,

    /// The tag to point at what is uploaded, as `name:tag`; one already in use is moved. The
    /// archive's only image is uploaded, or the one it names with this tag.
    pub reference: String,
}

/// What uploading an image answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageUploadOutput {
    /// The digest of the manifest uploaded, as `algorithm:hex`.
    pub digest: String,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    #[test]
    fn a_stream_event_round_trips_as_json() {
        let output = Event::<ImageDownloadOutput, String>::Output(ImageDownloadOutput {
            digest: "sha256:abcd".into(),
        });
        let value = json!({"output": {"digest": "sha256:abcd"}});
        assert_eq!(serde_json::to_value(&output).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<Event<ImageDownloadOutput, String>>(value).unwrap(),
            output
        );

        let progress = Event::<ImageDownloadOutput, String>::Progress(Progress {
            progress: 1,
            total: Some(3),
            content: Some("layer".into()),
        });
        let value = json!({"progress": {"progress": 1, "total": 3, "content": "layer"}});
        assert_eq!(serde_json::to_value(&progress).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<Event<ImageDownloadOutput, String>>(value).unwrap(),
            progress
        );
    }

    #[test]
    fn progress_leaves_out_what_it_lacks() {
        let progress = Event::<ImageDownloadOutput, String>::Progress(Progress {
            progress: 1,
            total: None,
            content: None,
        });
        let value = json!({"progress": {"progress": 1}});
        assert_eq!(serde_json::to_value(&progress).unwrap(), value);
        let decoded: Event<ImageDownloadOutput, String> = serde_json::from_value(value).unwrap();
        assert_eq!(
            decoded,
            Event::Progress(Progress {
                progress: 1,
                total: None,
                content: None,
            })
        );
    }

    #[test]
    fn image_args_use_the_protocol_keys() {
        let tag = ImageTagArgs {
            source: "alpine@sha256:abc".into(),
            target: "mine:latest".into(),
        };
        assert_eq!(
            serde_json::to_value(&tag).unwrap(),
            json!({"source": "alpine@sha256:abc", "target": "mine:latest"})
        );

        let untag = ImageUntagArgs {
            reference: "mine:latest".into(),
        };
        assert_eq!(
            serde_json::to_value(&untag).unwrap(),
            json!({"reference": "mine:latest"})
        );

        let remove = ImageRemoveArgs {
            reference: "mine:latest".into(),
        };
        assert_eq!(
            serde_json::to_value(&remove).unwrap(),
            json!({"reference": "mine:latest"})
        );

        let download = ImageDownloadArgs {
            reference: "alpine:latest".into(),
            path: PathBuf::from("/tmp/alpine.tar"),
        };
        assert_eq!(
            serde_json::to_value(&download).unwrap(),
            json!({"reference": "alpine:latest", "path": "/tmp/alpine.tar"})
        );

        let upload = ImageUploadArgs {
            path: PathBuf::from("/tmp/alpine.tar"),
            reference: "mine:latest".into(),
        };
        assert_eq!(
            serde_json::to_value(&upload).unwrap(),
            json!({"path": "/tmp/alpine.tar", "reference": "mine:latest"})
        );
    }

    #[test]
    fn image_outputs_read_from_the_protocol() {
        let listed: ImageListOutputItem = serde_json::from_value(json!({
            "reference": "alpine:latest",
            "digest": "sha256:deadbeef",
        }))
        .unwrap();
        assert_eq!(listed.reference, "alpine:latest");
        assert_eq!(listed.digest, "sha256:deadbeef");

        let downloaded: ImageDownloadOutput =
            serde_json::from_value(json!({"digest": "sha256:deadbeef"})).unwrap();
        assert_eq!(downloaded.digest, "sha256:deadbeef");

        let uploaded: ImageUploadOutput =
            serde_json::from_value(json!({"digest": "sha256:deadbeef"})).unwrap();
        assert_eq!(uploaded.digest, "sha256:deadbeef");
    }
}
