//! The waker C hands a poll, which a future or a stream wakes once it has something to take.

use std::{
    ffi::c_void,
    sync::{Mutex, PoisonError, mpsc},
    thread::{self, Thread},
};

use super::VIRTX_PENDING;

/// What a pending future or stream wakes once it has something to take.
///
/// Every waker handed to a poll is the library's from then on: it calls `wake` at most once,
/// from any thread, and then `release`, unless null, exactly once. `data` stays valid until
/// `release`. `wake` only schedules a poll: it must not call into this library.
#[repr(C)]
pub struct VirtxWaker {
    pub data: *mut c_void,
    pub wake: unsafe extern "C" fn(data: *mut c_void),
    pub release: Option<unsafe extern "C" fn(data: *mut c_void)>,
}

/// A `VirtxWaker`, released when dropped, or the thread [`block_on`] parks.
pub(super) enum Waker {
    C(VirtxWaker),
    Parked(Thread),
}

// `data` is C's to make usable from any thread, as `VirtxWaker` requires.
unsafe impl Send for Waker {}

impl Waker {
    pub(super) fn new(waker: VirtxWaker) -> Waker {
        Waker::C(waker)
    }

    /// Wakes it, and then releases it, on the library's one waking thread: a binding's `wake`
    /// may block until its own thread runs it (koffi waits for Node's event loop, ctypes for
    /// Python's lock), which on a runtime's thread would hold up every request that thread
    /// drives. Without that thread, where it is woken.
    pub(super) fn wake(self) {
        if let Waker::Parked(thread) = &self {
            // Where it is woken: an unpark never blocks, and the parked thread may be the one a
            // wake on the waking thread waits for, as koffi's waits for Node's event loop.
            return thread.unpark();
        }
        // The waking thread, by the process that started it: a process forked off has only the
        // thread that forked, so it starts one of its own.
        static WAKING: Mutex<Option<(u32, Option<mpsc::Sender<Waker>>)>> = Mutex::new(None);
        let process = std::process::id();
        let mut waking = WAKING.lock().unwrap_or_else(PoisonError::into_inner);
        if waking
            .as_ref()
            .is_none_or(|(started_in, _)| *started_in != process)
        {
            let (sender, woken) = mpsc::channel::<Waker>();
            let started = thread::Builder::new()
                .name("virtx-wake".into())
                .spawn(move || woken.into_iter().for_each(Waker::wake_here))
                .ok()
                .map(|_| sender);
            // Not dropped: dropping the parent's sender signals a thread this process lacks.
            std::mem::forget(waking.replace((process, started)));
        }
        let sent = match &*waking {
            Some((_, Some(sender))) => sender.send(self),
            _ => Err(mpsc::SendError(self)),
        };
        drop(waking);
        if let Err(mpsc::SendError(waker)) = sent {
            waker.wake_here();
        }
    }

    fn wake_here(self) {
        match &self {
            Waker::C(waker) => unsafe { (waker.wake)(waker.data) },
            Waker::Parked(thread) => thread.unpark(),
        }
    }
}

impl Drop for Waker {
    fn drop(&mut self) {
        if let Waker::C(VirtxWaker {
            data,
            release: Some(release),
            ..
        }) = self
        {
            unsafe { release(*data) };
        }
    }
}

/// Poll with a waker that unparks this thread, parking until woken, until `poll` answers other
/// than `VIRTX_PENDING`.
pub(super) fn block_on(mut poll: impl FnMut(Waker) -> i32) -> i32 {
    loop {
        match poll(Waker::Parked(thread::current())) {
            // A wake before the park leaves its token, so the park returns at once.
            VIRTX_PENDING => thread::park(),
            status => return status,
        }
    }
}

#[cfg(test)]
pub(super) mod testing {
    //! A waker that counts its wakes and releases, for the tests of what wakes one.

    use std::{
        ffi::c_void,
        ptr, slice,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        },
        thread,
        time::{Duration, Instant},
    };

    use serde_json::Value;

    use super::VirtxWaker;
    use crate::ffi::{VirtxBytes, virtx_bytes_free};

    #[derive(Default)]
    pub struct Counts {
        wakes: AtomicUsize,
        releases: AtomicUsize,
    }

    impl Counts {
        pub fn get(&self) -> (usize, usize) {
            (self.wakes.load(SeqCst), self.releases.load(SeqCst))
        }

        /// Until `wakes` reaches `n`, which the waking thread does.
        pub fn await_wakes(&self, n: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.wakes.load(SeqCst) < n {
                assert!(Instant::now() < deadline, "never woken");
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// Until the wakes and releases are `counts`, which the waking thread makes them.
        pub fn await_counts(&self, counts: (usize, usize)) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.get() != counts {
                assert!(
                    Instant::now() < deadline,
                    "{:?}, not {counts:?}",
                    self.get()
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    pub fn waker(counts: &Arc<Counts>) -> VirtxWaker {
        unsafe extern "C" fn wake(data: *mut c_void) {
            unsafe { &*data.cast::<Counts>() }
                .wakes
                .fetch_add(1, SeqCst);
        }
        unsafe extern "C" fn release(data: *mut c_void) {
            let counts = unsafe { Arc::from_raw(data.cast::<Counts>()) };
            counts.releases.fetch_add(1, SeqCst);
        }
        VirtxWaker {
            data: Arc::into_raw(Arc::clone(counts)).cast_mut().cast(),
            wake,
            release: Some(release),
        }
    }

    /// Where the library writes nothing until it writes bytes.
    pub fn empty() -> VirtxBytes {
        VirtxBytes {
            data: ptr::null_mut(),
            len: 0,
        }
    }

    /// The JSON the library wrote to `out`, read and freed.
    pub unsafe fn taken(out: VirtxBytes) -> Option<Value> {
        if out.data.is_null() {
            return None;
        }
        let bytes = unsafe { slice::from_raw_parts(out.data, out.len) };
        let value = serde_json::from_slice(bytes).unwrap();
        unsafe { virtx_bytes_free(out) };
        Some(value)
    }
}
