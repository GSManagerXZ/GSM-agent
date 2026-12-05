use chrono::{DateTime, Local, NaiveDate, TimeDelta, TimeZone};
use fs2::FileExt;
use std::fmt::{self, Display};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

pub mod terminal;

pub const DEFAULT_RETENTION: u32 = 30;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl FromStr for Level {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "trace" => Ok(Self::Trace),
            "debug" => Ok(Self::Debug),
            "info" => Ok(Self::Info),
            "warn" => Ok(Self::Warn),
            "error" => Ok(Self::Error),
            _ => Err("expected trace, debug, info, warn, or error"),
        }
    }
}

impl Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        })
    }
}

#[derive(Clone)]
pub struct Log(Arc<Inner>);

type Redactor = Box<dyn Fn(&str) -> String + Send + Sync>;

struct Inner {
    dir: PathBuf,
    source: String,
    minimum: Level,
    retention: u32,
    last_date: Mutex<Option<NaiveDate>>,
    redactor: std::sync::OnceLock<Redactor>,
}

impl Log {
    pub fn open(
        dir: impl AsRef<Path>,
        source: &str,
        minimum: Level,
        retention: u32,
    ) -> io::Result<Self> {
        Self::new_at(
            dir.as_ref(),
            source,
            minimum,
            retention,
            Local::now().date_naive(),
        )
    }

    fn new_at(
        dir: &Path,
        source: &str,
        minimum: Level,
        retention: u32,
        day: NaiveDate,
    ) -> io::Result<Self> {
        if source.is_empty()
            || source.len() > 80
            || !source
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
            || !(1..=365_000).contains(&retention)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid log source or retention",
            ));
        }
        fs::create_dir_all(dir)?;
        let log = Self(Arc::new(Inner {
            dir: dir.canonicalize()?,
            source: source.into(),
            minimum,
            retention,
            last_date: Mutex::new(None),
            redactor: std::sync::OnceLock::new(),
        }));
        log.with_day(day, || Ok(()))?;
        Ok(log)
    }

    pub fn set_redactor(
        &self,
        filter: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> io::Result<()> {
        self.0
            .redactor
            .set(Box::new(filter))
            .map_err(|_| io::Error::other("log redactor already set"))
    }

    pub fn trace(&self, message: impl AsRef<str>) {
        self.event(Level::Trace, message);
    }
    pub fn debug(&self, message: impl AsRef<str>) {
        self.event(Level::Debug, message);
    }
    pub fn info(&self, message: impl AsRef<str>) {
        self.event(Level::Info, message);
    }
    pub fn warn(&self, message: impl AsRef<str>) {
        self.event(Level::Warn, message);
    }
    pub fn error(&self, message: impl AsRef<str>) {
        self.event(Level::Error, message);
    }

    pub fn maintain(&self) -> io::Result<()> {
        let day = Local::now().date_naive();
        if self
            .0
            .last_date
            .lock()
            .map_err(|_| io::Error::other("poisoned log date"))?
            .as_ref()
            != Some(&day)
        {
            self.with_day(day, || Ok(()))?;
        }
        Ok(())
    }

    pub fn event(&self, level: Level, message: impl AsRef<str>) {
        if let Err(error) = self.write_at(Local::now(), level, message.as_ref()) {
            let line = format!(
                "{} WARN {} logging failed: {error}\n",
                Local::now().to_rfc3339(),
                self.0.source
            );
            let _ = terminal::write_stderr(line.as_bytes());
        }
    }

    fn write_at<T: TimeZone>(&self, now: DateTime<T>, level: Level, message: &str) -> io::Result<()>
    where
        T::Offset: Display,
    {
        if level < self.0.minimum {
            return Ok(());
        }
        let day = now.date_naive();
        let filtered = self.0.redactor.get().map(|filter| filter(message));
        let clean: String = filtered
            .as_deref()
            .unwrap_or(message)
            .chars()
            .flat_map(|c| {
                if c.is_control() {
                    c.escape_default().collect::<Vec<char>>()
                } else {
                    vec![c]
                }
            })
            .collect();
        let line = format!("{} {level} {} {clean}\n", now.to_rfc3339(), self.0.source);
        let _ = terminal::write_stderr(line.as_bytes());
        self.with_day(day, || {
            let path = self
                .0
                .dir
                .join(format!("{}-{}.log", self.0.source, day.format("%Y-%m-%d")));
            reject_special(&path)?;
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?
                .write_all(line.as_bytes())
        })
    }

    // 组件锁覆盖文件打开、追加和清理，归档不会在本组件持有时删除。
    fn with_day(
        &self,
        day: NaiveDate,
        operation: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let path = self.0.dir.join(format!(".{}.lock", self.0.source));
        reject_special(&path)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        FileExt::lock_exclusive(&lock)?;
        let mut last_date = self
            .0
            .last_date
            .lock()
            .map_err(|_| io::Error::other("poisoned log date"))?;
        if *last_date != Some(day) {
            self.prune(day)?;
            *last_date = Some(day);
        }
        operation()
    }

    fn prune(&self, day: NaiveDate) -> io::Result<()> {
        let cutoff = day
            .checked_sub_signed(TimeDelta::days(self.0.retention as i64))
            .ok_or_else(|| io::Error::other("invalid current date"))?;
        let prefix = format!("{}-", self.0.source);
        for entry in fs::read_dir(&self.0.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(date) = name
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .and_then(|name| name.strip_suffix(".log"))
                && date.len() == 10
                && let Ok(date) = NaiveDate::parse_from_str(date, "%Y-%m-%d")
                && date <= cutoff
                && entry.file_type()?.is_file()
            {
                match fs::remove_file(entry.path()) {
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                        ) => {}
                    result => result?,
                }
            }
        }
        Ok(())
    }
}

fn reject_special(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log entry must be a regular file",
        )),
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn filters_appends_rotates_and_retains_local_calendar_days() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let clock = FixedOffset::east_opt(8 * 3600).unwrap();
        let before = clock.with_ymd_and_hms(2026, 12, 5, 23, 59, 59).unwrap();
        let after = clock.with_ymd_and_hms(2026, 12, 6, 0, 0, 0).unwrap();
        for file in [
            "agent-2026-11-05.log",
            "agent-2026-11-06.log",
            "agent-2026-11-07.log",
            "other-2026-11-05.log",
            "agent-2026-11-05.backup.log",
        ] {
            fs::write(dir.path().join(file), "old\n")?;
        }
        let log = Log::new_at(
            dir.path(),
            "agent",
            Level::Info,
            DEFAULT_RETENTION,
            before.date_naive(),
        )?;
        assert!(!dir.path().join("agent-2026-11-05.log").exists());
        assert!(dir.path().join("agent-2026-11-06.log").exists());
        log.write_at(before, Level::Debug, "hidden")?;
        log.write_at(before, Level::Info, "one")?;
        let second = Log::new_at(dir.path(), "agent", Level::Info, 30, before.date_naive())?;
        second.write_at(before, Level::Warn, "two\nnext")?;
        second.write_at(after, Level::Error, "three")?;
        let text = fs::read_to_string(dir.path().join("agent-2026-12-05.log"))?;
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("+08:00 INFO agent one"));
        assert!(text.contains("WARN agent two\\nnext"));
        assert!(
            fs::read_to_string(dir.path().join("agent-2026-12-06.log"))?
                .contains("ERROR agent three")
        );
        assert!(!dir.path().join("agent-2026-11-06.log").exists());
        assert!(dir.path().join("agent-2026-11-07.log").exists());
        assert!(dir.path().join("other-2026-11-05.log").exists());
        assert!(dir.path().join("agent-2026-11-05.backup.log").exists());
        Log::new_at(dir.path(), "agent", Level::Info, 1, after.date_naive())?;
        assert!(!dir.path().join("agent-2026-12-05.log").exists());
        Ok(())
    }

    #[test]
    fn archive_retains_plain_level_and_redacts_before_escaping_controls() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let now = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 5, 20, 0, 0)
            .unwrap();
        let log = Log::new_at(dir.path(), "agent", Level::Trace, 30, now.date_naive())?;
        log.set_redactor(|msg| msg.replace("mock-secret", "[redacted]"))?;
        log.write_at(now, Level::Error, "mock-secret\n\x1b[33mWARN")?;
        let archive = fs::read(dir.path().join("agent-2026-12-05.log"))?;
        assert_eq!(
            archive,
            b"2026-12-05T20:00:00+00:00 ERROR agent [redacted]\\n\\u{1b}[33mWARN\n"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn retention_does_not_follow_log_links() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outside = tempfile::NamedTempFile::new()?;
        let link = dir.path().join("agent-2000-01-01.log");
        std::os::unix::fs::symlink(outside.path(), &link)?;
        Log::open(dir.path(), "agent", Level::Info, 30)?;
        assert!(link.is_symlink());
        assert!(outside.path().is_file());
        Ok(())
    }
}
