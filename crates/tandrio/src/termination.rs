//! Process termination shared by the interactive, headless and ACP entry points.

use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};

pub(crate) struct TerminationSignals {
    #[cfg(unix)]
    term: Option<Signal>,
    #[cfg(unix)]
    hup: Option<Signal>,
    #[cfg(unix)]
    int: Option<Signal>,
}

impl TerminationSignals {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(unix)]
            term: signal(SignalKind::terminate()).ok(),
            #[cfg(unix)]
            hup: signal(SignalKind::hangup()).ok(),
            #[cfg(unix)]
            int: signal(SignalKind::interrupt()).ok(),
        }
    }

    #[cfg(unix)]
    async fn next_signal(&mut self) -> i32 {
        async fn wait(signal: &mut Option<Signal>) -> Option<()> {
            signal.as_mut()?.recv().await
        }

        tokio::select! {
            Some(()) = wait(&mut self.term) => libc::SIGTERM,
            Some(()) = wait(&mut self.hup) => libc::SIGHUP,
            Some(()) = wait(&mut self.int) => libc::SIGINT,
            else => std::future::pending().await,
        }
    }

    // Interactive input owns Ctrl+C on non-Unix platforms.
    pub(crate) async fn recv(&mut self) -> i32 {
        #[cfg(unix)]
        {
            128 + self.next_signal().await
        }
        #[cfg(not(unix))]
        {
            std::future::pending().await
        }
    }
}

/// The first signal requests cleanup. A second signal forces process exit.
pub(crate) fn watch_shutdown(shutdown: CancellationToken) -> AbortOnDropHandle<()> {
    // Install the handlers before the caller starts serving requests. The
    // spawned task may not be polled until after the first signal arrives.
    #[cfg(unix)]
    let mut signals = TerminationSignals::new();
    AbortOnDropHandle::new(tokio::spawn(async move {
        #[cfg(unix)]
        {
            signals.next_signal().await;
            shutdown.cancel();
            let second = signals.next_signal().await;
            // SAFETY: the signal comes from the registered set above. Restore
            // its default disposition and unblock it on this thread before raising it.
            unsafe {
                libc::signal(second, libc::SIG_DFL);
                let mut set: libc::sigset_t = std::mem::zeroed();
                if libc::sigemptyset(&mut set) == 0 && libc::sigaddset(&mut set, second) == 0 {
                    libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                }
                libc::raise(second);
            }
            std::process::exit(128 + second);
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            shutdown.cancel();
            let _ = tokio::signal::ctrl_c().await;
            std::process::exit(130);
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_listener_is_ready_before_first_yield() {
        // Use a fresh process so no other test handles or receives this signal.
        const PROBE: &str = "TANDRIO_IMMEDIATE_SIGTERM_PROBE";
        if std::env::var_os(PROBE).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "termination::tests::shutdown_listener_is_ready_before_first_yield",
                ])
                .env(PROBE, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "immediate SIGTERM probe exited with {}: {stdout}",
                child.status
            );
            return;
        }

        let shutdown = CancellationToken::new();
        let _listener = watch_shutdown(shutdown.clone());
        // SAFETY: raise targets only this isolated test process.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        tokio::time::timeout(std::time::Duration::from_secs(1), shutdown.cancelled())
            .await
            .expect("missed SIGTERM before the listener task's first poll");
    }

    #[tokio::test]
    async fn dropping_the_session_stops_its_signal_listener() {
        let listener = watch_shutdown(CancellationToken::new());
        let task = listener.abort_handle();
        drop(listener);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("listener outlived the session");
    }
}
