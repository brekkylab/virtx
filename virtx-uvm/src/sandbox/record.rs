//! What is kept of a sandbox past the process that made it: `<id>.json` beside its upper disk,
//! for a server started again over the same root to know it.
//!
//! ```text
//! <dir>/<id>.json        its record, written once it is made
//! <dir>/<id>.json.part   a record being written, renamed over the record once whole
//! ```

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use virtx_core::{SandboxCreateArgs, SandboxJob};

use super::Error;

/// A sandbox as it is kept on disk.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Record {
    /// What it was made with, its `image` the digest it booted, which it boots every time, and
    /// its size as it was last [resized](super::Sandbox::resize) to.
    pub(super) args: SandboxCreateArgs,
    /// The `name:tag` it was made by, where it was made by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tag: Option<String>,
    /// When it was made, as an RFC 3339 time in UTC: `None` in a record a server before it
    /// kept wrote, and filled as the sandbox is known again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) created_at: Option<String>,
    /// Whether its machine ended on its own: nothing boots it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) exited: bool,
    /// Its jobs as they were when one last started or ended: each that ran then ran when its
    /// process let it go, and is known again as ended so.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "kept_jobs"
    )]
    pub(super) jobs: Vec<SandboxJob>,
}

/// A record's jobs, each that a server which kept no times kept read as started now, as it is
/// known again: the wire's `SandboxJob` has `started_at` always.
fn kept_jobs<'de, D: serde::Deserializer<'de>>(read: D) -> Result<Vec<SandboxJob>, D::Error> {
    use serde::de::Error as _;
    let jobs = Vec::<serde_json::Map<String, serde_json::Value>>::deserialize(read)?;
    let now = super::job::now();
    jobs.into_iter()
        .map(|mut job| {
            job.entry("started_at")
                .or_insert_with(|| now.clone().into());
            serde_json::from_value(job.into()).map_err(D::Error::custom)
        })
        .collect()
}

impl Record {
    /// Where sandbox `id`'s record is under `dir`.
    pub(super) fn path(dir: &Path, id: &str) -> PathBuf {
        dir.join(format!("{id}.json"))
    }

    /// Where sandbox `id`'s record is written before it is renamed over [`Record::path`].
    pub(super) fn part(dir: &Path, id: &str) -> PathBuf {
        dir.join(format!("{id}.json.part"))
    }

    /// The image it boots, by the digest its making resolved.
    pub(super) fn image(&self) -> Result<crate::Digest, Error> {
        let virtx_core::ImageName::Digest { digest } = &self.args.image else {
            return Err(Error::Invalid(
                "its record names its image by no digest".into(),
            ));
        };
        digest
            .parse()
            .map_err(|e| Error::Invalid(format!("{digest}: {e}")))
    }

    /// Sandbox `id`'s record under `dir`.
    pub(super) fn read(dir: &Path, id: &str) -> Result<Record, Error> {
        let path = Record::path(dir, id);
        let failed = |source| Error::Io {
            context: format!("reading {}", path.display()),
            source,
        };
        let json = fs::read(&path).map_err(failed)?;
        serde_json::from_slice(&json).map_err(|e| failed(e.into()))
    }

    /// Write it as sandbox `id`'s record under `dir`, whole or not at all, and synced
    /// ([`crate::durable::replace`]).
    pub(super) fn write(&self, dir: &Path, id: &str) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        crate::durable::replace(&Record::path(dir, id), &Record::part(dir, id), |file| {
            file.write_all(&bytes)
        })
    }

    /// Write it as [`write`](Record::write) does, but not synced, for its jobs alone: a command
    /// is answered once its job is in the record, and would wait for the disk each time.
    pub(super) fn write_jobs(&self, dir: &Path, id: &str) -> io::Result<()> {
        let part = Record::part(dir, id);
        fs::write(&part, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&part, Record::path(dir, id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_as_it_was_written_and_leaves_no_part() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = Record {
            args: SandboxCreateArgs::new(
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ),
            tag: Some("alpine:3.20".into()),
            created_at: Some("2026-12-11T00:00:00.000Z".into()),
            exited: false,
            jobs: Vec::new(),
        };
        record.write(dir.path(), "kept").unwrap();
        assert_eq!(Record::read(dir.path(), "kept").unwrap(), record);
        record.exited = true;
        record.write(dir.path(), "kept").unwrap();
        assert_eq!(Record::read(dir.path(), "kept").unwrap(), record);
        assert!(!Record::part(dir.path(), "kept").exists());
        assert!(Record::read(dir.path(), "none").is_err());
    }

    #[test]
    fn a_record_a_server_before_its_making_was_kept_wrote_reads_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let digest = format!("sha256:{}", "0".repeat(64));
        let older = serde_json::json!({
            "args": { "image": { "type": "digest", "digest": digest } },
            "exited": true,
        });
        std::fs::write(Record::path(dir.path(), "older"), older.to_string()).unwrap();
        let read = Record::read(dir.path(), "older").unwrap();
        assert_eq!((read.tag, read.created_at, read.exited), (None, None, true));
    }

    #[test]
    fn a_job_a_server_kept_without_times_is_read_as_started_when_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let before = super::super::job::now();
        let record = serde_json::json!({
            "args": SandboxCreateArgs::new(digest),
            "jobs": [
                {"id": "ran", "kind": "exec", "pid": 7, "cmd": ["sleep", "60"], "running": true},
                {
                    "id": "done", "kind": "exec", "pid": 8, "cmd": ["true"], "running": false,
                    "started_at": "2026-12-10T05:00:00.000Z", "code": 0,
                },
            ],
        });
        fs::write(Record::path(dir.path(), "old"), record.to_string()).unwrap();
        let jobs = Record::read(dir.path(), "old").unwrap().jobs;
        assert!(jobs[0].started_at >= before, "{}", jobs[0].started_at);
        assert_eq!(jobs[1].started_at, "2026-12-10T05:00:00.000Z");
    }
}
