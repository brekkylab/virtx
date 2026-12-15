//! Where a server's machines' samples go, and how long each is of.

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use super::Sample;

/// How often a machine reads the time its vCPUs ran and the memory it holds: the second the
/// busiest is told by, the same for every server, so that a sample's peak means one thing.
pub const TICK: Duration = Duration::from_secs(1);

/// Where what machines measure goes, with the sandbox's id and root.
type Sampled = Arc<dyn Fn(&str, &Path, Sample) + Send + Sync>;

/// How long each sample is of, and where it goes.
static SAMPLED: RwLock<Option<(Duration, Sampled)>> = RwLock::new(None);

/// Where this server's sandboxes' machines' [`Sample`]s go, each of `every` -- in whole
/// [`TICK`]s, one at the least: `sampled` with the sandbox's id and root, in the order each
/// machine measured them, from a thread of the sandbox's own, which it is not to hold. A machine
/// booted after this measures itself; one already up does not, until it boots again. Said again,
/// the last is where they go, and how long.
pub fn set_sampled(every: Duration, sampled: impl Fn(&str, &Path, Sample) + Send + Sync + 'static) {
    *SAMPLED.write().unwrap() = Some((window_of(every), Arc::new(sampled)));
}

/// `every` in whole ticks, one at the least.
fn window_of(every: Duration) -> Duration {
    let ticks = every.as_nanos() / TICK.as_nanos();
    TICK * u32::try_from(ticks).unwrap_or(u32::MAX).max(1)
}

/// The window a sandbox's machine booting now is to measure itself over; `None` for none.
pub(crate) fn wanted() -> Option<Duration> {
    SAMPLED.read().unwrap().as_ref().map(|(window, _)| *window)
}

/// Sandbox `sandbox`, under `root`, measured `sample`.
pub(crate) fn sampled(sandbox: &str, root: &Path, sample: Sample) {
    let sampled = SAMPLED
        .read()
        .unwrap()
        .as_ref()
        .map(|(_, to)| Arc::clone(to));
    if let Some(sampled) = sampled {
        sampled(sandbox, root, sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window is whole ticks long, one at the least.
    #[test]
    fn a_window_is_whole_ticks_long() {
        assert_eq!(
            window_of(Duration::from_millis(10_700)),
            Duration::from_secs(10)
        );
        assert_eq!(window_of(Duration::ZERO), TICK);
    }
}
