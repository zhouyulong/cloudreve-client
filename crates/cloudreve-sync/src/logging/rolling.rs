//! Disk-backed log rotation. Only this application's recognized log files
//! are eligible for pruning; unrelated files and symlinks are never touched.
use chrono::{Datelike, NaiveDate, Utc};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

pub(super) const FILE_CAP: u64 = 300_000_000;
pub(super) const DIRECTORY_CAP: u64 = 1_000_000_000;
const DAYS_PER_FILE: i32 = 2;

struct LogFile {
    path: PathBuf,
    period: NaiveDate,
    sequence: Option<u64>, // None: the previous daily filename format
    len: u64,
    modified: SystemTime,
}

struct Active {
    file: File,
    path: PathBuf,
    period: NaiveDate,
    len: u64,
}

pub(super) struct RollingWriter<C> {
    dir: PathBuf,
    prefix: String,
    retention: Duration,
    clock: C,
    file_cap: u64,
    directory_cap: u64,
    total: u64,
    last_check: Option<NaiveDate>,
    active: Option<Active>,
}

fn day(now: SystemTime) -> NaiveDate {
    chrono::DateTime::<Utc>::from(now).date_naive()
}

fn period(date: NaiveDate) -> NaiveDate {
    // Fixed UTC two-day windows, independent of process start/restart.
    let number = date.num_days_from_ce();
    NaiveDate::from_num_days_from_ce_opt(number - number.rem_euclid(DAYS_PER_FILE)).unwrap()
}

fn parse_name(name: &str, prefix: &str) -> Option<(NaiveDate, Option<u64>)> {
    let name = name
        .strip_prefix(prefix)?
        .strip_prefix('.')?
        .strip_suffix(".log")?;
    let (date, sequence) = match name.split_once('.') {
        Some((date, sequence))
            if !sequence.is_empty() && sequence.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (date, Some(sequence.parse().ok()?))
        }
        Some(_) => return None,
        None => (name, None),
    };
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some((date, sequence))
}

impl<C: Fn() -> SystemTime> RollingWriter<C> {
    pub(super) fn new(
        dir: PathBuf,
        prefix: String,
        retention_days: usize,
        clock: C,
    ) -> io::Result<Self> {
        Self::with_limits(dir, prefix, retention_days, clock, FILE_CAP, DIRECTORY_CAP)
    }

    fn with_limits(
        dir: PathBuf,
        prefix: String,
        retention_days: usize,
        clock: C,
        file_cap: u64,
        directory_cap: u64,
    ) -> io::Result<Self> {
        assert!(file_cap > 0 && file_cap <= directory_cap);
        fs::create_dir_all(&dir)?;
        let mut writer = Self {
            dir,
            prefix,
            retention: Duration::from_secs((retention_days.max(1) as u64).saturating_mul(86_400)),
            clock,
            file_cap,
            directory_cap,
            total: 0,
            last_check: None,
            active: None,
        };
        writer.maintain((writer.clock)(), 0)?;
        Ok(writer)
    }

    fn files(&self) -> io::Result<Vec<LogFile>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some((period, sequence)) = name.to_str().and_then(|s| parse_name(s, &self.prefix))
            else {
                continue;
            };
            let meta = entry.metadata()?;
            files.push(LogFile {
                path: entry.path(),
                period,
                sequence,
                len: meta.len(),
                modified: meta.modified()?,
            });
        }
        files.sort_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(files)
    }

    fn maintain(&mut self, now: SystemTime, reserve: u64) -> io::Result<()> {
        let files = self.files()?;
        self.total = files.iter().map(|f| f.len).sum();
        let active = self.active.as_ref().map(|a| a.path.as_path());
        for f in files {
            if active == Some(f.path.as_path()) {
                continue;
            }
            let expired = now
                .duration_since(f.modified)
                .is_ok_and(|age| age >= self.retention);
            if expired || self.total.saturating_add(reserve) > self.directory_cap {
                match fs::remove_file(&f.path) {
                    Ok(()) => self.total = self.total.saturating_sub(f.len),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        self.total = self.total.saturating_sub(f.len)
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        if self.total.saturating_add(reserve) > self.directory_cap {
            return Err(io::Error::other("log directory capacity exceeded"));
        }
        self.last_check = Some(day(now));
        Ok(())
    }

    fn open(&mut self, window: NaiveDate, needed: u64) -> io::Result<()> {
        let files = self.files()?;
        let latest = files
            .iter()
            .filter(|f| f.period == window && f.sequence.is_some())
            .max_by_key(|f| f.sequence);
        // Resume a partially written file from its actual on-disk length,
        // including after a restart; never append to a legacy daily file.
        if let Some(f) = latest.filter(|f| f.len.saturating_add(needed) <= self.file_cap) {
            let file = OpenOptions::new().append(true).open(&f.path)?;
            let len = file.metadata()?.len();
            if len.saturating_add(needed) <= self.file_cap {
                self.active = Some(Active {
                    file,
                    path: f.path.clone(),
                    period: window,
                    len,
                });
                return Ok(());
            }
        }
        let mut sequence = latest.and_then(|f| f.sequence).unwrap_or(0);
        loop {
            sequence = sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("log sequence overflow"))?;
            let path = self.dir.join(format!(
                "{}.{}.{sequence:06}.log",
                self.prefix,
                window.format("%Y-%m-%d")
            ));
            match OpenOptions::new().create_new(true).append(true).open(&path) {
                Ok(file) => {
                    self.active = Some(Active {
                        file,
                        path,
                        period: window,
                        len: 0,
                    });
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl<C: Fn() -> SystemTime> Write for RollingWriter<C> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let now = (self.clock)();
        let today = day(now);
        let window = period(today);
        let needed = (buf.len() as u64).min(self.file_cap);
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.period != window || a.len.saturating_add(needed) > self.file_cap)
        {
            self.active = None;
        }
        // Reconcile actual files at startup, UTC day changes, and before
        // exceeding the total budget. Normal writes need no directory scan.
        if self.last_check != Some(today) || self.total.saturating_add(needed) > self.directory_cap
        {
            self.maintain(now, needed)?;
        }
        if self.active.is_none() {
            self.open(window, needed)?;
        }
        let active = self.active.as_mut().unwrap();
        let n = active.file.write(&buf[..needed as usize])?;
        active.len += n as u64;
        self.total += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        if let Some(active) = &mut self.active {
            active.file.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    fn contents(dir: &Path) -> Vec<(PathBuf, u64)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                let n = p.metadata().unwrap().len();
                (p, n)
            })
            .collect();
        files.sort();
        files
    }
    fn writer(
        dir: &Path,
        now: SystemTime,
        file: u64,
        total: u64,
    ) -> RollingWriter<impl Fn() -> SystemTime> {
        RollingWriter::with_limits(dir.to_owned(), "test".into(), 7, move || now, file, total)
            .unwrap()
    }
    #[test]
    fn restart_reuses_actual_size_and_rotates_before_exceeding_cap() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        writer(dir.path(), now, 100, 1000)
            .write_all(&[b'a'; 90])
            .unwrap();
        writer(dir.path(), now, 100, 1000)
            .write_all(&[b'b'; 5])
            .unwrap();
        writer(dir.path(), now, 100, 1000)
            .write_all(&[b'c'; 20])
            .unwrap();
        assert_eq!(
            contents(dir.path())
                .iter()
                .map(|(_, n)| *n)
                .collect::<Vec<_>>(),
            vec![95, 20]
        );
    }
    #[test]
    fn rotates_on_two_day_boundary_and_continues_after_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let start = SystemTime::now();
        let clock = Arc::new(Mutex::new(start));
        let c = clock.clone();
        let mut w = RollingWriter::with_limits(
            dir.path().into(),
            "test".into(),
            7,
            move || *c.lock().unwrap(),
            100,
            1000,
        )
        .unwrap();
        w.write_all(&[b'x'; 250]).unwrap();
        assert_eq!(
            contents(dir.path())
                .iter()
                .map(|(_, n)| *n)
                .collect::<Vec<_>>(),
            vec![100, 100, 50]
        );
        *clock.lock().unwrap() = start + Duration::from_secs(2 * 86_400);
        w.write_all(b"next window").unwrap();
        assert_eq!(contents(dir.path()).len(), 4);
    }
    #[test]
    fn capacity_and_age_prune_oldest_including_legacy_but_not_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let expired = dir.path().join("test.2020-01-01.log");
        fs::write(&expired, [b'a'; 80]).unwrap();
        filetime::set_file_mtime(
            &expired,
            filetime::FileTime::from_system_time(now - Duration::from_secs(8 * 86_400)),
        )
        .unwrap();
        let legacy = dir.path().join("test.2020-01-02.log");
        fs::write(&legacy, [b'b'; 80]).unwrap();
        filetime::set_file_mtime(
            &legacy,
            filetime::FileTime::from_system_time(now - Duration::from_secs(3600)),
        )
        .unwrap();
        let unrelated = dir.path().join("unrelated.log");
        fs::write(&unrelated, b"keep").unwrap();
        let mut w = writer(dir.path(), now, 100, 200);
        assert!(!expired.exists());
        w.write_all(&[b'x'; 100]).unwrap();
        w.write_all(&[b'y'; 100]).unwrap();
        assert!(!legacy.exists());
        assert!(unrelated.exists());
        assert_eq!(
            contents(dir.path())
                .into_iter()
                .filter(|(p, _)| p != &unrelated)
                .map(|(_, n)| n)
                .sum::<u64>(),
            200
        );
    }
    #[test]
    fn production_caps_apply_to_existing_disk_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let window = period(day(now));
        for i in 1..=3 {
            let path = dir.path().join(format!("test.{window}.{i:06}.log"));
            File::create(&path).unwrap().set_len(FILE_CAP).unwrap();
            filetime::set_file_mtime(
                &path,
                filetime::FileTime::from_system_time(now - Duration::from_secs((4 - i) * 60)),
            )
            .unwrap();
        }
        let oldest = dir.path().join(format!("test.{window}.000001.log"));
        let next = dir.path().join(format!("test.{window}.000004.log"));
        let mut w = RollingWriter::new(dir.path().into(), "test".into(), 7, move || now).unwrap();
        w.write_all(b"new log\n").unwrap();
        assert_eq!(fs::metadata(&next).unwrap().len(), 8);
        assert_eq!(fs::metadata(&oldest).unwrap().len(), 300_000_000);
        drop(w);
        // Simulate a previous process having filled part of the newest file.
        OpenOptions::new().write(true).open(&next).unwrap().set_len(100_000_000).unwrap();
        let mut w = RollingWriter::new(dir.path().into(), "test".into(), 7, move || now).unwrap();
        w.write_all(b"x").unwrap();
        assert!(!oldest.exists());
        let files = contents(dir.path());
        assert!(files.iter().all(|(_, len)| *len <= 300_000_000));
        assert_eq!(files.iter().map(|(_, len)| len).sum::<u64>(), 700_000_001);
    }

    #[test]
    fn startup_prunes_existing_over_budget_and_never_exceeds_budget() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for i in 1..=3 {
            let path = dir.path().join(format!("test.2026-01-0{i}.log"));
            fs::write(&path, [b'x'; 100]).unwrap();
            filetime::set_file_mtime(
                &path,
                filetime::FileTime::from_system_time(now - Duration::from_secs((4 - i) * 60)),
            )
            .unwrap();
        }
        let mut w = writer(dir.path(), now, 100, 200);
        assert!(!dir.path().join("test.2026-01-01.log").exists());
        w.write_all(&[b'y'; 100]).unwrap();
        assert!(!dir.path().join("test.2026-01-02.log").exists());
        assert_eq!(
            contents(dir.path()).iter().map(|(_, n)| n).sum::<u64>(),
            200
        );
    }
}
