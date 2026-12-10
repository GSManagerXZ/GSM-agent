use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs::File, io, io::Read, os::fd::AsRawFd, path::Path};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BootIdentity {
    pub(crate) boot_id: String,
    pub(crate) machine_id: String,
}

impl BootIdentity {
    pub(crate) fn current() -> Result<Self> {
        let status = proc_text(Path::new("/proc/self/status"))?;
        let mut pids = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .context("/proc 未提供可核验的 PID 命名空间")?
            .split_ascii_whitespace();
        ensure!(
            pids.next().and_then(|pid| pid.parse::<u32>().ok()) == Some(std::process::id())
                && pids.next().is_none(),
            "/proc 不属于当前 PID 命名空间"
        );
        let boot = proc_text(Path::new("/proc/sys/kernel/random/boot_id"))?;
        let mut machine = String::new();
        File::open("/etc/machine-id")?
            .take(128)
            .read_to_string(&mut machine)?;
        ensure!(machine.len() < 128, "Linux 机器标识文件过大");
        let identity = Self {
            boot_id: boot.trim().to_owned(),
            machine_id: machine.trim().to_owned(),
        };
        ensure!(identity.valid(), "Linux 启动标识或机器标识无效");
        Ok(identity)
    }

    pub(crate) fn is_previous_boot(&self, current: &Self) -> bool {
        self.valid()
            && current.valid()
            && self.machine_id == current.machine_id
            && self.boot_id != current.boot_id
    }

    fn valid(&self) -> bool {
        Uuid::parse_str(&self.boot_id)
            .is_ok_and(|id| !id.is_nil() && id.to_string() == self.boot_id)
            && Uuid::parse_str(&self.machine_id)
                .is_ok_and(|id| !id.is_nil() && id.simple().to_string() == self.machine_id)
    }
}

fn proc_text(path: &Path) -> Result<String> {
    let file = File::open(path)?;
    let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stats) } != 0 {
        return Err(io::Error::last_os_error()).context("无法核验 Linux procfs");
    }
    ensure!(
        stats.f_type == libc::PROC_SUPER_MAGIC,
        "不是 Linux procfs：{}",
        path.display()
    );
    let mut value = String::new();
    file.take(65_537).read_to_string(&mut value)?;
    ensure!(value.len() <= 65_536, "Linux procfs 记录超出上限");
    Ok(value)
}
