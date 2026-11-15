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
        io::Error::new(io::ErrorKind::Other, "missing stdout pipe from spawned child")
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        io::Error::new(io::ErrorKind::Other, "missing stderr pipe from spawned child")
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

pub async fn wait_leader_unreaped(
    guard: &mut ChildOwnershipGuard,
    stop_rx: Option<tokio::sync::oneshot::Receiver<()>>,
) -> LeaderExit {
    if !guard.ownership_valid() {
        return LeaderExit::OwnershipLost;
    }
    let pid = guard.leader_pid();
    let pgid = guard.pgid();

    let wait_fut = tokio::task::spawn_blocking(move || {
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let res = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut siginfo,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if res == 0 {
                let code = siginfo.si_code;
                let status = unsafe { siginfo.si_status() };
                if code == libc::CLD_EXITED {
                    return LeaderExit::Exited(status);
                } else {
                    return LeaderExit::Signaled(status);
                }
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                return LeaderExit::OwnershipLost;
            }
            return LeaderExit::WaitError(err.to_string());
        }
    });

    tokio::pin!(wait_fut);

    if let Some(mut stop) = stop_rx {
        tokio::select! {
            res = &mut wait_fut => {
                match res {
                    Ok(exit) => {
                        if exit == LeaderExit::OwnershipLost {
                            guard.mark_ownership_lost();
                        }
                        exit
                    }
                    Err(join_err) => LeaderExit::WaitError(join_err.to_string()),
                }
            }
            _ = &mut stop => {
                // stop_rx triggered!
                if guard.ownership_valid() {
                    unsafe {
                        libc::kill(-pgid, libc::SIGTERM);
                    }
                    // Wait SIGTERM_GRACE (200ms) racing against waitid completion
                    let term_timeout = tokio::time::sleep(Duration::from_millis(200));
                    tokio::pin!(term_timeout);

                    tokio::select! {
                        res = &mut wait_fut => {
                            match res {
                                Ok(exit) => {
                                    if exit == LeaderExit::OwnershipLost {
                                        guard.mark_ownership_lost();
                                    }
                                    return exit;
                                }
                                Err(join_err) => return LeaderExit::WaitError(join_err.to_string()),
                            }
                        }
                        _ = &mut term_timeout => {
                            // Grace period elapsed, escalate to SIGKILL
                            unsafe {
                                libc::kill(-pgid, libc::SIGKILL);
                            }
                        }
                    }
                }
                match wait_fut.await {
                    Ok(exit) => {
                        if exit == LeaderExit::OwnershipLost {
                            guard.mark_ownership_lost();
                        }
                        exit
                    }
                    Err(join_err) => LeaderExit::WaitError(join_err.to_string()),
                }
            }
        }
    } else {
        match wait_fut.await {
            Ok(exit) => {
                if exit == LeaderExit::OwnershipLost {
                    guard.mark_ownership_lost();
                }
                exit
            }
            Err(join_err) => LeaderExit::WaitError(join_err.to_string()),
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
            let Some(name_str) = file_name.to_str() else { continue };
            let Ok(pid) = name_str.parse::<i32>() else { continue };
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
