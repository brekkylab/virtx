use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use http_over_x::sse::Log;
use tokio::sync::oneshot;
use virtx_core::{SandboxJob, SandboxJobEnd, SandboxJobEndReason, SandboxJobEntry, SandboxJobKind};

use super::sandbox::{LOG_LIMIT, SIGKILL};
use crate::machine::wire::Taken;

/// A process in a sandbox, as it is answered, and its log.
pub struct Job {
    job: Mutex<SandboxJob>,
    log: Arc<Log<SandboxJobEntry>>,
    /// Why the server kills it, once it has set out to: what its end says if it is killed.
    killing: Mutex<Option<SandboxJobEndReason>>,
    /// When it ended, once it has: of the ended jobs a sandbox keeps, the one that ended first
    /// goes first.
    ended_at: Mutex<Option<Instant>>,
    /// Its stdin, and the writes sent to it not yet written.
    stdin: Mutex<Stdin>,
    /// Held while a write to its stdin is under way, so they go one at a time.
    writing: tokio::sync::Mutex<()>,
}

/// A job's stdin: whether it takes writes still, whether the guest has said it gone, the number
/// the next write is sent under, and each write sent and not yet answered, by that number:
/// whether it was `eof`, and who waits.
#[derive(Default)]
struct Stdin {
    open: bool,
    gone: bool,
    next: u64,
    waiting: HashMap<u64, (bool, oneshot::Sender<Written>)>,
}

/// What the guest answered a write to a job's stdin: how many bytes of its data went in, and
/// what became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Written {
    pub(super) bytes: u64,
    pub(super) taken: Taken,
}

impl Job {
    /// A job for the process `pid` started now, as `id`, running `cmd`, its stdin open if
    /// `stdin`.
    pub(super) fn started(id: String, pid: u32, cmd: Vec<String>, stdin: bool) -> Arc<Job> {
        let job = SandboxJob {
            id,
            kind: SandboxJobKind::Exec,
            pid,
            cmd,
            running: true,
            started_at: now(),
            ended_at: None,
            code: None,
            reason: None,
        };
        Job::new(job, stdin)
    }

    /// A job for `job`, its stdin open if `stdin`.
    fn new(job: SandboxJob, stdin: bool) -> Arc<Job> {
        Arc::new(Job {
            job: Mutex::new(job),
            log: Log::new(LOG_LIMIT, SandboxJobEntry::Truncated {}),
            stdin: Mutex::new(Stdin {
                open: stdin,
                ..Stdin::default()
            }),
            writing: tokio::sync::Mutex::new(()),
            killing: Mutex::new(None),
            ended_at: Mutex::new(None),
        })
    }

    /// `job`, as a sandbox kept past its process had it, known again: ended as it ended, or,
    /// one that ran then, as killed for its server's restart. One without an `ended_at` (one
    /// killed so, or one an older server kept ended) ends as it is known again. Its log is its
    /// end alone.
    pub(super) fn kept(mut job: SandboxJob) -> Arc<Job> {
        if job.running {
            (job.running, job.code) = (false, Some(128 + SIGKILL));
            job.reason = Some(SandboxJobEndReason::Restarted);
        }
        if job.ended_at.is_none() {
            job.ended_at = Some(ended_now(&job.started_at));
        }
        let end = SandboxJobEnd {
            code: job.code.unwrap_or(128 + SIGKILL),
            reason: job.reason.clone(),
        };
        let kept = Job::new(job, false);
        kept.log.end(SandboxJobEntry::End(end), || {
            *kept.ended_at.lock().unwrap() = Some(Instant::now());
        });
        kept
    }

    /// The job as it is now.
    pub fn get(&self) -> SandboxJob {
        self.job.lock().unwrap().clone()
    }

    /// Its output, and its end once it has ended.
    pub fn log(&self) -> &Arc<Log<SandboxJobEntry>> {
        &self.log
    }

    pub(super) fn write(&self, entry: SandboxJobEntry) {
        self.log.push(entry);
    }

    /// The server kills it for `reason`, if it runs still: what its end says once a `SIGKILL`
    /// ends it, unless it is killed for another reason first.
    pub(super) fn killing(&self, reason: SandboxJobEndReason) {
        let running = self.job.lock().unwrap().running;
        let mut killing = self.killing.lock().unwrap();
        if running && killing.is_none() {
            *killing = Some(reason);
        }
    }

    /// End it with `code`, as its process ended, if it runs still: killed, for why the server
    /// killed it, if it did, or for its memory running out where the guest says `oom`.
    pub(super) fn end(&self, code: i32, oom: bool) {
        let killed = code == 128 + SIGKILL;
        let reason = killed
            .then(|| self.killing.lock().unwrap().clone())
            .flatten();
        let reason = reason.or((killed && oom).then_some(SandboxJobEndReason::Oom));
        self.end_as(SandboxJobEnd { code, reason });
    }

    /// End it now, if it runs still, as killed for `reason`, or for the reason it is being
    /// killed for already: whatever its process does after is not its job's.
    pub(super) fn cut(&self, reason: SandboxJobEndReason) {
        let reason = self.killing.lock().unwrap().clone().unwrap_or(reason);
        self.end_as(SandboxJobEnd {
            code: 128 + SIGKILL,
            reason: Some(reason),
        });
    }

    /// End it as `end` says, if it runs still. What its stdin was sent and has not taken never
    /// will be: whoever waits on it is told so.
    fn end_as(&self, end: SandboxJobEnd) {
        *self.stdin.lock().unwrap() = Stdin::default();
        let (code, reason) = (end.code, end.reason.clone());
        self.log.end(SandboxJobEntry::End(end), || {
            let mut job = self.job.lock().unwrap();
            (job.running, job.code, job.reason) = (false, Some(code), reason);
            job.ended_at = Some(ended_now(&job.started_at));
            *self.ended_at.lock().unwrap() = Some(Instant::now());
        });
    }

    /// When it ended, once it has.
    pub(super) fn ended_at(&self) -> Option<Instant> {
        *self.ended_at.lock().unwrap()
    }

    pub(super) fn remove(&self) {
        self.log.remove();
    }

    /// Its pid, and whether it runs still.
    pub(super) fn pid(&self) -> (u32, bool) {
        let job = self.job.lock().unwrap();
        (job.pid, job.running)
    }

    /// Send what `send` sends to its stdin, if it is open, under the number it is given, closing
    /// it if `eof`: done once the guest answers it [written](Job::written), which is once it is
    /// in the process's stdin or never will be. One write at a time. `None` for a stdin closed,
    /// or never open, and for a write its process went away from before an answer.
    pub(super) async fn write_stdin(
        &self,
        eof: bool,
        send: impl FnOnce(u64) -> Result<(), super::Error>,
    ) -> Result<Option<Written>, super::Error> {
        let _turn = self.writing.lock().await;
        // Registered before the send, so its answer finds it. Sent unlocked: the send blocks
        // until the guest reads it, and the reader of the guest's answers takes this lock.
        let (seq, written) = {
            let mut stdin = self.stdin.lock().unwrap();
            if !stdin.open {
                return Ok(None);
            }
            let seq = stdin.next;
            stdin.next += 1;
            let (told, written) = oneshot::channel();
            stdin.waiting.insert(seq, (eof, told));
            stdin.open = !eof;
            (seq, written)
        };
        if let Err(e) = send(seq) {
            // Unsent: as if never asked, unless the job ended or its stdin went meanwhile.
            // `next` stays: part of it may have reached the guest.
            let mut stdin = self.stdin.lock().unwrap();
            if stdin.waiting.remove(&seq).is_some() && eof && !stdin.gone {
                stdin.open = true;
            }
            return Err(e);
        }
        Ok(written.await.ok())
    }

    /// The guest has answered the write `seq` to its stdin. One [`Closed`](Taken::Closed)
    /// leaves its stdin closed: its reader is gone. One [`Full`](Taken::Full) was not taken, so
    /// its `eof`, if it had one, did not close it, unless another write found it gone.
    pub(super) fn written(&self, seq: u64, written: Written) {
        let mut stdin = self.stdin.lock().unwrap();
        let Some((eof, told)) = stdin.waiting.remove(&seq) else {
            return;
        };
        match written.taken {
            Taken::Whole => {}
            Taken::Closed => (stdin.open, stdin.gone) = (false, true),
            Taken::Full => stdin.open |= eof && !stdin.gone,
        }
        let _ = told.send(written);
    }
}

/// The time now, as the protocol writes one: RFC 3339, in UTC, to the millisecond.
pub(super) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The time now, for the end of a job that started at `started_at`: never before it, which a
/// clock stepped back, or one behind the host's that started it, would write. Times written
/// as [`now`] writes them order as their strings do.
fn ended_now(started_at: &str) -> String {
    now().max(started_at.to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use chrono::{DateTime, Utc};

    use super::*;
    use crate::sandbox::Error;

    fn job() -> Arc<Job> {
        Job::started("j".into(), 7, vec!["cat".into()], true)
    }

    fn time(at: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(at).unwrap().to_utc()
    }

    #[test]
    fn a_job_says_when_it_started_and_once_it_ends_when_it_ended() {
        // Written to the millisecond, so a time written is up to one under the one it was.
        let before = Utc::now() - chrono::TimeDelta::milliseconds(1);
        let job = job();
        let started = job.get();
        assert!(started.started_at.ends_with('Z'), "{}", started.started_at);
        let started_at = time(&started.started_at);
        assert!(started_at >= before && started_at <= Utc::now());
        assert_eq!(started.ended_at, None);

        job.end(0, false);
        let ended = job.get();
        assert_eq!(ended.started_at, started.started_at);
        let ended_at = ended.ended_at.expect("an ended job says when it ended");
        assert!(time(&ended_at) >= started_at);

        // A millisecond on, so a second end that wrote its own time would show it.
        std::thread::sleep(Duration::from_millis(2));
        job.end(1, false);
        assert_eq!(
            job.get().ended_at,
            Some(ended_at),
            "only its first end counts"
        );
    }

    #[test]
    fn a_job_kept_running_across_a_restart_ends_then_and_one_ended_keeps_its_end() {
        let running = job().get();
        let kept = Job::kept(running.clone()).get();
        assert_eq!(kept.started_at, running.started_at);
        let ended_at = kept.ended_at.expect("killed for the restart, it has ended");
        assert!(time(&ended_at) >= time(&running.started_at));

        let ended = SandboxJob {
            ended_at: Some("2026-12-10T05:00:01.000Z".into()),
            running: false,
            code: Some(0),
            ..running
        };
        assert_eq!(Job::kept(ended.clone()).get(), ended);
    }

    #[test]
    fn a_job_never_ends_before_it_started_whatever_the_clock_says() {
        let started_at = "2999-01-01T00:00:00.000Z";
        let ahead = SandboxJob {
            started_at: started_at.into(),
            ..job().get()
        };
        let kept = Job::kept(ahead.clone()).get();
        assert_eq!(kept.ended_at.as_deref(), Some(started_at));

        let running = Job::new(ahead, false);
        running.end(0, false);
        assert_eq!(running.get().ended_at.as_deref(), Some(started_at));
    }

    #[tokio::test]
    async fn an_answer_read_while_its_write_is_sent_finds_the_write_waiting() {
        let job = job();
        let answering = Arc::clone(&job);
        let send = move |seq| {
            // Answered on another thread before the send returns, as a large write can be.
            let (said, heard) = mpsc::channel();
            std::thread::spawn(move || {
                let written = Written {
                    bytes: 2,
                    taken: Taken::Whole,
                };
                answering.written(seq, written);
                let _ = said.send(());
            });
            heard
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| Error::JobEnded("the answer waited on the send"))
        };
        let written = job.write_stdin(false, send).await.unwrap();
        assert_eq!(written.map(|w| w.taken), Some(Taken::Whole));
    }

    #[tokio::test]
    async fn a_write_not_sent_reopens_its_stdin_only_if_nothing_closed_it_meanwhile() {
        let cases = [
            ("nothing", (|_| {}) as fn(&Job), true),
            ("its job ends", |job| job.end(0, false), false),
            (
                "its stdin goes",
                |job| {
                    let mut stdin = job.stdin.lock().unwrap();
                    (stdin.open, stdin.gone) = (false, true);
                },
                false,
            ),
        ];
        for (meanwhile, happens, open) in cases {
            let job = job();
            let during = Arc::clone(&job);
            let send = move |_| {
                happens(&during);
                Err(Error::JobEnded("not sent"))
            };
            assert!(job.write_stdin(true, send).await.is_err(), "{meanwhile}");
            let stdin = job.stdin.lock().unwrap();
            assert_eq!(
                (stdin.open, stdin.waiting.is_empty()),
                (open, true),
                "{meanwhile}"
            );
        }
    }
}
