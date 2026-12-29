//! A Rust value behind the C ABI, on a tokio runtime of its own: C calls in without one, so
//! the value brings the runtime its requests run on, and cancels them when it ends. Shared by
//! reference count, since more than one holder (two native modules, say) may hold it.
//!
//! A type C holds wraps a [`Runtime`] in a struct of its own, so the header names it and keeps
//! it opaque, and passes that struct to [`share`], [`retain`] and [`release`].

use std::{
    ffi::c_int,
    future::Future,
    sync::{Arc, Mutex, PoisonError},
};

use futures_util::Stream;
use serde::Serialize;
use tokio::task::{self, JoinSet};

use super::{
    VIRTX_OK,
    bytes::{VirtxBytes, encode, failure, write},
    future::{self, VirtxFuture},
    stream::{self, VirtxStream},
};
use crate::Error;

/// `T`, the runtime its requests run on (C calls in without one), and the tasks running them,
/// which [`Runtime::close`] cancels.
pub(crate) struct Runtime<T> {
    runtime: tokio::runtime::Runtime,
    value: Arc<T>,
    tasks: Mutex<JoinSet<()>>,
}

impl<T: Send + Sync + 'static> Runtime<T> {
    /// What `make` makes, inside a runtime of its own.
    pub(crate) fn open(make: impl FnOnce() -> Result<T, Error>) -> Result<Self, Error> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| Error::Client(format!("starting a runtime: {e}")))?;
        let made = {
            let _entered = runtime.enter();
            make()
        };
        let value = match made {
            Ok(value) => value,
            Err(e) => {
                // Not dropped: dropping blocks, which a thread of the program's tokio, the
                // library linked in, refuses.
                runtime.shutdown_background();
                return Err(e);
            }
        };
        Ok(Runtime {
            runtime,
            value: Arc::new(value),
            tasks: Mutex::new(JoinSet::new()),
        })
    }

    /// The value, for what needs no runtime.
    pub(crate) fn value(&self) -> &T {
        &self.value
    }

    /// Start what `make` makes of the value, and hand C the future, answered with its output
    /// as JSON.
    pub(crate) fn future<R: Serialize, F>(&self, make: impl FnOnce(Arc<T>) -> F) -> *mut VirtxFuture
    where
        F: Future<Output = Result<R, Error>> + Send + 'static,
    {
        let future = make(Arc::clone(&self.value));
        future::start(self.runtime.handle(), &self.tasks, async move {
            encode(future.await)
        })
    }

    /// As [`future`](Self::future), answered with its output's bytes as they are, not as JSON.
    pub(crate) fn future_raw<F>(&self, make: impl FnOnce(Arc<T>) -> F) -> *mut VirtxFuture
    where
        F: Future<Output = Result<Vec<u8>, Error>> + Send + 'static,
    {
        let future = make(Arc::clone(&self.value));
        future::start(self.runtime.handle(), &self.tasks, async move {
            match future.await {
                Ok(bytes) => (VIRTX_OK, bytes),
                Err(error) => failure(error),
            }
        })
    }

    /// Run what `make` makes of the value, tracked as its requests are, so ending the value
    /// stops it first: for what runs beside a request, such as a forwarder. Stopped with the
    /// handle answered.
    pub(crate) fn spawn<F>(&self, make: impl FnOnce(Arc<T>) -> F) -> task::AbortHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let future = make(Arc::clone(&self.value));
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        // Finished tasks stay in the set until reaped.
        while tasks.try_join_next().is_some() {}
        tasks.spawn_on(future, self.runtime.handle())
    }

    /// The runtime, for what starts requests of its own on it.
    pub(crate) fn handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    /// Start what `make` makes of the value, and hand C the stream.
    pub(crate) fn stream<R: Serialize, S>(&self, make: impl FnOnce(Arc<T>) -> S) -> *mut VirtxStream
    where
        S: Stream<Item = Result<R, Error>> + Send + 'static,
    {
        stream::start(
            self.runtime.handle(),
            &self.tasks,
            make(Arc::clone(&self.value)),
        )
    }

    /// Answer every request not yet answered with `VIRTX_ERROR`, then end the value with
    /// `close`, and hand C the future that answers once it has ended. Freeing that future
    /// does not stop the ending.
    ///
    /// On a thread of its own: this is called from any thread, a runtime's among them, and
    /// the runtime stops here.
    pub(crate) fn close<F: Future<Output = ()>>(
        self,
        close: impl FnOnce(T) -> F + Send + 'static,
    ) -> *mut VirtxFuture {
        let Runtime {
            runtime,
            value,
            tasks,
        } = self;
        let mut tasks = tasks.into_inner().unwrap_or_else(PoisonError::into_inner);
        future::done_by(move || {
            runtime.block_on(async move {
                tasks.shutdown().await;
                // Every request's clone went with its task.
                if let Ok(value) = Arc::try_unwrap(value) {
                    close(value).await;
                }
            });
        })
    }
}

/// Write `opened`, held once, to `out`, or its error, as a [`Failure`](crate::Failure)'s JSON, to
/// `error`.
///
/// # Safety
///
/// `out` is writable. `error` is null or writable.
pub(crate) unsafe fn share<H>(
    opened: Result<H, Error>,
    out: *mut *mut H,
    error: *mut VirtxBytes,
) -> c_int {
    match opened {
        Ok(opened) => {
            unsafe { *out = Arc::into_raw(Arc::new(opened)).cast_mut() };
            VIRTX_OK
        }
        Err(failed) => {
            let (status, message) = failure(failed);
            unsafe { write(error, message) };
            status
        }
    }
}

/// Hold `held` once more.
///
/// # Safety
///
/// `held` is one `share` wrote, still held.
pub(crate) unsafe fn retain<H>(held: *mut H) {
    unsafe { Arc::increment_strong_count(held) };
}

/// Let go of `held`: its value if this was the last hold, for the caller to close. Null is
/// not held.
///
/// # Safety
///
/// `held` is null, or one `share` wrote, held by the caller, who does not use it again.
pub(crate) unsafe fn release<H>(held: *mut H) -> Option<H> {
    if held.is_null() {
        return None;
    }
    Arc::into_inner(unsafe { Arc::from_raw(held) })
}

#[cfg(test)]
mod tests {
    use std::{
        ptr,
        sync::atomic::{AtomicUsize, Ordering::SeqCst},
    };

    use super::{
        super::{
            VIRTX_END, VIRTX_ERROR, virtx_bytes_free, virtx_future_free, virtx_future_wait,
            virtx_stream_free, virtx_stream_wait_next,
            waker::testing::{empty, taken},
        },
        *,
    };

    struct Held(Runtime<Arc<AtomicUsize>>);

    fn shared(closes: &Arc<AtomicUsize>) -> *mut Held {
        let mut held = ptr::null_mut();
        let opened = Runtime::open(|| Ok(Arc::clone(closes))).map(Held);
        assert_eq!(
            unsafe { share(opened, &mut held, ptr::null_mut()) },
            VIRTX_OK
        );
        held
    }

    fn close(held: *mut Held) -> bool {
        match unsafe { release(held) } {
            Some(Held(runtime)) => {
                let ended = runtime.close(async |closes| {
                    closes.fetch_add(1, SeqCst);
                });
                let mut out = empty();
                assert_eq!(unsafe { virtx_future_wait(ended, &mut out) }, VIRTX_OK);
                unsafe { virtx_bytes_free(out) };
                unsafe { virtx_future_free(ended) };
                true
            }
            None => false,
        }
    }

    #[test]
    fn only_the_last_release_closes() {
        let closes = Arc::default();
        let held = shared(&closes);
        unsafe { retain(held) };

        assert!(!close(held));
        assert_eq!(closes.load(SeqCst), 0);
        assert!(close(held));
        assert_eq!(closes.load(SeqCst), 1);
        assert!(!close(ptr::null_mut()));
    }

    #[test]
    fn closing_answers_the_requests_in_flight() {
        let closes = Arc::default();
        let held = shared(&closes);
        let runtime = unsafe { &(*held).0 };
        let future = runtime.future(|value| async move {
            let _held = value;
            std::future::pending::<Result<(), Error>>().await
        });
        let stream = runtime.stream(|value| {
            async_stream::stream! {
                let _held = value;
                std::future::pending::<()>().await;
                yield Ok::<(), Error>(());
            }
        });

        assert!(close(held));
        assert_eq!(closes.load(SeqCst), 1, "each request's clone went with it");
        let mut out = empty();
        assert_eq!(unsafe { virtx_future_wait(future, &mut out) }, VIRTX_ERROR);
        assert_eq!(unsafe { taken(out) }.unwrap()["source"], "transport");
        let mut out = empty();
        assert_eq!(
            unsafe { virtx_stream_wait_next(stream, &mut out) },
            VIRTX_ERROR
        );
        assert_eq!(unsafe { taken(out) }.unwrap()["source"], "transport");
        let mut out = empty();
        assert_eq!(
            unsafe { virtx_stream_wait_next(stream, &mut out) },
            VIRTX_END
        );

        unsafe { virtx_future_free(future) };
        unsafe { virtx_stream_free(stream) };
    }
}
