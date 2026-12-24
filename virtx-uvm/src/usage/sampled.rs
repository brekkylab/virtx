//! What a server watches of its machines' usage: how long each sample is of, and where it goes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Semaphore, mpsc};

use super::Sample;

/// How often a machine reads the time its vCPUs ran and waited and the memory it holds: the
/// second the busiest is told by, the same for every server, so that a sample's peak means one
/// thing.
pub const TICK: Duration = Duration::from_secs(1);

/// What a sandbox's machine measured, with the sandbox and the root it was made under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measured {
    /// The sandbox's id.
    pub sandbox: String,
    /// The root it was made under, which tells one server's sandboxes from another's.
    pub root: PathBuf,
    /// What it measured.
    pub sample: Sample,
}

/// What a server hears of its sandboxes' machines' usage, from [`watch`]: each [`Measured`] in
/// the order each machine measured it, as many waiting as it was told to keep.
#[derive(Debug)]
pub struct Watch {
    measured: mpsc::Receiver<Measured>,
    dropped: Arc<AtomicU64>,
}

impl Watch {
    /// The next measured, once there is one; `None` once what waits is taken after [`watch`] is
    /// called again, which hears the rest.
    pub async fn recv(&mut self) -> Option<Measured> {
        self.measured.recv().await
    }

    /// The next measured, if one waits.
    pub fn try_recv(&mut self) -> Option<Measured> {
        self.measured.try_recv().ok()
    }

    /// How many were let go of, as many waiting as it keeps already.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Sample {
    /// The vCPUs busy over the window, on average: `1.5` where one ran all of it and another
    /// half.
    pub fn vcpus_busy(&self) -> f64 {
        self.cpu_ns as f64 / (self.window_ms.max(1) as f64 * 1e6)
    }

    /// The vCPUs busy in the busiest second of the window: at times slightly more than there are,
    /// since the clock and the vCPUs' times are not read at one instant.
    pub fn vcpus_busy_peak(&self) -> f64 {
        self.cpu_peak_ns as f64 / 1e9
    }

    /// The vCPUs ready to run over the window but waiting for a host CPU, on average: `0.5` where
    /// one waited half of it. `None` where it was not counted ([`Sample::cpu_waited_ns`]).
    pub fn vcpus_waiting(&self) -> Option<f64> {
        (self.cpu_waited_ns).map(|ns| ns as f64 / (self.window_ms.max(1) as f64 * 1e6))
    }
}

/// How long each sample is of, and where it goes.
struct Watched {
    window: Duration,
    measured: mpsc::Sender<Measured>,
    dropped: Arc<AtomicU64>,
}

static WATCHED: RwLock<Option<Watched>> = RwLock::new(None);

/// Have this server's sandboxes' machines measure their usage, each [`Sample`] of `every` -- in
/// whole [`TICK`]s, one at the least -- and hear them on the [`Watch`] this gives, up to `kept`
/// waiting, one at the least and at most as many as a channel holds, and those past it let go
/// of. A machine booted after this measures
/// itself; one already up does not, until it boots again. Called again, it is the last that
/// hears, and how long. The watch dropped, its machines go on measuring themselves, each
/// sandbox's last for [`Sandbox::usage`](crate::Sandbox::usage).
pub fn watch(every: Duration, kept: usize) -> Watch {
    let (measured, hears) = mpsc::channel(kept.clamp(1, Semaphore::MAX_PERMITS));
    let dropped = Arc::default();
    *WATCHED.write().unwrap() = Some(Watched {
        window: window_of(every),
        measured,
        dropped: Arc::clone(&dropped),
    });
    Watch {
        measured: hears,
        dropped,
    }
}

/// `every` in whole ticks, one at the least.
fn window_of(every: Duration) -> Duration {
    let ticks = every.as_nanos() / TICK.as_nanos();
    TICK * u32::try_from(ticks).unwrap_or(u32::MAX).max(1)
}

/// The window a sandbox's machine booting now is to measure itself over; `None` for none.
pub(crate) fn wanted() -> Option<Duration> {
    WATCHED
        .read()
        .unwrap()
        .as_ref()
        .map(|watched| watched.window)
}

/// Sandbox `sandbox`, under `root`, measured `sample`: to the watch, without waiting on it.
pub(crate) fn sampled(sandbox: &str, root: &Path, sample: Sample) {
    if let Some(watched) = WATCHED.read().unwrap().as_ref() {
        let measured = Measured {
            sandbox: sandbox.to_owned(),
            root: root.to_owned(),
            sample,
        };
        if let Err(TrySendError::Full(_)) = watched.measured.try_send(measured) {
            watched.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watch has its machines measure over whole ticks, one at the least, and hears each
    /// sample in order, as many waiting as it keeps, counting those let go of past it; watched
    /// again, the last hears, and the first no more. A sample tells the vCPUs busy, on average
    /// and in its busiest second, and those waiting for a CPU, where the host counted it.
    #[test]
    fn a_watch_hears_each_sample_as_far_as_it_keeps_and_counts_the_rest() {
        let sample = |at_ms| Sample {
            at_ms,
            window_ms: 10_000,
            cpu_ns: 15_000_000_000,
            cpu_peak_ns: 2_000_000_000,
            cpu_waited_ns: Some(5_000_000_000),
            memory: 0,
            memory_peak: 0,
            guest: None,
        };
        let root = Path::new("/home");
        let mut first = watch(Duration::from_millis(10_700), 2);
        assert_eq!(wanted(), Some(Duration::from_secs(10)));
        for at_ms in 1..=3 {
            sampled("sandbox", root, sample(at_ms));
        }
        let heard = first.try_recv().unwrap();
        assert_eq!(
            heard,
            Measured {
                sandbox: "sandbox".into(),
                root: root.into(),
                sample: sample(1),
            }
        );
        assert_eq!(first.try_recv().map(|m| m.sample.at_ms), Some(2));
        assert_eq!(first.try_recv(), None);
        assert_eq!(first.dropped(), 1);
        assert_eq!(
            (heard.sample.vcpus_busy(), heard.sample.vcpus_busy_peak()),
            (1.5, 2.0)
        );
        assert_eq!(heard.sample.vcpus_waiting(), Some(0.5));
        let uncounted = Sample {
            cpu_waited_ns: None,
            ..sample(0)
        };
        assert_eq!(uncounted.vcpus_waiting(), None);

        let mut second = watch(Duration::ZERO, 0);
        assert_eq!(wanted(), Some(TICK));
        sampled("sandbox", root, sample(4));
        assert_eq!(first.try_recv(), None, "the first hears no more");
        assert_eq!(second.try_recv().map(|m| m.sample.at_ms), Some(4));
    }
}
