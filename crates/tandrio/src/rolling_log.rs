//! Best-effort process-local diagnostics. No IO until the first accepted event.
use chrono::{Days, NaiveDate};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 10 * 1024 * 1024;
const MAX_FILES: usize = 5;

pub(crate) struct RollingLog {
    dir: PathBuf,
    active: Option<File>,
    day: Option<NaiveDate>,
    bytes: u64,
    sequence: u64,
    paths: VecDeque<PathBuf>,
}

impl RollingLog {
    pub(crate) fn new(home: &Path) -> Self {
        Self {
            dir: home.join("logs"),
            active: None,
            day: None,
            bytes: 0,
            sequence: 0,
            paths: VecDeque::new(),
        }
    }

    pub(crate) fn write(&mut self, today: NaiveDate, record: &str) -> io::Result<()> {
        let len = record.len() as u64;
        if self.active.is_none()
            || self.day != Some(today)
            || (self.bytes > 0 && self.bytes.saturating_add(len) > MAX_BYTES)
        {
            self.rotate(today)?;
        }
        if let Some(file) = &mut self.active {
            if let Err(err) = file.write_all(record.as_bytes()) {
                self.active = None;
                return Err(err);
            }
            self.bytes = self.bytes.saturating_add(len);
        }
        Ok(())
    }

    fn rotate(&mut self, today: NaiveDate) -> io::Result<()> {
        let mut dir = fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(&self.dir)?;
        if !self.dir.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("expected a real log directory"));
        }
        if self.day != Some(today) {
            prune(&self.dir, today);
            self.day = Some(today);
            self.sequence = 0;
        }
        self.active = None;
        let mut opts = File::options();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        // Never append to an existing path, even after PID reuse.
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = self.sequence;
            self.sequence += 1;
            let name = if seq == 0 {
                format!("tandrio.{today}.{pid}.log")
            } else {
                format!("tandrio.{today}.{pid}.{seq}.log")
            };
            let path = self.dir.join(name);
            match opts.open(&path) {
                Ok(file) => self.active = Some(file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
            self.bytes = 0;
            self.paths.push_back(path);
            if self.paths.len() > MAX_FILES {
                if let Some(old) = self.paths.pop_front() {
                    let _ = fs::remove_file(old);
                }
            }
            return Ok(());
        }
        Err(io::Error::other("no free log filename"))
    }
}

fn log_day(name: &str) -> Option<NaiveDate> {
    let mut parts = name
        .strip_prefix("tandrio.")?
        .strip_suffix(".log")?
        .split('.');
    let date = parts.next()?;
    let day = date.parse::<NaiveDate>().ok()?;
    let pid = parts.next()?;
    if day.to_string() != date || pid.parse::<u32>().ok()?.to_string() != pid {
        return None;
    }
    if let Some(seq) = parts.next() {
        if seq.parse::<u64>().ok()?.to_string() != seq || parts.next().is_some() {
            return None;
        }
    }
    Some(day)
}

fn prune(dir: &Path, today: NaiveDate) {
    let Some(oldest) = today.checked_sub_days(Days::new(4)) else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .and_then(log_day)
            .is_some_and(|day| day < oldest)
            && entry.file_type().is_ok_and(|ty| ty.is_file())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_log_rotates_between_complete_json_lines() {
        let home = tempfile::tempdir().unwrap();
        let mut log = RollingLog::new(home.path());
        let day = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        let record = "{\"event\":\"request_started\",\"model\":\"a\\nb\"}\n";
        log.write(day, record).unwrap();
        log.bytes = MAX_BYTES - record.len() as u64;
        log.write(day, record).unwrap();
        assert_eq!(log.paths.len(), 1);
        log.write(day, record).unwrap();
        assert_eq!(log.paths.len(), 2);
        assert_eq!(fs::read_to_string(&log.paths[0]).unwrap(), record.repeat(2));
        assert_eq!(fs::read_to_string(&log.paths[1]).unwrap(), record);
    }

    #[test]
    fn rolling_log_is_lazy_private_and_rotates_on_date_and_size() {
        let home = tempfile::tempdir().unwrap();
        let mut log = RollingLog::new(home.path());
        let day = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        assert!(!log.dir.exists());
        log.write(day, "first\n").unwrap();
        let first = log.paths[0].clone();
        assert_eq!(fs::read_to_string(&first).unwrap(), "first\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                first.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                log.dir.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        log.write(day.succ_opt().unwrap(), "second\n").unwrap();
        assert_eq!(log.paths.len(), 2);
        assert_eq!(fs::read_to_string(&first).unwrap(), "first\n");
        for _ in 0..MAX_FILES {
            log.bytes = MAX_BYTES;
            log.write(day.succ_opt().unwrap(), "next\n").unwrap();
        }
        assert!(!first.exists());
        assert_eq!(fs::read_dir(&log.dir).unwrap().count(), MAX_FILES);
        assert_eq!(
            fs::read_to_string(log.paths.back().unwrap()).unwrap(),
            "next\n"
        );
    }

    #[test]
    fn rolling_log_prunes_only_expired_generated_names_and_skips_collisions() {
        let home = tempfile::tempdir().unwrap();
        let mut log = RollingLog::new(home.path());
        fs::create_dir(&log.dir).unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let keep = [
            "tandrio.2026-01-28.42.log".to_string(),
            "tandrio.2026-01-27.notes.log".into(),
            "tandrio.2026-01-27.42.5.extra.log".into(),
            "custom.log".into(),
            format!("tandrio.{day}.{}.log", std::process::id()),
        ];
        for name in &keep {
            fs::write(log.dir.join(name), "keep").unwrap();
        }
        let expired = log.dir.join("tandrio.2026-01-27.42.1.log");
        fs::write(&expired, "expired").unwrap();
        log.write(day, "new\n").unwrap();
        assert!(!expired.exists());
        for name in keep {
            assert_eq!(fs::read_to_string(log.dir.join(name)).unwrap(), "keep");
        }
        assert_eq!(fs::read_to_string(&log.paths[0]).unwrap(), "new\n");
    }

    #[cfg(unix)]
    #[test]
    fn rolling_log_does_not_follow_a_symlink_directory() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut log = RollingLog::new(home.path());
        std::os::unix::fs::symlink(outside.path(), &log.dir).unwrap();
        assert!(log
            .write(chrono::Local::now().date_naive(), "ignored")
            .is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
