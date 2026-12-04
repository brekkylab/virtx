//! What each of the client's calls by name takes, as JSON, beside what its method's own args
//! type is: what the C ABI (`ffi`) and the browser's bindings (`web`) both read a call's
//! arguments as.

use serde::Deserialize;

use crate::{Error, PortSpec, package::PackagePutArgs, project::Role, volume::MountSource};

/// What names a project or a volume: `{"name": "..."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Name {
    pub(crate) name: String,
}

/// What names a project's members, or one of them, and the role to give them:
/// `{"project": "...", "user": "...", "role": "owner" or "member"}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Member {
    pub(crate) project: String,
    pub(crate) user: Option<String>,
    pub(crate) role: Option<Role>,
}

/// What names a sandbox or an image job: `{"id": "..."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Id {
    pub(crate) id: String,
}

/// A package, by its id or its name: `{"package": "..."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageNamed {
    pub(crate) package: String,
}

/// What keeping a package takes: `{"name": "...", "args": {...}}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackagePut {
    pub(crate) name: String,
    pub(crate) args: PackagePutArgs,
}

/// What making a sandbox of a package takes: `{"package": "...", "name": "...", "ports":
/// [...]}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageSandboxCreate {
    pub(crate) package: String,
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) ports: Vec<PortSpec>,
}

/// What resizing a sandbox takes: `{"id": "...", "vcpus": n, "memory_mib": n,
/// "disk_gib": n}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SandboxResize {
    pub(crate) id: String,
    pub(crate) vcpus: Option<u8>,
    pub(crate) memory_mib: Option<u32>,
    pub(crate) disk_gib: Option<u32>,
}

/// What reading an image job's log takes: `{"id": "...", "after": n}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageJobLogArgs {
    pub(crate) id: String,
    pub(crate) after: Option<u64>,
}

/// What names a volume's mounts, or one of them, and what mounting one takes:
/// `{"volume": "...", "path": "...", "source": {...}}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mount {
    pub(crate) volume: String,
    #[serde(default)]
    pub(crate) path: String,
    pub(crate) source: Option<MountSource>,
}

/// What starting a process takes: its sandbox beside what `SandboxExecArgs` holds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Exec {
    pub(crate) sandbox: String,
    pub(crate) cmd: Vec<String>,
    #[serde(default)]
    pub(crate) stdin: bool,
    pub(crate) timeout_ms: Option<u64>,
}

/// What names a sandbox's jobs, or one of them, and what each request to one takes beside:
/// `{"sandbox": "...", "job": "...", "signal": "...", "data": "...", "eof": bool,
/// "after": n}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Job {
    pub(crate) sandbox: String,
    pub(crate) job: Option<String>,
    pub(crate) signal: Option<String>,
    pub(crate) data: Option<String>,
    #[serde(default)]
    pub(crate) eof: bool,
    pub(crate) after: Option<u64>,
}

/// The argument that names no `field`, which the call takes.
pub(crate) fn missing(field: &str) -> Error {
    Error::Client(format!("missing field `{field}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_s_arguments_read_with_their_defaults() {
        let mount: Mount = serde_json::from_str(r#"{"volume": "v"}"#).unwrap();
        assert_eq!((mount.volume.as_str(), mount.path.as_str()), ("v", ""));
        assert!(mount.source.is_none());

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
