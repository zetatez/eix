//! Turn cancellation: one flag plus a wake signal.
//!
//! The flag is the source of truth; the `Notify` only shortens the wait. A
//! waiter re-checks the flag after registering, so a cancel that lands between
//! the check and the await is not lost.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;

#[derive(Default)]
pub struct Cancel {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        if !self.flag.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Wait until the turn is cancelled, without polling.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            // `notified()` registers a waiter only on first poll, so cancelling
            // between the check and the await would be missed by
            // `notify_waiters`. Register explicitly, then re-check.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

impl std::ops::Deref for Cancel {
    type Target = AtomicBool;

    fn deref(&self) -> &AtomicBool {
        &self.flag
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn a_waiter_wakes_as_soon_as_the_turn_is_cancelled() {
        let cancel = Cancel::new();
        let waiter = {
            let cancel = Arc::clone(&cancel);
            tokio::spawn(async move { cancel.cancelled().await })
        };
        // Let the waiter register on the notify list before cancelling.
        tokio::task::yield_now().await;
        let started = Instant::now();
        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(250), waiter)
            .await
            .expect("cancellation must wake the waiter instead of waiting for a poll")
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[tokio::test]
    async fn an_already_cancelled_turn_returns_without_waiting() {
        let cancel = Cancel::new();
        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(50), cancel.cancelled())
            .await
            .expect("a late waiter must observe the flag immediately");
    }

    #[test]
    fn repeated_cancellation_is_idempotent() {
        let cancel = Cancel::new();
        assert!(!cancel.is_cancelled());
        cancel.cancel();
        cancel.cancel();
        assert!(cancel.is_cancelled());
    }
}
