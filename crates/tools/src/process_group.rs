use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaderExit {
    Exited(i32),
    Signaled(i32),
    OwnershipLost,
    WaitError(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PgidCleanupOutcome {
    pub cleanup_unconfirmed: bool,
    pub pgid: i32,
    pub live_descendants_killed: bool,
}

pub struct ChildOwnershipGuard {
    child: Option<Child>,
    leader_pid: i32,
    pgid: i32,
    ownership_valid: bool,
    // This guard moves with the unreaped leader, including across Bash
    // promotion. Never infer signal delivery from a pending stop request.
    term_sent: bool,
    reaped: tokio_util::sync::CancellationToken,
}

impl ChildOwnershipGuard {
    pub fn new(child: Child) -> Self {
        Self::with_reap_notification(child, tokio_util::sync::CancellationToken::new())
    }

    fn with_reap_notification(child: Child, reaped: tokio_util::sync::CancellationToken) -> Self {
        let leader_pid = child.id() as i32;
        Self {
            child: Some(child),
            leader_pid,
            pgid: leader_pid,
            ownership_valid: true,
            term_sent: false,
            reaped,
        }
    }

    #[cfg(test)]
    pub fn for_test_unanchored(leader_pid: i32, pgid: i32, ownership_valid: bool) -> Self {
        Self {
            child: None,
            leader_pid,
            pgid,
            ownership_valid,
            term_sent: false,
            reaped: tokio_util::sync::CancellationToken::new(),
        }
    }

    pub fn leader_pid(&self) -> i32 {
        self.leader_pid
    }

    pub fn pgid(&self) -> i32 {
        self.pgid
    }

    pub(crate) fn inherit_foreground_term(&mut self, sent: bool) {
        self.term_sent |= sent;
    }

    pub(crate) fn term_sent(&self) -> bool {
        self.term_sent
    }

    fn send_term_once(&mut self) {
        if self.ownership_valid && !self.is_reaped() && !self.term_sent {
            // SAFETY: the unreaped leader still anchors this private group.
            self.term_sent = unsafe { libc::kill(-self.pgid, libc::SIGTERM) } == 0;
        }
    }

    pub fn ownership_valid(&self) -> bool {
        self.ownership_valid
    }

    pub fn mark_ownership_lost(&mut self) {
        self.ownership_valid = false;
    }

    // A process stalled in kernel I/O may outlive SIGKILL. Transfer ownership
    // before returning so neither Drop nor another cleanup path waits or
    // signals a PGID that the reaper may already have released.
    fn defer_reap(&mut self) {
        self.mark_ownership_lost();
        if let Some(mut child) = self.child.take() {
            let reaped = self.reap_notification();
            if let Err(error) = std::thread::Builder::new()
                .name("bash-reaper".into())
                .spawn(move || {
                    if child.wait().is_ok() {
                        reaped.cancel();
                    }
                })
            {
                tracing::warn!(pid = self.leader_pid, %error, "failed to start child reaper");
            }
        }
    }

    pub fn is_reaped(&self) -> bool {
        self.reaped.is_cancelled()
    }

    pub(crate) fn reap_notification(&self) -> tokio_util::sync::CancellationToken {
        self.reaped.clone()
    }

    fn kill_owned_group(&self) -> io::Result<()> {
        if self.ownership_valid && !self.is_reaped() {
            // SAFETY: the unreaped leader still anchors this private group.
            if unsafe { libc::kill(-self.pgid, libc::SIGKILL) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Only for a dedicated supervisor thread that holds admission until exit.
    /// Signal descendants before wait releases the leader's PID.
    pub(crate) fn kill_and_wait_blocking(mut self) -> io::Result<ExitStatus> {
        let killed = self.kill_owned_group();
        self.mark_ownership_lost();
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("missing child"))?;
        if killed.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        self.reaped.cancel();
        // macOS reports EPERM for a group containing only the exited leader.
        // After reaping, only probe the PGID. Never signal it again.
        if let Err(error) = killed {
            if !group_is_gone(self.pgid) {
                return Err(error);
            }
        }
        Ok(status)
    }
}

impl Drop for ChildOwnershipGuard {
    fn drop(&mut self) {
        let _ = self.kill_owned_group();
        if !self.is_reaped() && self.child.is_some() {
            let _ = reap_leader(self);
        }
    }
}

pub(crate) fn set_nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL, 0);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn spawn_pgid_leader_with_pipes(
    command: Command,
) -> io::Result<(
    ChildOwnershipGuard,
    tokio::net::unix::pipe::Receiver,
    tokio::net::unix::pipe::Receiver,
)> {
    spawn_tracked_pgid_leader(
        command,
        tokio_util::sync::CancellationToken::new().drop_guard(),
    )
}

pub(crate) fn spawn_tracked_pgid_leader(
    mut command: Command,
    pending: tokio_util::sync::DropGuard,
) -> io::Result<(
    ChildOwnershipGuard,
    tokio::net::unix::pipe::Receiver,
    tokio::net::unix::pipe::Receiver,
)> {
    // setsid makes the child both session and group leader. Calling setpgid
    // first would make setsid fail and leave /dev/tty attached to the UI.
    // SAFETY: the post-fork hook only calls async-signal-safe setsid and
    // reads errno on failure. It takes no locks and allocates nothing.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let child = command.spawn()?;
    let mut guard = ChildOwnershipGuard::with_reap_notification(child, pending.disarm());
    let child = guard.child.as_mut().expect("new guard owns the child");
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout pipe from spawned child"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr pipe from spawned child"))?;

    let stdout_fd = OwnedFd::from(stdout);
    let stderr_fd = OwnedFd::from(stderr);
    set_nonblocking(&stdout_fd)?;
    set_nonblocking(&stderr_fd)?;

    let rx_stdout = tokio::net::unix::pipe::Receiver::from_owned_fd(stdout_fd)?;
    let rx_stderr = tokio::net::unix::pipe::Receiver::from_owned_fd(stderr_fd)?;
    Ok((guard, rx_stdout, rx_stderr))
}

/// Inspect the leader without releasing its PID or blocking a runtime thread.
pub fn poll_leader_unreaped(guard: &mut ChildOwnershipGuard) -> Option<LeaderExit> {
    if !guard.ownership_valid() {
        return Some(LeaderExit::OwnershipLost);
    }
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                guard.leader_pid() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if result == 0 {
            if unsafe { info.si_pid() } == 0 {
                return None;
            }
            let status = unsafe { info.si_status() };
            // macOS can report CLD_STOPPED even with WEXITED alone. A stop,
            // trap or continuation does not make the child safe to reap.
            return match info.si_code {
                libc::CLD_EXITED => Some(LeaderExit::Exited(status)),
                libc::CLD_KILLED | libc::CLD_DUMPED => Some(LeaderExit::Signaled(status)),
                _ => None,
            };
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if err.raw_os_error() == Some(libc::ECHILD) {
            guard.mark_ownership_lost();
            return Some(LeaderExit::OwnershipLost);
        }
        return Some(LeaderExit::WaitError(err.to_string()));
    }
}

// A saved PGID can be reused. Never send a terminating signal to it, and
// treat permission errors or missing metadata as unknown rather than dead.
pub(crate) fn group_is_gone(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: signal zero probes the existence of a process group only.
    unsafe {
        libc::kill(-pgid, 0) != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(2);

async fn observe_exit(guard: &mut ChildOwnershipGuard) -> LeaderExit {
    loop {
        if let Some(exit) = poll_leader_unreaped(guard) {
            return exit;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_after_kill(guard: &mut ChildOwnershipGuard, limit: Duration) -> LeaderExit {
    match tokio::time::timeout(limit, observe_exit(guard)).await {
        Ok(status) => status,
        Err(_) => {
            tracing::warn!(
                pid = guard.leader_pid(),
                "SIGKILL not confirmed, deferring reap"
            );
            guard.defer_reap();
            LeaderExit::WaitError("SIGKILL not confirmed, process may still be running".into())
        }
    }
}

/// Stop the controlled group and retain the leader until descendant cleanup.
pub(crate) async fn stop_leader(guard: &mut ChildOwnershipGuard) -> LeaderExit {
    if !guard.ownership_valid() {
        return LeaderExit::OwnershipLost;
    }
    guard.send_term_once();
    wait_after_term(guard).await
}

/// The foreground registry may have already issued SIGTERM during cancellation.
async fn wait_after_term(guard: &mut ChildOwnershipGuard) -> LeaderExit {
    if !guard.ownership_valid() {
        return LeaderExit::OwnershipLost;
    }
    if let Ok(status) = tokio::time::timeout(crate::tasks::SIGTERM_GRACE, observe_exit(guard)).await
    {
        return status;
    }
    // SAFETY: observe_exit has not reaped the leader.
    unsafe {
        libc::kill(-guard.pgid(), libc::SIGKILL);
    }
    wait_after_kill(guard, KILL_REAP_TIMEOUT).await
}

pub async fn wait_leader_unreaped(
    guard: &mut ChildOwnershipGuard,
    stop_rx: Option<tokio::sync::oneshot::Receiver<()>>,
) -> LeaderExit {
    let Some(stop) = stop_rx else {
        return observe_exit(guard).await;
    };
    tokio::select! {
        biased;
        status = observe_exit(guard) => status,
        _ = stop => stop_leader(guard).await,
    }
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
pub fn pgid_has_live_members(pgid: i32, _leader_pid: i32) -> Result<bool, io::Error> {
    let res = unsafe { libc::kill(-pgid, 0) };
    if res == 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ESRCH) => Ok(false),
            Some(libc::EPERM) => {
                // On macOS XNU, while only the un-reaped zombie leader occupies -pgid,
                // kill(-pgid, 0) returns EPERM. No live non-leader descendants remain.
                Ok(false)
            }
            _ => Err(err),
        }
    }
}

#[cfg(target_os = "linux")]
pub fn pgid_has_live_members(pgid: i32, leader_pid: i32) -> Result<bool, io::Error> {
    let res = unsafe { libc::kill(-pgid, 0) };
    if res != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
    }
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let Ok(pid) = name_str.parse::<i32>() else {
                continue;
            };
            if pid == leader_pid {
                continue;
            }
            let stat_path = format!("/proc/{pid}/stat");
            if let Ok(content) = std::fs::read_to_string(stat_path) {
                if let Some(idx) = content.rfind(')') {
                    let rest = &content[idx + 1..].trim_start();
                    let mut parts = rest.split_whitespace();
                    let state = parts.next().and_then(|s| s.chars().next());
                    let _ppid = parts.next();
                    let pgrp = parts.next().and_then(|s| s.parse::<i32>().ok());
                    if pgrp == Some(pgid) {
                        if let Some(st) = state {
                            if st != 'Z' && st != 'X' {
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(false)
}

#[cfg(not(any(target_os = "macos", target_os = "freebsd", target_os = "linux")))]
pub fn pgid_has_live_members(pgid: i32, _leader_pid: i32) -> Result<bool, io::Error> {
    let res = unsafe { libc::kill(-pgid, 0) };
    if res == 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

pub async fn terminate_controlled_pgid(
    guard: &mut ChildOwnershipGuard,
    grace_already_elapsed: bool,
) -> PgidCleanupOutcome {
    if !guard.ownership_valid() {
        return PgidCleanupOutcome {
            cleanup_unconfirmed: true,
            pgid: guard.pgid(),
            live_descendants_killed: false,
        };
    }
    let pgid = guard.pgid();
    let leader_pid = guard.leader_pid();

    if let Ok(false) = pgid_has_live_members(pgid, leader_pid) {
        return PgidCleanupOutcome {
            cleanup_unconfirmed: false,
            pgid,
            live_descendants_killed: false,
        };
    }

    if !grace_already_elapsed {
        guard.send_term_once();
        let start = tokio::time::Instant::now();
        let timeout = Duration::from_millis(200);
        while start.elapsed() < timeout {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Ok(false) = pgid_has_live_members(pgid, leader_pid) {
                return PgidCleanupOutcome {
                    cleanup_unconfirmed: false,
                    pgid,
                    live_descendants_killed: true,
                };
            }
        }
    }

    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    let killed = true;

    let start = tokio::time::Instant::now();
    let timeout = Duration::from_millis(200);
    while start.elapsed() < timeout {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Ok(false) = pgid_has_live_members(pgid, leader_pid) {
            return PgidCleanupOutcome {
                cleanup_unconfirmed: false,
                pgid,
                live_descendants_killed: true,
            };
        }
    }

    match pgid_has_live_members(pgid, leader_pid) {
        Ok(false) => PgidCleanupOutcome {
            cleanup_unconfirmed: false,
            pgid,
            live_descendants_killed: killed,
        },
        _ => PgidCleanupOutcome {
            cleanup_unconfirmed: true,
            pgid,
            live_descendants_killed: killed,
        },
    }
}

pub fn reap_leader(guard: &mut ChildOwnershipGuard) -> io::Result<ExitStatus> {
    if guard.is_reaped() {
        return Err(io::Error::other("already reaped"));
    }
    let child = guard
        .child
        .as_mut()
        .ok_or_else(|| io::Error::other("child process handle missing or consumed"))?;
    match child.try_wait() {
        Ok(Some(status)) => {
            guard.reaped.cancel();
            guard.ownership_valid = false;
            guard.child.take();
            Ok(status)
        }
        Ok(None) => {
            guard.defer_reap();
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "child reap deferred",
            ))
        }
        Err(err) => {
            guard.defer_reap();
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shell_leader_runs_in_a_private_session_and_process_group() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("read -r line").stdin(Stdio::piped());
        let (mut guard, _stdout, _stderr) = spawn_pgid_leader_with_pipes(command).unwrap();
        let pid = guard.leader_pid();
        // SAFETY: both calls only query the identity of our own child.
        assert_eq!(unsafe { libc::getsid(pid) }, pid);
        assert_eq!(unsafe { libc::getpgid(pid) }, pid);
        drop(guard.child.as_mut().unwrap().stdin.take());
        wait_leader_unreaped(&mut guard, None).await;
        reap_leader(&mut guard).unwrap();
    }

    #[tokio::test]
    async fn stopped_leader_is_not_an_exit_and_can_resume() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "kill -STOP $$; exit 7"]);
        let (mut guard, _stdout, _stderr) = spawn_pgid_leader_with_pipes(cmd).unwrap();
        let pid = guard.leader_pid();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                // SAFETY: observe only our own child without consuming its stop.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pid as libc::id_t,
                        &mut info,
                        libc::WSTOPPED | libc::WNOWAIT | libc::WNOHANG,
                    )
                };
                assert_eq!(rc, 0, "{}", io::Error::last_os_error());
                if info.si_code == libc::CLD_STOPPED {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(poll_leader_unreaped(&mut guard), None);
            // SAFETY: this child has not been reaped.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
            assert_eq!(
                wait_leader_unreaped(&mut guard, None).await,
                LeaderExit::Exited(7)
            );
            assert_eq!(reap_leader(&mut guard).unwrap().code(), Some(7));
        })
        .await
        .expect("stopped leader did not resume and exit");
    }

    #[tokio::test]
    async fn shutdown_requires_reap_even_after_child_exit_and_can_retry() {
        let tasks = crate::TaskRegistry::new();
        let pending = tasks.begin_native_spawn().unwrap();
        let (mut guard, _stdout, _stderr) =
            spawn_tracked_pgid_leader(Command::new("true"), pending).unwrap();
        assert!(matches!(
            wait_leader_unreaped(&mut guard, None).await,
            LeaderExit::Exited(0)
        ));
        // WNOWAIT has observed the exit, but the PID still belongs to the child.
        let report = tasks.shutdown_all_bounded(Duration::ZERO).await;
        assert!(report.timed_out);
        assert!(tasks.begin_native_spawn().is_none());
        reap_leader(&mut guard).unwrap();
        assert_eq!(
            tasks.shutdown_all_bounded(Duration::ZERO).await,
            Default::default()
        );
    }

    #[tokio::test]
    async fn failed_native_launch_releases_shutdown_wait() {
        let tasks = crate::TaskRegistry::new();
        let missing = tempfile::tempdir().unwrap().path().join("absent");
        assert!(spawn_tracked_pgid_leader(
            Command::new(missing),
            tasks.begin_native_spawn().unwrap()
        )
        .is_err());
        assert_eq!(
            tasks.shutdown_all_bounded(Duration::ZERO).await,
            Default::default()
        );
    }

    #[tokio::test]
    async fn unconfirmed_kill_hands_off_without_blocking_drop() {
        // A live child stands in for a leader that is still not waitable after KILL.
        let mut cmd = Command::new("sleep");
        cmd.arg("1");
        let tasks = crate::TaskRegistry::new();
        let (mut guard, _stdout, _stderr) =
            spawn_tracked_pgid_leader(cmd, tasks.begin_native_spawn().unwrap()).unwrap();
        let pid = guard.leader_pid();
        let started = std::time::Instant::now();
        let reaped = guard.reap_notification();
        let result = wait_after_kill(&mut guard, Duration::from_millis(20)).await;
        assert!(!reaped.is_cancelled());
        assert!(matches!(result, LeaderExit::WaitError(_)));
        assert!(!guard.ownership_valid());
        assert!(guard.child.is_none());
        assert!(
            terminate_controlled_pgid(&mut guard, true)
                .await
                .cleanup_unconfirmed
        );
        drop(guard);
        assert!(started.elapsed() < Duration::from_millis(800));
        assert!(tasks.shutdown_all_bounded(Duration::ZERO).await.timed_out);
        assert!(
            !tasks
                .shutdown_all_bounded(Duration::from_secs(3))
                .await
                .timed_out
        );
        assert!(reaped.is_cancelled());
        assert!(group_is_gone(pid));
        tokio::time::timeout(Duration::from_secs(3), async {
            // SAFETY: signal zero only checks for existence.
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("detached thread must finish reaping");
    }

    #[test]
    fn cancelled_leader_waits_do_not_occupy_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut command = Command::new("sh");
            command.arg("-c").arg("sleep 5").process_group(0);
            let mut guard = ChildOwnershipGuard::new(command.spawn().unwrap());
            for _ in 0..3 {
                assert!(tokio::time::timeout(
                    Duration::from_millis(30),
                    wait_leader_unreaped(&mut guard, None)
                )
                .await
                .is_err());
            }
            let value = tokio::time::timeout(
                Duration::from_millis(300),
                tokio::task::spawn_blocking(|| 42),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(value, 42);
            unsafe {
                libc::kill(-guard.pgid(), libc::SIGKILL);
            }
            wait_leader_unreaped(&mut guard, None).await;
            reap_leader(&mut guard).unwrap();
        });
    }

    #[tokio::test]
    async fn leader_exit_with_live_descendant_keeps_pgid_anchored_until_descendant_killed() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 600 >/dev/null 2>&1 & exit 0");
        cmd.process_group(0);
        let child = cmd.spawn().expect("spawn leader");
        let pgid = child.id() as i32;
        let mut guard = ChildOwnershipGuard::new(child);

        let exit = wait_leader_unreaped(&mut guard, None).await;
        assert_eq!(exit, LeaderExit::Exited(0));

        assert!(!guard.is_reaped());

        let outcome = terminate_controlled_pgid(&mut guard, false).await;
        assert!(!outcome.cleanup_unconfirmed);
        assert!(!guard.is_reaped());

        let status = reap_leader(&mut guard).expect("reap leader");
        assert!(status.success());
        assert!(guard.is_reaped());

        let res = unsafe { libc::kill(-pgid, 0) };
        assert_eq!(res, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[tokio::test]
    async fn lost_leader_ownership_marks_cleanup_unconfirmed_without_signaling_pgid() {
        let mut guard = ChildOwnershipGuard::for_test_unanchored(99999, 99999, false);
        let outcome = terminate_controlled_pgid(&mut guard, false).await;
        assert!(outcome.cleanup_unconfirmed);
    }
}
