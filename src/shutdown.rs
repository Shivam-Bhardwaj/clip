//! Cooperative shutdown coordination.
//!
//! Worker threads check an `AtomicBool` on their hot path (cheap, no
//! syscall, no allocation). The async runtime drives the tokio
//! `CancellationToken` for portal/zbus tasks. Calling [`Shutdown::signal`]
//! flips both atomically — there is no scenario where one is set without
//! the other, which prevents the "encoder kept running because we forgot
//! to set the bool" class of bugs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct Shutdown {
    token: CancellationToken,
    flag: Arc<AtomicBool>,
}

impl Shutdown {
    pub fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Flip both signals to "cancelled". Idempotent.
    pub fn signal(&self) {
        self.flag.store(true, Ordering::Release);
        self.token.cancel();
    }

    /// Cheap (relaxed-acquire) check for hot-path workers.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn fresh_is_not_cancelled() {
        let s = Shutdown::new();
        assert!(!s.is_cancelled());
        assert!(!s.token().is_cancelled());
    }

    #[test]
    fn signal_flips_both() {
        let s = Shutdown::new();
        s.signal();
        assert!(s.is_cancelled());
        assert!(s.token().is_cancelled());
    }

    #[test]
    fn signal_is_idempotent() {
        let s = Shutdown::new();
        s.signal();
        s.signal();
        assert!(s.is_cancelled());
    }

    #[test]
    fn worker_thread_sees_signal() {
        let s = Shutdown::new();
        let flag = s.flag();
        let handle = thread::spawn(move || {
            loop {
                if flag.load(Ordering::Acquire) {
                    return "stopped";
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        thread::sleep(Duration::from_millis(10));
        s.signal();
        assert_eq!(handle.join().unwrap(), "stopped");
    }

    #[tokio::test]
    async fn cancellation_token_resolves_on_signal() {
        let s = Shutdown::new();
        let tok = s.token();
        let s2 = s.clone();
        let waiter = tokio::spawn(async move {
            tok.cancelled().await;
            "cancelled"
        });
        // tiny delay so the waiter actually parks
        tokio::time::sleep(Duration::from_millis(5)).await;
        s2.signal();
        assert_eq!(waiter.await.unwrap(), "cancelled");
    }
}
