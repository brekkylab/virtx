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
        let cases = [
            (
                Progress {
                    progress: 1,
                    total: None,
                    content: None,
                },
                json!({"progress": {"progress": 1}}),
            ),
            (
                Progress {
                    progress: 2,
                    total: None,
                    content: Some("layer".to_string()),
                },
                json!({"progress": {"progress": 2, "content": "layer"}}),
            ),
        ];
        for (progress, value) in cases {
            let progress = Event::<ImageDownloadOutput, String>::Progress(progress);
            assert_eq!(serde_json::to_value(&progress).unwrap(), value);
            assert_eq!(
                serde_json::from_value::<Event<ImageDownloadOutput, String>>(value).unwrap(),
                progress
            );
        }
    }

    #[test]
    fn the_args_have_the_keys_the_c_abi_takes() {
        let tag = ImageTagArgs {
            source: "alpine@sha256:abc".into(),
            target: "mine:latest".into(),
        };
        let value = json!({"source": "alpine@sha256:abc", "target": "mine:latest"});
        assert_eq!(serde_json::to_value(&tag).unwrap(), value);
        assert_eq!(serde_json::from_value::<ImageTagArgs>(value).unwrap(), tag);

        let untag = ImageUntagArgs {
            reference: "mine:latest".into(),
        };
        let value = json!({"reference": "mine:latest"});
        assert_eq!(serde_json::to_value(&untag).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<ImageUntagArgs>(value).unwrap(),
            untag
        );

        let remove = ImageRemoveArgs {
            reference: "mine:latest".into(),
        };
        let value = json!({"reference": "mine:latest"});
        assert_eq!(serde_json::to_value(&remove).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<ImageRemoveArgs>(value).unwrap(),
            remove
        );

        let download = ImageDownloadArgs {
            reference: "alpine:latest".into(),
            path: PathBuf::from("/tmp/alpine.tar"),
        };
        let value = json!({"reference": "alpine:latest", "path": "/tmp/alpine.tar"});
        assert_eq!(serde_json::to_value(&download).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<ImageDownloadArgs>(value).unwrap(),
            download
        );

        let upload = ImageUploadArgs {
            path: PathBuf::from("/tmp/alpine.tar"),
            reference: "mine:latest".into(),
        };
        let value = json!({"path": "/tmp/alpine.tar", "reference": "mine:latest"});
        assert_eq!(serde_json::to_value(&upload).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<ImageUploadArgs>(value).unwrap(),
            upload
        );
    }

    #[test]
    fn the_outputs_have_the_keys_the_c_abi_answers() {
        let listed = ImageListOutputItem {
            reference: "alpine:latest".into(),
            digest: "sha256:deadbeef".into(),
        };
        let value = json!({"reference": "alpine:latest", "digest": "sha256:deadbeef"});
        assert_eq!(serde_json::to_value(&listed).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<ImageListOutputItem>(value).unwrap(),
            listed
        );

        let downloaded = ImageDownloadOutput {
            digest: "sha256:deadbeef".into(),
        };
        let value = json!({"digest": "sha256:deadbeef"});
        assert_eq!(serde_json::to_value(&downloaded).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<ImageDownloadOutput>(value).unwrap(),
            downloaded
        );

        let uploaded = ImageUploadOutput {
            digest: "sha256:deadbeef".into(),
        };
        let value = json!({"digest": "sha256:deadbeef"});
        assert_eq!(serde_json::to_value(&uploaded).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<ImageUploadOutput>(value).unwrap(),
            uploaded
        );
    }
}
