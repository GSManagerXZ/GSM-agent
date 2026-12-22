use crate::model::Config;
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::resource::{ResourceLimits, ResourceSample};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(windows)]
use windows as backend;

pub use backend::{Resources, verify_cpu_cores};
#[cfg(windows)]
pub use windows::interrupt_helper;

pub fn spawn(
    config: &Config,
    default_dir: &Path,
    resources: &Resources,
    run: Uuid,
) -> Result<Spawned> {
    backend::spawn(config, default_dir, resources, run)
}

pub enum Notification {
    Sent,
    Unavailable(String),
}

#[derive(Debug)]
pub enum StdinWrite {
    Bytes(usize),
    // 控制台一次投递整行，不能像字节管道那样续写剩余部分。
    #[cfg(windows)]
    Partial(usize),
    #[cfg(windows)]
    Unknown(String),
}

pub struct Process {
    backend: backend::Process,
    limits: ResourceLimits,
    latest: Option<(Instant, Option<u64>, ResourceSample)>,
    ended: bool,
}

impl Process {
    fn new(backend: backend::Process, limits: ResourceLimits) -> Self {
        Self {
            backend,
            limits,
            latest: None,
            ended: false,
        }
    }

    pub fn request_stop(&mut self) {
        self.backend.request_stop();
    }
    pub fn begin_graceful_stop(&mut self) -> Result<Notification> {
        if self.ended {
            return Ok(Notification::Unavailable("原运行已结束".into()));
        }
        self.backend.begin_graceful_stop()
    }

    pub fn force_stop(&mut self) -> bool {
        if self.ended {
            return false;
        }
        self.backend.force_stop();
        true
    }

    pub fn stopping(&self) -> bool {
        self.backend.stopping()
    }

    pub fn contained(&self) -> bool {
        #[cfg(windows)]
        { true }
        #[cfg(target_os = "linux")]
        { self.backend.contained() }
    }

    pub fn write_stdin(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<StdinWrite> {
        if self.ended || self.stopping() {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        #[cfg(windows)]
        {
            self.backend.write_stdin(bytes, deadline)
        }
        #[cfg(target_os = "linux")]
        {
            let _ = deadline;
            self.backend.write_stdin(bytes).map(StdinWrite::Bytes)
        }
    }

    pub fn poll(&mut self) -> Result<Option<Exit>> {
        let result = self.backend.poll();
        if matches!(result, Ok(Some(_))) {
            self.ended = true;
        }
        result
    }

    pub fn sample(&mut self) -> Result<Option<ResourceSample>> {
        if self.ended {
            return Ok(None);
        }
        // 同一运行的并发查询/订阅共用短缓存，不为每位订阅者遍历一次成员。
        if let Some((at, _, sample)) = &self.latest
            && at.elapsed() < Duration::from_millis(500)
        {
            return Ok(Some(sample.clone()));
        }
        let now = Instant::now();
        let sampled_at = crate::model::now_ms();
        let (cpu_ns, mut sample) = self.backend.sample()?;
        sample.sampled_at_unix_ms = sampled_at;
        sample.limits = self.limits.clone();
        if let Some((at, previous, _)) = &self.latest {
            sample.cpu_percent = cpu_percent(*previous, cpu_ns, now.duration_since(*at));
        }
        self.latest = Some((now, cpu_ns, sample.clone()));
        Ok(Some(sample))
    }
}

fn cpu_percent(previous: Option<u64>, current: Option<u64>, elapsed: Duration) -> Option<f64> {
    let delta = current?.checked_sub(previous?)?;
    (!elapsed.is_zero()).then(|| (delta as f64) / (elapsed.as_nanos() as f64) * 100.0)
}

pub struct Spawned {
    pub process: Process,
    pub pid: u32,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
}

#[derive(Clone, Copy)]
pub struct Exit {
    pub code: Option<i64>,
    pub signal: Option<i32>,
}

pub(crate) fn cwd(config: &Config, default_dir: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    let default_dir = if std::env::var_os("GSM_GAME_UID").is_some() {
        Path::new("/data")
    } else {
        default_dir
    };
    let path = match &config.cwd {
        Some(cwd) => std::path::absolute(default_dir.join(cwd))?,
        None => default_dir.to_path_buf(),
    };
    ensure!(
        std::fs::metadata(&path)
            .with_context(|| format!("无法访问工作目录 {}", path.display()))?
            .is_dir(),
        "工作路径不是目录：{}",
        path.display()
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_is_one_core_percent_and_missing_or_regressed_counters_do_not_become_zero() {
        let sec = Duration::from_secs(1);
        assert_eq!(cpu_percent(Some(1), Some(2_000_000_001), sec), Some(200.0));
        assert_eq!(cpu_percent(Some(9), Some(9), sec), Some(0.0));
        assert_eq!(cpu_percent(Some(9), Some(8), sec), None);
        assert_eq!(cpu_percent(None, Some(8), sec), None);
        assert_eq!(cpu_percent(Some(1), Some(2), Duration::ZERO), None);
    }
}

fn candidates(program: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut result = vec![cwd.join(program)];
    if program.file_name() == Some(program.as_os_str())
        && let Some(path) = std::env::var_os("PATH")
    {
        result.extend(
            std::env::split_paths(&path).map(|directory| cwd.join(directory).join(program)),
        );
    }
    result
}
