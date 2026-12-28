//! A sandbox and the jobs in it, each with the client its requests go through.

use virtx_core::{
    FileRoot, LogEntry, Sandbox as SandboxInfo, SandboxExecArgs, SandboxExecItem,
    SandboxJob as SandboxJobInfo, SandboxJobEntry, SandboxResizeArgs,
};

use crate::{Call, Client, Error, Events, JobEnd, StartedJob, files, job::sealed::Ends};

/// A sandbox the server holds, as making it or asking for it answered, and the client that
/// reaches it: what is needed to run processes in it, and its files, through
/// [`Files`](crate::Files).
///
/// Cloning holds the same client once more. Dropping it leaves the sandbox as it is; it goes
/// with [`remove`](Self::remove).
#[derive(Clone)]
pub struct Sandbox {
    client: Client,
    info: SandboxInfo,
}

impl Sandbox {
    pub(crate) fn new(client: Client, info: SandboxInfo) -> Sandbox {
        Sandbox { client, info }
    }

    /// The client its requests go through.
    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn id(&self) -> &str {
        &self.info.id
    }

    /// The name it was made with, which finds it again ([`Client::find_sandbox`]).
    pub fn name(&self) -> Option<&str> {
        self.info.name.as_deref()
    }

    /// What the server answered about it: its image and the tag it was made by, where its VM
    /// is ([`SandboxState`](crate::SandboxState)), its size, when it was made, and its ports.
    /// As it was answered: [`Client::get_sandbox`] asks again.
    pub fn info(&self) -> &SandboxInfo {
        &self.info
    }

    /// Start a process in it as `args` says; see [`SandboxExecArgs::new`]. Its output and how
    /// it ended are the job's [`log`](SandboxJob::log), or [`StartedJob::log`].
    pub fn exec(&self, args: &SandboxExecArgs) -> StartedJob<SandboxJob, SandboxJobEntry> {
        self.client.exec_sandbox(&self.info.id, args)
    }

    /// Start a process in it as `args` says, and read its log: its job, once, first, then each
    /// entry until its `end`. One request where the server answers an exec with its log, two
    /// elsewhere; [`exec`](Self::exec)'s log is always two. Dropping it leaves the job running.
    pub fn exec_with_log(&self, args: &SandboxExecArgs) -> Events<SandboxExecItem> {
        self.client.exec_sandbox_with_log(&self.info.id, args)
    }

    /// Every job in it.
    pub fn jobs(&self) -> Call<Vec<SandboxJob>> {
        self.client.list_sandbox_job(&self.info.id)
    }

    /// The job `id` in it.
    pub fn job(&self, id: impl AsRef<str>) -> Call<SandboxJob> {
        self.client.get_sandbox_job(&self.info.id, id)
    }

    /// The job `info` describes in it, reached through its client, without asking the server.
    pub fn job_from(&self, info: SandboxJobInfo) -> SandboxJob {
        SandboxJob::new(self.client.clone(), self.info.id.clone(), info)
    }

    /// Resize it as `args` says: its vCPUs and memory from its VM's next boot on, and its disk
    /// grown, never shrunk, to as large as its VM next boots with. A VM up and unused is
    /// stopped for its vCPUs or memory to change, and one in use is refused `409`; its disk alone
    /// stops nothing. Answers it as it is to be, with its `state` now: one `Up` is the size it
    /// booted with until it boots again.
    pub fn resize(&self, args: &SandboxResizeArgs) -> Call<Sandbox> {
        self.client.resize_sandbox(&self.info.id, args)
    }

    /// Stop it, end its jobs, and forget it, with everything it wrote outside its named volumes.
    pub fn remove(&self) -> Call<()> {
        self.client.remove_sandbox(&self.info.id)
    }
}

impl files::sealed::Root for Sandbox {
    fn client(&self) -> &Client {
        &self.client
    }

    fn root(&self) -> FileRoot {
        FileRoot::Sandbox(self.info.id.clone())
    }
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Sandbox").field(&self.info).finish()
    }
}

/// A process run in a sandbox, as starting it or asking for it answered, and the client and
/// sandbox that reach it: what signals it, writes to its stdin and reads its log.
///
/// Cloning holds the same client once more. Dropping it leaves the job as it is; it goes with
/// [`remove`](Self::remove).
#[derive(Clone)]
pub struct SandboxJob {
    client: Client,
    sandbox: String,
    info: SandboxJobInfo,
}

impl SandboxJob {
    pub(crate) fn new(client: Client, sandbox: String, info: SandboxJobInfo) -> SandboxJob {
        SandboxJob {
            client,
            sandbox,
            info,
        }
    }

    /// The client its requests go through.
    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn id(&self) -> &str {
        &self.info.id
    }

    /// The id of the sandbox it runs in.
    pub fn sandbox_id(&self) -> &str {
        &self.sandbox
    }

    /// What the server answered about it: its process, and whether and how it had ended, as
    /// it was then.
    pub fn info(&self) -> &SandboxJobInfo {
        &self.info
    }

    /// It as the server has it now.
    pub fn get(&self) -> Call<SandboxJob> {
        self.client.get_sandbox_job(&self.sandbox, &self.info.id)
    }

    /// Send `signal`, such as `SIGTERM`, to its process and every process it started.
    pub fn signal(&self, signal: impl AsRef<str>) -> Call<()> {
        self.client
            .signal_sandbox_job(&self.sandbox, &self.info.id, signal)
    }

    /// Write `data` to its process's stdin, then close it if `eof`. Answers once it is written:
    /// a caller writes again only then, so the writes land in order.
    pub fn write_stdin(&self, data: Option<impl Into<String>>, eof: bool) -> Call<()> {
        self.client
            .write_sandbox_job_stdin(&self.sandbox, &self.info.id, data, eof)
    }

    /// Its log, its process's output, from its start or after its `after`th entry, until its
    /// `end` entry. Dropping it leaves the job as it is.
    pub fn log(&self, after: Option<u64>) -> Events<LogEntry<SandboxJobEntry>> {
        self.client
            .sandbox_job_log(&self.sandbox, &self.info.id, after)
    }

    /// Follow it to its end, printing what its process writes to stdout and stderr as it
    /// wrote them if `print`: its exit status, `128 + signal` for one a signal ended.
    pub fn complete(&self, print: bool) -> JobEnd<SandboxJob> {
        JobEnd::new(self.log(None), print)
    }

    /// Cancel it if it runs, killing its process, and forget it.
    pub fn remove(&self) -> Call<()> {
        self.client.remove_sandbox_job(&self.sandbox, &self.info.id)
    }
}

impl Ends for SandboxJob {
    type Entry = SandboxJobEntry;
    type Output = i32;

    fn ended(entry: SandboxJobEntry, print: bool) -> Option<Result<i32, Error>> {
        match entry {
            SandboxJobEntry::Stdout(line) => {
                if print {
                    println!("{line}");
                }
                None
            }
            SandboxJobEntry::Stderr(line) => {
                if print {
                    eprintln!("{line}");
                }
                None
            }
            SandboxJobEntry::Truncated {} => {
                if print {
                    eprintln!("(the log reached the server's limit; the rest is not kept)");
                }
                None
            }
            SandboxJobEntry::End(end) => Some(Ok(end.code)),
            // A kind of entry this version does not know: passed over.
            _ => None,
        }
    }
}

impl std::fmt::Debug for SandboxJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxJob")
            .field("sandbox", &self.sandbox)
            .field("info", &self.info)
            .finish()
    }
}
