//! Explicit foreground interruption, shared by transport and host workers.
//!
//! CLI entry points install this once inside their Tokio runtime and retain the
//! guard until their owned work has drained. Library callers opt in explicitly.
//! The signal remains set for this process; it never resumes work or proves that
//! a remote operation stopped.
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

static SIGNAL: AtomicU8 = AtomicU8::new(0);
static CRITICAL_CLEANUP_DEPTH: AtomicUsize = AtomicUsize::new(0);
const CRITICAL_CLEANUP_MAX_WAIT: Duration = Duration::from_secs(15);

pub struct Guard(tokio::task::JoinHandle<()>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// RAII guard marking an active critical teardown section (e.g. stopping a
/// billable remote Colab VM or persisting final state). While at least one
/// guard is held, a second `SIGINT`/`SIGTERM` waits up to 15 seconds for
/// cleanup to finish instead of calling `std::process::exit(130)` mid-teardown.
pub struct CriticalCleanupGuard(());

impl Drop for CriticalCleanupGuard {
    fn drop(&mut self) {
        CRITICAL_CLEANUP_DEPTH.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Enter a critical cleanup section protected by the 15-second signal latch.
pub fn enter_critical_cleanup() -> CriticalCleanupGuard {
    CRITICAL_CLEANUP_DEPTH.fetch_add(1, Ordering::AcqRel);
    CriticalCleanupGuard(())
}

async fn wait_for_critical_cleanup() {
    if CRITICAL_CLEANUP_DEPTH.load(Ordering::Acquire) == 0 {
        return;
    }
    let deadline = tokio::time::Instant::now() + CRITICAL_CLEANUP_MAX_WAIT;
    while CRITICAL_CLEANUP_DEPTH.load(Ordering::Acquire) > 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Register before starting foreground work. Actual cancellation and durable
/// settlement happen in the owning coordinator, never in a signal handler.
pub fn install() -> std::io::Result<Guard> {
    #[cfg(unix)]
    let task = {
        use tokio::signal::unix::{signal, SignalKind};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::spawn(async move {
            let first = tokio::select! {
                Some(()) = interrupt.recv() => 1_u8,
                Some(()) = terminate.recv() => 2_u8,
                else => return,
            };
            SIGNAL.store(first, Ordering::Release);
            // A second signal escalates so a wedged child or blocking syscall
            // never traps the operator, while giving active critical cleanup
            // up to 15s to finish tearing down billable remote resources.
            let second = tokio::select! {
                Some(()) = interrupt.recv() => 130_i32,
                Some(()) = terminate.recv() => 143_i32,
                else => return,
            };
            wait_for_critical_cleanup().await;
            std::process::exit(second);
        })
    };
    #[cfg(not(unix))]
    let task = tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            SIGNAL.store(1, Ordering::Release);
            if tokio::signal::ctrl_c().await.is_ok() {
                wait_for_critical_cleanup().await;
                std::process::exit(130);
            }
        }
    });
    Ok(Guard(task))
}

pub fn signal() -> Option<&'static str> {
    match SIGNAL.load(Ordering::Acquire) {
        1 => Some("SIGINT"),
        2 => Some("SIGTERM"),
        _ => None,
    }
}

pub fn exit_code() -> Option<i32> {
    match SIGNAL.load(Ordering::Acquire) {
        1 => Some(130),
        2 => Some(143),
        _ => None,
    }
}
