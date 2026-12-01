//! A request that answers once, polled by C as a Rust future is.

use std::{
    ffi::c_int,
    future::Future,
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
};

use tokio::{runtime::Handle, sync::oneshot, task};

use super::{
    VIRTX_OK, VIRTX_PENDING,
    bytes::{VirtxBytes, failure, write},
    waker::{VirtxWaker, Waker, block_on},
};
use crate::Error;

/// A request that answers once: polled until it answers, then freed.
pub struct VirtxFuture {
    state: Arc<Mutex<State>>,
    cancel: Cancel,
}

/// What freeing an unanswered future does to what answers it.
enum Cancel {
    /// Abort the task.
    Abort(task::AbortHandle),
    /// Signal the thread, which stops at its next await.
    Signal(oneshot::Sender<()>),
    /// Detach from it: it runs to its end.
    Detach,
}

enum State {
    /// Running, with the waker of the last poll.
    Pending(Option<Waker>),
    /// Answered, not yet polled.
    Ready(c_int, Vec<u8>),
    /// Answered and polled, or freed.
    Taken,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answers a future: by `finish`, or with an error when dropped first (its task cancelled by
/// the client's release, or panicked).
struct Completion(Arc<Mutex<State>>);

impl Completion {
    fn finish(&self, (status, output): (c_int, Vec<u8>)) {
        let waker = {
            let state = &mut *lock(&self.0);
            match mem::replace(state, State::Taken) {
                State::Pending(waker) => {
                    *state = State::Ready(status, output);
                    waker
                }
                done => {
                    *state = done;
                    None
                }
            }
        };
        // Outside the lock, so a `wake` that polls at once finds the answer.
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        self.finish(failure(Error::Transport(
            "the call ended before it answered".into(),
        )));
    }
}

/// Run `future`, which answers a status and the bytes to write with it, on `runtime`, tracked
/// in `tasks`, and hand C the future.
pub(crate) fn start(
    runtime: &Handle,
    tasks: &Mutex<task::JoinSet<()>>,
    future: impl Future<Output = (c_int, Vec<u8>)> + Send + 'static,
) -> *mut VirtxFuture {
    let state = Arc::new(Mutex::new(State::Pending(None)));
    let completion = Completion(Arc::clone(&state));
    let mut tasks = tasks.lock().unwrap_or_else(PoisonError::into_inner);
    // Finished tasks stay in the set until reaped.
    while tasks.try_join_next().is_some() {}
    let task = tasks.spawn_on(
        async move {
            completion.finish(future.await);
        },
        runtime,
    );
    Box::into_raw(Box::new(VirtxFuture {
        state,
        cancel: Cancel::Abort(task),
    }))
}

/// Run `future` to its end on a thread of its own, with a runtime of its own, and hand C the
/// future: for what runs before any client's runtime exists.
pub(crate) fn start_on_thread(
    future: impl Future<Output = (c_int, Vec<u8>)> + Send + 'static,
) -> *mut VirtxFuture {
    let (cancel, cancelled) = oneshot::channel();
    answered_by(Cancel::Signal(cancel), move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match runtime {
            Ok(runtime) => runtime.block_on(async move {
                tokio::select! {
                    answer = future => Some(answer),
                    _ = cancelled => None,
                }
            }),
            Err(e) => Some(failure(Error::Client(format!("starting a runtime: {e}")))),
        }
    })
}

/// Hand C a future that `answer`, run on a thread of its own, answers; or that is dropped
/// unanswered, when `answer` gives `None`.
fn answered_by(
    cancel: Cancel,
    answer: impl FnOnce() -> Option<(c_int, Vec<u8>)> + Send + 'static,
) -> *mut VirtxFuture {
    let state = Arc::new(Mutex::new(State::Pending(None)));
    let completion = Completion(Arc::clone(&state));
    thread::spawn(move || {
        if let Some(answer) = answer() {
            completion.finish(answer);
        }
    });
    Box::into_raw(Box::new(VirtxFuture { state, cancel }))
}

/// Hand C a future that `run`, on a thread of its own, answers `VIRTX_OK` once it returns.
/// Freeing the future does not stop it.
pub(super) fn done_by(run: impl FnOnce() + Send + 'static) -> *mut VirtxFuture {
    answered_by(Cancel::Detach, move || {
        run();
        Some((VIRTX_OK, b"null".to_vec()))
    })
}

/// Hand C a future answered `VIRTX_OK` already.
pub(crate) fn done() -> *mut VirtxFuture {
    Box::into_raw(Box::new(VirtxFuture {
        state: Arc::new(Mutex::new(State::Ready(VIRTX_OK, b"null".to_vec()))),
        cancel: Cancel::Detach,
    }))
}

/// Take `future`'s answer: `VIRTX_OK` or `VIRTX_ERROR`, with the output or the error written
/// to `out`, or `VIRTX_PENDING`, keeping `waker` (and releasing the one kept before) to wake
/// once there is one. A future answers once; polled again, it fails.
///
/// # Safety
///
/// `future` is one a request returned, not yet freed, and polled by one thread at a time.
/// `waker` is as `VirtxWaker` says. `out` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_future_poll(
    future: *mut VirtxFuture,
    waker: VirtxWaker,
    out: *mut VirtxBytes,
) -> c_int {
    unsafe { poll_with(future, Waker::new(waker), out) }
}

/// As [`virtx_future_poll`], with a [`Waker`] of either kind.
unsafe fn poll_with(future: *mut VirtxFuture, waker: Waker, out: *mut VirtxBytes) -> c_int {
    let mut state = lock(&unsafe { &*future }.state);
    let (status, output) = match mem::replace(&mut *state, State::Taken) {
        State::Pending(kept) => {
            *state = State::Pending(Some(waker));
            drop(state);
            drop(kept);
            return VIRTX_PENDING;
        }
        State::Ready(status, output) => (status, output),
        State::Taken => failure(Error::Client("the call already answered".into())),
    };
    drop(state);
    drop(waker);
    unsafe { write(out, output) };
    status
}

/// Block until `future` answers, and take its answer as `virtx_future_poll` does.
///
/// # Safety
///
/// As `virtx_future_poll`. Not called from a `wake`, which would park the blocking-pool thread
/// that wake runs on until the wait is answered.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_future_wait(
    future: *mut VirtxFuture,
    out: *mut VirtxBytes,
) -> c_int {
    block_on(|waker| unsafe { poll_with(future, waker, out) })
}

/// Free `future`, cancelling it if it has not answered, and release its waker without waking
/// it. A `wake` already under way may still finish after this returns. Null does nothing.
///
/// # Safety
///
/// `future` is null, or one a request returned, not yet freed; it is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn virtx_future_free(future: *mut VirtxFuture) {
    if future.is_null() {
        return;
    }
    let VirtxFuture { state, cancel } = *unsafe { Box::from_raw(future) };
    let kept = mem::replace(&mut *lock(&state), State::Taken);
    drop(kept);
    match cancel {
        Cancel::Abort(task) => task.abort(),
        Cancel::Signal(stop) => {
            let _ = stop.send(());
        }
        Cancel::Detach => {}
    }
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use serde_json::Value;
    use tokio::{runtime::Runtime, sync::oneshot, task::JoinSet};

    use super::{
        super::{
            VIRTX_ERROR,
            bytes::encode,
            waker::testing::{Counts, empty, taken, waker},
        },
        *,
    };

    fn poll(future: *mut VirtxFuture, counts: &Arc<Counts>) -> (c_int, Option<Value>) {
        let mut out = empty();
        let status = unsafe { virtx_future_poll(future, waker(counts), &mut out) };
        (status, unsafe { taken(out) })
    }

    /// A future that answers what `send` is given.
    fn pending(
        runtime: &Runtime,
        tasks: &Mutex<JoinSet<()>>,
    ) -> (*mut VirtxFuture, oneshot::Sender<u32>) {
        let (send, receive) = oneshot::channel();
        let future = start(runtime.handle(), tasks, async move {
            encode(receive.await.map_err(|e| Error::Transport(e.to_string())))
        });
        (future, send)
    }

    #[test]
    fn a_future_wakes_its_last_waker_once_and_answers_once() {
        let runtime = Runtime::new().unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (future, send) = pending(&runtime, &tasks);
        let (first, last, after): (Arc<Counts>, Arc<Counts>, Arc<Counts>) = Default::default();

        assert_eq!(poll(future, &first), (VIRTX_PENDING, None));
        assert_eq!(poll(future, &last), (VIRTX_PENDING, None));
        assert_eq!(first.get(), (0, 1), "replaced, so released unwoken");

        send.send(7).unwrap();
        last.await_counts((1, 1));

        assert_eq!(poll(future, &after), (0, Some(Value::from(7))));
        assert_eq!(poll(future, &after).0, VIRTX_ERROR);
        assert_eq!(after.get(), (0, 2), "a ready poll keeps no waker");

        unsafe { virtx_future_free(future) };
    }

    /// What a binding's `wake` blocks on until its own thread runs it, as koffi's waits for
    /// Node's event loop: entered once called, and returning once opened.
    #[derive(Default)]
    struct Gate {
        entered: std::sync::atomic::AtomicBool,
        open: Mutex<bool>,
        opened: std::sync::Condvar,
    }

    impl Gate {
        fn waker(gate: &Arc<Gate>) -> VirtxWaker {
            unsafe extern "C" fn wake(data: *mut std::ffi::c_void) {
                let gate = unsafe { &*data.cast::<Gate>() };
                gate.entered
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let open = gate.open.lock().unwrap();
                let _ = gate
                    .opened
                    .wait_timeout_while(open, Duration::from_secs(120), |open| !*open);
            }
            unsafe extern "C" fn release(data: *mut std::ffi::c_void) {
                drop(unsafe { Arc::from_raw(data.cast::<Gate>()) });
            }
            VirtxWaker {
                data: Arc::into_raw(Arc::clone(gate)).cast_mut().cast(),
                wake,
                release: Some(release),
            }
        }

        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }
    }

    /// Until `done`, which a thread other than the test's makes so.
    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_wake_that_blocks_holds_up_no_other_request() {
        // One thread to run every request: a wake that blocked it would hold up the rest.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (first, answer_first) = pending(&runtime, &tasks);
        let (second, answer_second) = pending(&runtime, &tasks);
        let gate = Arc::new(Gate::default());
        let counts = Arc::default();

        let mut out = empty();
        let status = unsafe { virtx_future_poll(first, Gate::waker(&gate), &mut out) };
        assert_eq!(status, VIRTX_PENDING);
        assert_eq!(poll(second, &counts), (VIRTX_PENDING, None));
        answer_first.send(1).unwrap();
        until("the first's wake is never called", || {
            gate.entered.load(std::sync::atomic::Ordering::SeqCst)
        });

        answer_second.send(2).unwrap();
        let mut answered = None;
        until(
            "the second never answers while the first's wake blocks",
            || {
                let (status, value) = poll(second, &counts);
                answered = value;
                status != VIRTX_PENDING
            },
        );
        assert_eq!(answered, Some(Value::from(2)));

        gate.open();
        unsafe { virtx_future_free(first) };
        unsafe { virtx_future_free(second) };
    }

    #[test]
    fn a_wait_is_woken_while_a_wake_waits_for_the_waiting_thread() {
        let runtime = Runtime::new().unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (other, answer_other) = pending(&runtime, &tasks);
        let (waited, answer_waited) = pending(&runtime, &tasks);
        // `other`'s wake waits for this thread, as koffi's waits for Node's event loop while it
        // is in `virtx_future_wait`; opened later, it lets a test that fails end.
        let gate = Arc::new(Gate::default());
        let mut out = empty();
        let status = unsafe { virtx_future_poll(other, Gate::waker(&gate), &mut out) };
        assert_eq!(status, VIRTX_PENDING);
        answer_other.send(1).unwrap();
        until("the other's wake is never called", || {
            gate.entered.load(std::sync::atomic::Ordering::SeqCst)
        });

        let (returned, has_returned) = std::sync::mpsc::channel::<()>();
        let opener = thread::spawn({
            let gate = Arc::clone(&gate);
            move || {
                thread::sleep(Duration::from_millis(100));
                answer_waited.send(2).unwrap();
                let _ = has_returned.recv_timeout(Duration::from_secs(5));
                gate.open();
            }
        });
        let started = std::time::Instant::now();
        let status = unsafe { virtx_future_wait(waited, &mut out) };
        let waited_for = started.elapsed();
        let _ = returned.send(());
        assert_eq!(
            (status, unsafe { taken(out) }),
            (VIRTX_OK, Some(Value::from(2)))
        );
        assert!(
            waited_for < Duration::from_secs(5),
            "woken only once the other's wake returned, after {waited_for:?}"
        );

        opener.join().unwrap();
        unsafe { virtx_future_free(other) };
        unsafe { virtx_future_free(waited) };
    }

    /// A process forked off once this one has woken a waker is woken all the same, on a runtime
    /// of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_forked_off_after_a_wake_is_woken() {
        let runtime = Runtime::new().unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (future, send) = pending(&runtime, &tasks);
        let counts: Arc<Counts> = Default::default();
        assert_eq!(poll(future, &counts).0, VIRTX_PENDING);
        send.send(1).unwrap();
        counts.await_counts((1, 1));
        unsafe { virtx_future_free(future) };

        // SAFETY: the child leaves with `_exit`, and `alarm` ends it should it hang.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork");
        if child == 0 {
            unsafe { libc::alarm(30) };
            let woken = std::panic::catch_unwind(|| {
                let runtime = Runtime::new().unwrap();
                let tasks = Mutex::new(JoinSet::new());
                let (future, send) = pending(&runtime, &tasks);
                let counts: Arc<Counts> = Default::default();
                let _ = poll(future, &counts);
                send.send(2).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while counts.get().0 == 0 && std::time::Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                counts.get().0 == 1
            });
            unsafe { libc::_exit(if matches!(woken, Ok(true)) { 0 } else { 1 }) };
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "the forked child's waker was not woken: status {status}"
        );
    }

    /// A wake that blocks until its binding's thread runs it, as koffi's waits for Node's event
    /// loop, holds up no other future's wake.
    #[test]
    fn a_wake_that_blocks_holds_up_no_other_wake() {
        let runtime = Runtime::new().unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (blocked, answer_blocked) = pending(&runtime, &tasks);
        let (other, answer_other) = pending(&runtime, &tasks);
        let gate = Arc::new(Gate::default());
        let mut out = empty();
        let status = unsafe { virtx_future_poll(blocked, Gate::waker(&gate), &mut out) };
        assert_eq!(status, VIRTX_PENDING);
        answer_blocked.send(1).unwrap();
        until("the blocked future's wake is never called", || {
            gate.entered.load(std::sync::atomic::Ordering::SeqCst)
        });

        let counts: Arc<Counts> = Default::default();
        assert_eq!(poll(other, &counts).0, VIRTX_PENDING);
        answer_other.send(2).unwrap();
        // Woken while the first wake still blocks; opened after, so a failing run ends.
        counts.await_counts((1, 1));
        gate.open();
        unsafe { virtx_future_free(blocked) };
        unsafe { virtx_future_free(other) };
    }

    #[test]
    fn a_freed_future_releases_its_waker_unwoken() {
        let runtime = Runtime::new().unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (future, send) = pending(&runtime, &tasks);
        let counts = Arc::default();

        assert_eq!(poll(future, &counts), (VIRTX_PENDING, None));
        unsafe { virtx_future_free(future) };
        let _ = send.send(7);
        runtime.block_on(tasks.into_inner().unwrap().shutdown());
        assert_eq!(counts.get(), (0, 1));
    }

    #[test]
    fn a_future_cancelled_with_its_client_answers_with_an_error() {
        let runtime = Runtime::new().unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (future, _send) = pending(&runtime, &tasks);
        let counts = Arc::default();

        assert_eq!(poll(future, &counts), (VIRTX_PENDING, None));
        runtime.block_on(tasks.lock().unwrap().shutdown());
        counts.await_counts((1, 1));
        assert_eq!(poll(future, &counts).0, VIRTX_ERROR);

        unsafe { virtx_future_free(future) };
    }

    #[test]
    fn waiting_blocks_until_the_future_answers() {
        let runtime = Runtime::new().unwrap();
        let tasks = Mutex::new(JoinSet::new());
        let (future, send) = pending(&runtime, &tasks);

        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            send.send(7).unwrap();
        });
        let mut out = empty();
        let status = unsafe { virtx_future_wait(future, &mut out) };
        assert_eq!((status, unsafe { taken(out) }), (0, Some(Value::from(7))));

        sender.join().unwrap();
        unsafe { virtx_future_free(future) };
    }
}
