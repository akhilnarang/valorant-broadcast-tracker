//! The cancellation flag shared by the signal watcher and the stream loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Set by the signal watcher (SIGINT/SIGTERM), which then unparks the frame thread.
pub type CancellationFlag = Arc<AtomicBool>;

/// Whether cancellation was requested.
pub fn cancelled(flag: &AtomicBool) -> bool {
    flag.load(Ordering::SeqCst)
}

/// Sleeps up to `duration`, returning `true` when cancellation was noticed first. Setting
/// the flag does not end the sleep by itself: whoever sets it also unparks this thread.
pub(crate) fn sleep_cancelled(flag: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while !cancelled(flag) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::park_timeout(left);
    }
    true
}
