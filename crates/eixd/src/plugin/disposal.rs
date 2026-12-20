//! Inverses a plugin acquired, run once in LIFO order when it stops.
//!
//! Every resource the host hands a plugin is an effect: a registered job, a
//! subscription, a registry entry. Tracking the inverse at the point of
//! acquisition — instead of reconstructing a teardown list somewhere else —
//! is what makes stopping a plugin a guarantee rather than a checklist. This
//! is `ctx.effect` / `dispose` from the composability model, host side, with
//! the in-process closure replaced by the id the host minted for the resource.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// The future an undo returns. Boxed so undos of different shapes share a list.
type UndoFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
/// One reversible acquisition.
type Undo = Box<dyn FnOnce() -> UndoFuture + Send>;

/// Per-plugin accumulator of inverses.
///
/// Undos run newest-first: a job registered after a subscription is cancelled
/// before it, so audio close over later state first. Running the list twice is
/// a no-op, because a second run would apply an inverse at a state no
/// acquisition produced.
#[derive(Default)]
pub(super) struct Disposal {
    undos: Mutex<Vec<Undo>>,
    disposed: AtomicBool,
}

impl Disposal {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Record how to undo one acquisition. Ignored once the plugin is already
    /// disposed: the resource is about to be torn down anyway, and holding an
    /// undo nobody will run would only leak the closure.
    pub(super) fn push(&self, undo: impl FnOnce() -> UndoFuture + Send + 'static) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let Ok(mut undos) = self.undos.lock() else {
            return;
        };
        undos.push(Box::new(undo));
    }

    /// Run every recorded inverse, newest first. Idempotent and safe to call
    /// from a crash path and a graceful stop for the same plugin.
    pub(super) async fn run(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let undos = {
            let Ok(mut undos) = self.undos.lock() else {
                return;
            };
            std::mem::take(&mut *undos)
        };
        for undo in undos.into_iter().rev() {
            undo().await;
        }
    }

    /// Number of inverses still pending. Test-only: the count proves an
    /// acquisition was tracked, not just performed.
    #[cfg(test)]
    pub(super) fn pending(&self) -> usize {
        self.undos.lock().map(|undos| undos.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn record(disposal: &Disposal, log: &Arc<Mutex<Vec<&'static str>>>, label: &'static str) {
        let log = Arc::clone(log);
        disposal.push(move || {
            Box::pin(async move {
                log.lock().unwrap().push(label);
            })
        });
    }

    #[tokio::test]
    async fn inverses_run_newest_first() {
        let disposal = Disposal::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        record(&disposal, &log, "first");
        record(&disposal, &log, "second");
        record(&disposal, &log, "third");
        assert_eq!(disposal.pending(), 3);

        disposal.run().await;
        assert_eq!(*log.lock().unwrap(), vec!["third", "second", "first"]);
        assert_eq!(disposal.pending(), 0);
    }

    #[tokio::test]
    async fn running_twice_does_not_replay_inverses() {
        let disposal = Disposal::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        record(&disposal, &log, "only");
        disposal.run().await;
        disposal.run().await;
        // A second run would apply the inverse at a state no acquisition
        // produced, which is exactly what the model forbids.
        assert_eq!(*log.lock().unwrap(), vec!["only"]);
    }

    #[tokio::test]
    async fn acquisitions_after_disposal_are_not_tracked() {
        let disposal = Disposal::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        disposal.run().await;
        record(&disposal, &log, "late");
        assert_eq!(disposal.pending(), 0);
        disposal.run().await;
        assert!(log.lock().unwrap().is_empty());
    }
}
