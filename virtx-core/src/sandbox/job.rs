//! Sandbox jobs: a process run in a sandbox, what starting one takes, and the entries of its
//! log.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de};

/// A sandbox job, as the server answers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxJob {
    /// The job's id, which every request about it names it by.
    pub id: String,

    pub kind: SandboxJobKind,

    /// Its process's pid in the sandbox. Not what names the job: a pid the sandbox gives again
    /// never names another.
    pub pid: u32,

    /// The argv it was started with.
    pub cmd: Vec<String>,

    /// Whether its process runs still.
    pub running: bool,

    /// When its process started, as an RFC 3339 time in UTC.
    pub started_at: String,

    /// Once it has ended, when, as an RFC 3339 time in UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,

    /// Once it has ended, its exit status; `128 + signal` for one a signal ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,

    /// Once it has ended, why, if it did not end by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SandboxJobEndReason>,
}

/// What a sandbox job does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxJobKind {
    /// Runs a process.
    Exec,
}

/// What starting a process takes: `POST /sandboxes/{id}/jobs/exec/`'s body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxExecArgs {
    /// The argv, with no shell: `["sh", "-c", "..."]` for one. An empty one is refused.
    pub cmd: Vec<String>,

    /// Whether the client writes to its stdin. Without it, its stdin is empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdin: bool,

    /// Milliseconds before it is killed, with no grace period. Without it, no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,

    /// Variables set for the process on top of the guest's environment, each name to its value:
    /// one the guest has already is overridden. A name that is empty or holds `=` or NUL, and a
    /// value that holds NUL, are refused.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "variables"
    )]
    pub env: BTreeMap<String, String>,

    /// The process's working directory, made first where it is not there. The guest's default
    /// when unset; an empty one, or one that holds NUL, is refused.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "directory"
    )]
    pub cwd: Option<String>,
}

/// An exec's `env`, each name and value one a process's environment can hold.
fn variables<'de, D: Deserializer<'de>>(to: D) -> Result<BTreeMap<String, String>, D::Error> {
    let env = BTreeMap::<String, String>::deserialize(to)?;
    let unheld = env.iter().find_map(|(name, value)| {
        if name.is_empty() || name.contains(['=', '\0']) {
            Some(format!("the name {name:?}"))
        } else {
            value
                .contains('\0')
                .then(|| format!("NUL in {name:?}'s value"))
        }
    });
    match unheld {
        Some(unheld) => Err(de::Error::custom(format_args!(
            "an object of variables' names to their values, each name not empty and without `=` \
             or NUL and each value without NUL, not with {unheld}"
        ))),
        None => Ok(env),
    }
}

/// An exec's `cwd`, a path a process can be started in.
fn directory<'de, D: Deserializer<'de>>(to: D) -> Result<Option<String>, D::Error> {
    let cwd = Option::<String>::deserialize(to)?;
    match cwd.as_deref() {
        Some(dir) if dir.is_empty() || dir.contains('\0') => Err(de::Error::custom(
            "a directory's path, not empty and without NUL",
        )),
        _ => Ok(cwd),
    }
}

impl SandboxExecArgs {
    /// `cmd`, with an empty stdin, no limit, the guest's own environment and working directory;
    /// [`stdin`](Self::stdin), [`timeout_ms`](Self::timeout_ms), [`env`](Self::env) and
    /// [`cwd`](Self::cwd) chain after it.
    pub fn new(cmd: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            cmd: cmd.into_iter().map(Into::into).collect(),
            stdin: false,
            timeout_ms: None,
            env: BTreeMap::new(),
            cwd: None,
        }
    }

    /// Whether the client writes to its stdin.
    pub fn stdin(mut self, stdin: bool) -> Self {
        self.stdin = stdin;
        self
    }

    /// Kill it after `ms` milliseconds.
    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    /// Set `name` to `value` for the process, beside the variables set before.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    /// Run it in `dir`, made first where it is not there.
    pub fn cwd(mut self, dir: impl Into<String>) -> Self {
        self.cwd = Some(dir.into());
        self
    }
}

/// What signalling a process takes: `POST .../jobs/{job}/signal`'s body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxSignalArgs {
    /// A name as Linux gives it, such as `SIGTERM`.
    pub signal: String,
}

/// What writing to a process's stdin takes: `POST .../jobs/{job}/stdin`'s body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxStdinArgs {
    /// Written as it is, as UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,

    /// Close the stdin, after `data`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub eof: bool,
}

/// One entry of a sandbox job's log. As JSON, an object of one member, as `{"stdout": "..."}`.
///
/// An entry of a kind a later version of the protocol adds is read as
/// [`Other`](Self::Other), for a reader to pass over, so a log with one still reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[non_exhaustive]
pub enum SandboxJobEntry {
    /// A line the process wrote to stdout, without its line ending.
    Stdout(String),

    /// A line the process wrote to stderr, without its line ending.
    Stderr(String),

    /// The log reached the server's limit: nothing it wrote after is kept or sent.
    Truncated {},

    /// How it ended, last.
    End(SandboxJobEnd),

    /// One of a kind this version does not know.
    #[serde(skip)]
    Other(crate::UnknownEntry),
}

crate::log_entry::open_entry!(SandboxJobEntry);

/// How a process ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxJobEnd {
    /// Its exit status; `128 + signal` for one a signal ended.
    pub code: i32,

    /// Why, if it did not end by itself: without one, it exited, or a signal sent it ended it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SandboxJobEndReason>,
}

impl SandboxJobEnd {
    /// The process's own end, with `code`.
    pub fn exited(code: i32) -> Self {
        Self { code, reason: None }
    }
}

/// Why a process did not end by itself: it was killed, as `SIGKILL` does, its `code` `137`.
///
/// A reason a later version of the protocol adds is read as [`Other`](Self::Other), as it was
/// sent, so a job and its log still read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SandboxJobEndReason {
    /// Its `timeout_ms` ran out.
    Timeout,

    /// Its job was cancelled: removed while it ran, by its own `DELETE`.
    Cancelled,

    /// Its sandbox was deleted under it, and everything it had with it.
    SandboxDeleted,

    /// Its sandbox's VM exited on its own under it.
    VmExited,

    /// Its memory ran out: it, or a process it started, was killed for want of memory,
    /// at the most its command may take or the machine's.
    Oom,

    /// Its server restarted while it ran: a sandbox kept across a restart keeps its jobs, and
    /// each that ran then is ended so.
    Restarted,

    /// One this version does not know, as the server said it.
    #[serde(untagged)]
    Other(String),
}

/// What an exec read with its log yields
/// ([`Client::exec_sandbox_with_log`](crate::Client::exec_sandbox_with_log)): its job, once,
/// first; then each entry of its log, until its end. As JSON, `{"job": {...}}`, or the entry as
/// a log's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ExecItem", into = "ExecItem")]
pub enum SandboxExecItem {
    Job(SandboxJob),
    Log(crate::LogEntry<SandboxJobEntry>),
}

/// [`SandboxExecItem`] as JSON has it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum ExecItem {
    Job { job: SandboxJob },
    Log(crate::LogEntry<SandboxJobEntry>),
}

impl From<ExecItem> for SandboxExecItem {
    fn from(item: ExecItem) -> Self {
        match item {
            ExecItem::Job { job } => SandboxExecItem::Job(job),
            ExecItem::Log(entry) => SandboxExecItem::Log(entry),
        }
    }
}

impl From<SandboxExecItem> for ExecItem {
    fn from(item: SandboxExecItem) -> Self {
        match item {
            SandboxExecItem::Job(job) => ExecItem::Job { job },
            SandboxExecItem::Log(entry) => ExecItem::Log(entry),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_exec_s_env_is_an_object_of_names_and_cwd_a_path_each_left_out_unset() {
        let args = SandboxExecArgs::new(["env"])
            .env("A", "1")
            .env("B", "two words")
            .cwd("/work");
        let value = json!({"cmd": ["env"], "env": {"A": "1", "B": "two words"}, "cwd": "/work"});
        assert_eq!(serde_json::to_value(&args).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<SandboxExecArgs>(value).unwrap(),
            args
        );
        let bare = SandboxExecArgs::new(["env"]);
        assert_eq!(
            serde_json::to_value(&bare).unwrap(),
            json!({"cmd": ["env"]})
        );
    }

    #[test]
    fn an_env_or_a_cwd_no_process_can_be_given_is_refused() {
        let refused = |value| serde_json::from_value::<SandboxExecArgs>(value).unwrap_err();
        for name in ["", "A=B", "A\0"] {
            let said = refused(json!({"cmd": ["env"], "env": {name: "1"}})).to_string();
            assert!(said.contains(&format!("the name {name:?}")), "{said}");
        }
        let said = refused(json!({"cmd": ["env"], "env": {"A": "a\0b"}})).to_string();
        assert!(said.contains(r#"NUL in "A"'s value"#), "{said}");
        for cwd in ["", "/a\0b"] {
            let said = refused(json!({"cmd": ["pwd"], "cwd": cwd})).to_string();
            assert!(said.contains("a directory's path"), "{cwd:?}: {said}");
        }
        let unset = json!({"cmd": ["pwd"], "cwd": null});
        let unset = serde_json::from_value::<SandboxExecArgs>(unset).unwrap();
        assert_eq!(unset.cwd, None);
    }

    #[test]
    fn an_entry_is_an_object_of_one_member() {
        let cases = [
            (
                SandboxJobEntry::Stdout("hi".into()),
                json!({"stdout": "hi"}),
            ),
            (SandboxJobEntry::Truncated {}, json!({"truncated": {}})),
            (
                SandboxJobEntry::End(SandboxJobEnd::exited(137)),
                json!({"end": {"code": 137}}),
            ),
            (
                SandboxJobEntry::End(SandboxJobEnd {
                    code: 137,
                    reason: Some(SandboxJobEndReason::Timeout),
                }),
                json!({"end": {"code": 137, "reason": "timeout"}}),
            ),
            (
                SandboxJobEntry::End(SandboxJobEnd {
                    code: 137,
                    reason: Some(SandboxJobEndReason::Cancelled),
                }),
                json!({"end": {"code": 137, "reason": "cancelled"}}),
            ),
            (
                SandboxJobEntry::End(SandboxJobEnd {
                    code: 137,
                    reason: Some(SandboxJobEndReason::SandboxDeleted),
                }),
                json!({"end": {"code": 137, "reason": "sandbox_deleted"}}),
            ),
            (
                SandboxJobEntry::End(SandboxJobEnd {
                    code: 137,
                    reason: Some(SandboxJobEndReason::VmExited),
                }),
                json!({"end": {"code": 137, "reason": "vm_exited"}}),
            ),
            (
                SandboxJobEntry::End(SandboxJobEnd {
                    code: 137,
                    reason: Some(SandboxJobEndReason::Oom),
                }),
                json!({"end": {"code": 137, "reason": "oom"}}),
            ),
            (
                SandboxJobEntry::End(SandboxJobEnd {
                    code: 137,
                    reason: Some(SandboxJobEndReason::Restarted),
                }),
                json!({"end": {"code": 137, "reason": "restarted"}}),
            ),
        ];
        for (entry, value) in cases {
            assert_eq!(serde_json::to_value(&entry).unwrap(), value);
            assert_eq!(
                serde_json::from_value::<SandboxJobEntry>(value).unwrap(),
                entry
            );
        }
    }

    #[test]
    fn a_job_and_its_end_are_read_past_members_they_do_not_know() {
        let value = json!({
            "id": "j",
            "kind": "exec",
            "pid": 7,
            "cmd": ["true"],
            "running": false,
            "started_at": "2026-12-10T05:00:00.000Z",
            "ended_at": "2026-12-10T05:00:01.000Z",
            "code": 0,
            "cell": "c1",
        });
        let job: SandboxJob = serde_json::from_value(value).unwrap();
        assert_eq!(job.code, Some(0));

        let value = json!({"end": {"code": 137, "signal": "SIGKILL"}});
        assert_eq!(
            serde_json::from_value::<SandboxJobEntry>(value).unwrap(),
            SandboxJobEntry::End(SandboxJobEnd::exited(137))
        );
    }

    #[test]
    fn a_job_says_why_the_server_ended_it_and_only_then() {
        let mut job = SandboxJob {
            id: "j".into(),
            kind: SandboxJobKind::Exec,
            pid: 7,
            cmd: vec!["sleep".into(), "9".into()],
            running: false,
            started_at: "2026-12-10T05:00:00.000Z".into(),
            ended_at: Some("2026-12-10T05:00:09.000Z".into()),
            code: Some(137),
            reason: None,
        };
        let value = json!({
            "id": "j",
            "kind": "exec",
            "pid": 7,
            "cmd": ["sleep", "9"],
            "running": false,
            "started_at": "2026-12-10T05:00:00.000Z",
            "ended_at": "2026-12-10T05:00:09.000Z",
            "code": 137,
        });
        assert_eq!(serde_json::to_value(&job).unwrap(), value);
        assert_eq!(serde_json::from_value::<SandboxJob>(value).unwrap(), job);

        job.reason = Some(SandboxJobEndReason::Timeout);
        let value = serde_json::to_value(&job).unwrap();
        assert_eq!(value["reason"], "timeout");
        assert_eq!(serde_json::from_value::<SandboxJob>(value).unwrap(), job);
    }

    #[test]
    fn a_reason_this_version_does_not_know_is_read_as_the_server_said_it() {
        let value = json!({"end": {"code": 137, "reason": "disk_full"}});
        let entry = serde_json::from_value::<SandboxJobEntry>(value.clone()).unwrap();
        assert_eq!(
            entry,
            SandboxJobEntry::End(SandboxJobEnd {
                code: 137,
                reason: Some(SandboxJobEndReason::Other("disk_full".into())),
            })
        );
        assert_eq!(serde_json::to_value(&entry).unwrap(), value);
    }

    #[test]
    fn an_entry_of_a_kind_this_version_does_not_know_is_read_to_be_passed_over() {
        let other = crate::LogEntry {
            id: 4,
            entry: SandboxJobEntry::Other(crate::UnknownEntry {
                kind: "progress".into(),
            }),
        };
        let read = json!({"id": 4, "progress": {"done": 3}});
        assert_eq!(
            serde_json::from_value::<crate::LogEntry<SandboxJobEntry>>(read).unwrap(),
            other
        );
        assert_eq!(
            serde_json::to_value(&other).unwrap(),
            json!({"id": 4, "progress": null})
        );
        let item: SandboxExecItem =
            serde_json::from_value(json!({"id": 4, "progress": {"done": 3}})).unwrap();
        assert_eq!(item, SandboxExecItem::Log(other));
    }

    #[test]
    fn an_entry_of_a_kind_this_version_knows_that_does_not_read_is_refused() {
        for malformed in [
            json!({"id": 9, "stdout": 5}),
            json!({"id": 9, "stderr": null}),
            json!({"id": 9, "truncated": 1}),
            json!({"id": 9, "end": {}}),
            json!({"id": 9, "end": {"code": "x"}}),
        ] {
            let read =
                serde_json::from_value::<crate::LogEntry<SandboxJobEntry>>(malformed.clone());
            assert!(read.is_err(), "{malformed} read as {read:?}");
        }
    }

    #[test]
    fn an_exec_says_only_what_it_asked_for() {
        let value = serde_json::to_value(SandboxExecArgs::new(["true"])).unwrap();
        assert_eq!(value, json!({"cmd": ["true"]}));
        let value =
            serde_json::to_value(SandboxExecArgs::new(["cat"]).stdin(true).timeout_ms(5)).unwrap();
        assert_eq!(
            value,
            json!({"cmd": ["cat"], "stdin": true, "timeout_ms": 5})
        );
    }

    #[test]
    fn an_exec_read_with_its_log_is_its_job_then_its_entries() {
        let job = json!({
            "id": "j",
            "kind": "exec",
            "pid": 1,
            "cmd": ["x"],
            "running": true,
            "started_at": "2026-12-10T05:00:00.000Z",
        });
        let item: SandboxExecItem = serde_json::from_value(json!({"job": job})).unwrap();
        assert!(matches!(&item, SandboxExecItem::Job(job) if job.id == "j"));
        assert_eq!(serde_json::to_value(&item).unwrap(), json!({"job": job}));
        let entry = json!({"id": 2, "end": {"code": 0}});
        let item: SandboxExecItem = serde_json::from_value(entry.clone()).unwrap();
        assert_eq!(
            item,
            SandboxExecItem::Log(crate::LogEntry {
                id: 2,
                entry: SandboxJobEntry::End(SandboxJobEnd::exited(0)),
            })
        );
        assert_eq!(serde_json::to_value(&item).unwrap(), entry);
    }
}
