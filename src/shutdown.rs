//! Unified, idempotent application shutdown coordination.
//!
//! All exit triggers (tray Quit, window close when not minimizing to tray,
//! Ctrl+Q / Cmd+Q, and OS signals) funnel through [`ShutdownCoordinator`] and
//! [`perform_shutdown`]. The coordinator itself never calls `std::process::exit`
//! so every path is unit-testable without terminating the test runner.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Hard ceiling before the exit watchdog forces process termination.
pub const WATCHDOG_DEADLINE: Duration = Duration::from_millis(1500);
/// Maximum time spent waiting for the server logout message to flush.
pub const LOGOUT_FLUSH_MAX: Duration = Duration::from_millis(150);
/// Maximum time spent waiting for the tokio runtime to shut down.
pub const RT_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Default)]
struct Inner {
    triggered: AtomicBool,
    started: AtomicBool,
    done: AtomicBool,
    lock: Mutex<bool>,
    cv: Condvar,
    notify: tokio::sync::Notify,
}

/// Thread-safe, idempotent shutdown signal shared across UI, trays, signals,
/// and async tasks.
#[derive(Clone, Default)]
pub struct ShutdownCoordinator {
    inner: Arc<Inner>,
}

impl ShutdownCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Trigger shutdown. Returns `true` only on the very first call across all
    /// threads, and wakes both synchronous (`wait_timeout`) and async (`wait`)
    /// waiters.
    pub fn trigger(&self) -> bool {
        let first = !self.inner.triggered.swap(true, Ordering::AcqRel);
        if first {
            let mut guard = self.inner.lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            drop(guard);
            self.inner.cv.notify_all();
            self.inner.notify.notify_waiters();
        }
        first
    }

    /// Claim execution of the one-shot shutdown sequence. Separate from
    /// `trigger()` so an OS signal watcher that triggers early does not prevent
    /// the unified shutdown routine from running once.
    fn claim_shutdown(&self) -> bool {
        !self.inner.started.swap(true, Ordering::AcqRel)
    }

    pub fn is_triggered(&self) -> bool {
        self.inner.triggered.load(Ordering::Acquire)
    }

    /// Wait up to `timeout` for shutdown to be triggered. Returns `true` if
    /// triggered before the timeout elapsed.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.is_triggered() {
            return true;
        }
        let guard = self.inner.lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = self
            .inner
            .cv
            .wait_timeout_while(guard, timeout, |triggered| !*triggered)
            .unwrap_or_else(|e| e.into_inner());
        *guard || self.is_triggered()
    }

    /// Asynchronously wait until shutdown is triggered.
    pub async fn wait(&self) {
        let notified = self.inner.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_triggered() {
            return;
        }
        notified.await;
    }

    pub fn mark_done(&self) {
        self.inner.done.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        self.inner.done.load(Ordering::Acquire)
    }
}

/// Handle for a cancelable shutdown deadline watchdog. Dropping the handle
/// disarms it and joins its thread promptly.
pub struct WatchdogHandle {
    cancel: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl WatchdogHandle {
    /// Spawn a watchdog thread that invokes `on_timeout` unless [`disarm`] is
    /// called (or the handle is dropped) before `deadline`.
    pub fn spawn_watchdog(deadline: Duration, on_timeout: impl FnOnce() + Send + 'static) -> Self {
        let cancel = Arc::new((Mutex::new(false), Condvar::new()));
        let cancel_bg = cancel.clone();
        let thread = thread::Builder::new()
            .name("ryme-watchdog".into())
            .spawn(move || {
                let guard = cancel_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                let (guard, _) = cancel_bg
                    .1
                    .wait_timeout_while(guard, deadline, |cancelled| !*cancelled)
                    .unwrap_or_else(|e| e.into_inner());
                if !*guard {
                    drop(guard);
                    on_timeout();
                }
            })
            .ok();
        Self { cancel, thread }
    }

    /// Cancel the watchdog so its thread exits immediately, then join it.
    pub fn disarm(&mut self) {
        {
            let mut guard = self.cancel.0.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
        }
        self.cancel.1.notify_all();
        if let Some(thread) = self.thread.take() {
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for WatchdogHandle {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// Production helper that releases the single-instance lock and exits the
/// process if graceful shutdown stalls past `deadline`.
pub fn spawn_exit_watchdog(
    deadline: Duration,
    release_lock: impl FnOnce() + Send + 'static,
) -> WatchdogHandle {
    WatchdogHandle::spawn_watchdog(deadline, move || {
        release_lock();
        std::process::exit(0);
    })
}

/// Run the idempotent shutdown sequence in strict order:
/// `logout_flush(LOGOUT_FLUSH_MAX)` -> `cleanup()` -> `release_lock()` -> `mark_done()`.
pub fn perform_shutdown(
    coord: &ShutdownCoordinator,
    logout_flush: impl FnOnce(Duration),
    cleanup: impl FnOnce(),
    release_lock: impl FnOnce(),
) {
    coord.trigger();
    if !coord.claim_shutdown() {
        return;
    }
    logout_flush(LOGOUT_FLUSH_MAX);
    cleanup();
    release_lock();
    coord.mark_done();
}

/// Install `SIGINT` and `SIGTERM` handlers on Unix using an async-signal-safe
/// `AtomicBool` polled on a lightweight wakeable watcher thread. No-op on
/// non-Unix platforms.
#[cfg(unix)]
pub fn install_signal_handler(coord: ShutdownCoordinator) {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    static SIGNAL_HIT: AtomicBool = AtomicBool::new(false);
    static INSTALLED: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_signal(_sig: i32) {
        SIGNAL_HIT.store(true, Ordering::Release);
    }

    extern "C" {
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    }

    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    unsafe {
        signal(SIGINT, handle_signal);
        signal(SIGTERM, handle_signal);
    }
    let _ = thread::Builder::new()
        .name("ryme-signals".into())
        .spawn(move || loop {
            if SIGNAL_HIT.load(Ordering::Acquire) {
                coord.trigger();
                break;
            }
            if coord.wait_timeout(Duration::from_millis(50)) {
                break;
            }
        });
}

#[cfg(not(unix))]
pub fn install_signal_handler(_coord: ShutdownCoordinator) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    #[test]
    fn trigger_is_idempotent_across_concurrent_threads() {
        let coord = ShutdownCoordinator::new();
        let winners = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let c = coord.clone();
                let w = winners.clone();
                let b = barrier.clone();
                thread::spawn(move || {
                    b.wait();
                    if c.trigger() {
                        w.fetch_add(1, Ordering::AcqRel);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(winners.load(Ordering::Acquire), 1);
        assert!(coord.is_triggered());
        assert!(!coord.trigger());
        assert!(coord.wait_timeout(Duration::from_millis(1)));
    }

    #[test]
    fn wait_timeout_returns_false_until_triggered() {
        let coord = ShutdownCoordinator::new();
        assert!(!coord.wait_timeout(Duration::from_millis(15)));
        let c = coord.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            c.trigger();
        });
        assert!(coord.wait_timeout(Duration::from_millis(250)));
        handle.join().unwrap();
    }

    #[test]
    fn async_wait_resolves_when_triggered() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let coord = ShutdownCoordinator::new();
        let c = coord.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            c.trigger();
        });
        rt.block_on(async {
            tokio::time::timeout(Duration::from_millis(250), coord.wait())
                .await
                .expect("wait should complete");
        });
        handle.join().unwrap();
    }

    #[test]
    fn watchdog_disarms_cleanly_before_deadline() {
        let fired = Arc::new(AtomicBool::new(false));
        let fired_bg = fired.clone();
        let mut wd = WatchdogHandle::spawn_watchdog(Duration::from_millis(300), move || {
            fired_bg.store(true, Ordering::Release);
        });
        let start = Instant::now();
        wd.disarm();
        assert!(start.elapsed() < Duration::from_millis(100));
        assert!(!fired.load(Ordering::Acquire));
    }

    #[test]
    fn watchdog_fires_when_not_disarmed() {
        let fired = Arc::new(AtomicBool::new(false));
        let fired_bg = fired.clone();
        let _wd = WatchdogHandle::spawn_watchdog(Duration::from_millis(25), move || {
            fired_bg.store(true, Ordering::Release);
        });
        let deadline = Instant::now() + Duration::from_millis(250);
        while !fired.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(fired.load(Ordering::Acquire));
    }

    #[test]
    fn perform_shutdown_runs_once_in_order_even_if_triggered_first() {
        let coord = ShutdownCoordinator::new();
        // Simulate signal watcher triggering before perform_shutdown runs.
        assert!(coord.trigger());
        let order = Arc::new(Mutex::new(Vec::new()));
        let runs = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let c = coord.clone();
                let order = order.clone();
                let runs = runs.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    perform_shutdown(
                        &c,
                        |max| {
                            assert_eq!(max, LOGOUT_FLUSH_MAX);
                            runs.fetch_add(1, Ordering::AcqRel);
                            order.lock().unwrap().push("logout");
                        },
                        || order.lock().unwrap().push("cleanup"),
                        || order.lock().unwrap().push("release"),
                    );
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(runs.load(Ordering::Acquire), 1);
        assert_eq!(*order.lock().unwrap(), vec!["logout", "cleanup", "release"]);
        assert!(coord.is_done());
    }
}
