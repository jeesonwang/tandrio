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
    reaped: bool,
}

impl ChildOwnershipGuard {
    pub fn new(child: Child) -> Self {
        let leader_pid = child.id() as i32;
        Self {
            child: Some(child),
            leader_pid,
            pgid: leader_pid,
            ownership_valid: true,
            reaped: false,
        }
    }

    pub fn for_test_unanchored(leader_pid: i32, pgid: i32, ownership_valid: bool) -> Self {
        Self {
            child: None,
            leader_pid,
            pgid,
            ownership_valid,
            reaped: false,
        }
    }

    pub fn leader_pid(&self) -> i32 {
        self.leader_pid
    }

    pub fn pgid(&self) -> i32 {
        self.pgid
    }

    pub fn ownership_valid(&self) -> bool {
        self.ownership_valid
    }

    pub fn mark_ownership_lost(&mut self) {
        self.ownership_valid = false;
    }

    pub fn is_reaped(&self) -> bool {
        self.reaped
    }
}

impl Drop for ChildOwnershipGuard {
    fn drop(&mut self) {
        if self.ownership_valid && !self.reaped {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
        if !self.reaped {
            if let Some(mut child) = self.child.take() {
                let _ = child.wait();
            }
            self.reaped = true;
        }
    }
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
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
    mut command: Command,
) -> io::Result<(
    ChildOwnershipGuard,
    tokio::net::unix::pipe::Receiver,
    tokio::net::unix::pipe::Receiver,
)> {
    command.process_group(0);
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut child = command.spawn()?;

    let stdout = child.stdout.take().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Other,
            "missing stdout pipe from spawned child",
        )
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Other,
            "missing stderr pipe from spawned child",
        )
    })?;

    let stdout_fd = OwnedFd::from(stdout);
    let stderr_fd = OwnedFd::from(stderr);
    set_nonblocking(&stdout_fd)?;
    set_nonblocking(&stderr_fd)?;

    let rx_stdout = tokio::net::unix::pipe::Receiver::from_owned_fd(stdout_fd)?;
    let rx_stderr = tokio::net::unix::pipe::Receiver::from_owned_fd(stderr_fd)?;
    let guard = ChildOwnershipGuard::new(child);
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
            return Some(if info.si_code == libc::CLD_EXITED {
                LeaderExit::Exited(status)
            } else {
                LeaderExit::Signaled(status)
            });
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

pub async fn wait_leader_unreaped(
    guard: &mut ChildOwnershipGuard,
    mut stop_rx: Option<tokio::sync::oneshot::Receiver<()>>,
) -> LeaderExit {
    loop {
        if let Some(exit) = poll_leader_unreaped(guard) {
            return exit;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(10)) => {},
            _ = async {
                if let Some(stop) = &mut stop_rx { let _ = stop.await; }
                else { std::future::pending::<()>().await; }
            } => {
                if guard.ownership_valid() {
                    unsafe { libc::kill(-guard.pgid(), libc::SIGTERM); }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if poll_leader_unreaped(guard).is_none() {
                        unsafe { libc::kill(-guard.pgid(), libc::SIGKILL); }
                    }
                }
                stop_rx = None;
            }
        }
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

    match pgid_has_live_members(pgid, leader_pid) {
        Ok(false) => {
            return PgidCleanupOutcome {
                cleanup_unconfirmed: false,
                pgid,
                live_descendants_killed: false,
            };
        }
        Ok(true) | Err(_) => {}
    }

    if !grace_already_elapsed {
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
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
    if guard.reaped {
        return Err(io::Error::new(io::ErrorKind::Other, "already reaped"));
    }
    guard.reaped = true;
    if let Some(mut child) = guard.child.take() {
        child.wait()
    } else {
        Err(io::Error::new(
            io::ErrorKind::Other,
            "child process handle missing or consumed",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
