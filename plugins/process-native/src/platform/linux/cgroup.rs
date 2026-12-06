use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::resource::{ResourceLimits, ResourceSample};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

const MOUNT: &str = "/sys/fs/cgroup";
const LEAF: &str = "gsm-runner";
const PERIOD_US: u64 = 100_000;

pub struct Resources(Result<PathBuf, String>);

impl Resources {
    pub fn new(state: &Path, official: bool) -> Self {
        if !official || std::env::var("GSM_NATIVE_RESOURCE_DELEGATION").as_deref() != Ok("systemd")
        {
            return Self(Err("原生 Runner 未配置 systemd cgroup v2 委派".into()));
        }
        Self(prepare(state).map_err(|error| {
            let message = format!("原生 Runner cgroup v2 委派不可用：{error:#}");
            eprintln!("WARN process-native {message}");
            message
        }))
    }

    pub fn verify_limits(&self, limits: &ResourceLimits) -> Result<()> {
        if !limits.is_empty() {
            let mut probe = self
                .group(limits, Uuid::new_v4())?
                .context("没有创建限额探测组")?;
            probe.remove()?;
        }
        Ok(())
    }

    pub fn group(&self, limits: &ResourceLimits, run: Uuid) -> Result<Option<Group>> {
        let result = (|| {
            let root = self
                .0
                .as_ref()
                .map_err(|message| anyhow::anyhow!("{message}"))?;
            Group::new(root, limits, run)
        })();
        match result {
            Ok(group) => Ok(Some(group)),
            Err(_) if limits.is_empty() && self.0.is_err() => Ok(None),
            Err(error) if limits.is_empty() => {
                eprintln!(
                    "WARN process-native 无法建立无约束运行的 cgroup；保留旧启动路径：{error:#}"
                );
                Ok(None)
            }
            Err(error) => Err(error.context("无法应用原生进程限额，不会无约束启动")),
        }
    }
}

fn prepare(state: &Path) -> Result<PathBuf> {
    let install: PathBuf = state
        .parent()
        .context("找不到安装根")?
        .components()
        .collect();
    let digest = format!("{:x}", Sha256::digest(install.as_os_str().as_bytes()));
    let expected = format!("gsm-process-native-runner-{}.service", &digest[..32]);
    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let relative = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .context("当前 Runner 不在 cgroup v2")?;
    let relative = Path::new(relative);
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
            && relative
                .file_name()
                .is_some_and(|name| name == expected.as_str()),
        "当前 Runner 不在本节点受管理的原生 Runner 单元中"
    );
    let root = Path::new(MOUNT).join(relative);
    let meta = fs::symlink_metadata(&root)?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() },
        "当前单元 cgroup 并未委派给 Runner 身份"
    );
    let directory = File::open(&root)?;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(directory.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("无法核验委派文件系统");
    }
    const CGROUP2_SUPER_MAGIC: libc::c_long = 0x6367_7270;
    ensure!(
        unsafe { info.assume_init() }.f_type as libc::c_long == CGROUP2_SUPER_MAGIC,
        "委派路径不在 cgroup v2 文件系统上"
    );
    let own_pid = std::process::id().to_string();
    ensure!(
        read(&root, "cgroup.type")? == "domain"
            && read(&root, "cgroup.procs")? == own_pid
            && read(&root, "cgroup.subtree_control")?.is_empty(),
        "委派层不是仅有当前 Runner 且未启用下层控制器的域"
    );
    // 先确认有权写自己的委派层；绝不启用它的父层或改变其它单元。
    let _ = writable(&root, "cgroup.subtree_control")?;
    let leaf = root.join(LEAF);
    fs::create_dir(&leaf).context("无法创建 Runner 自身叶组")?;
    if let Err(error) = fs::write(leaf.join("cgroup.procs"), own_pid.as_bytes()) {
        let cleanup = fs::remove_dir(&leaf);
        return Err(error)
            .with_context(|| format!("无法将 Runner 移入自身叶组；清理结果：{cleanup:?}"));
    }
    ensure!(
        read(&root, "cgroup.procs")?.is_empty() && read(&leaf, "cgroup.procs")? == own_pid,
        "内核未确认 Runner 单独进入叶组"
    );
    let controllers = read(&root, "cgroup.controllers")?;
    for name in ["cpu", "memory", "pids"] {
        if controllers
            .split_ascii_whitespace()
            .any(|value| value == name)
            && let Err(error) = fs::write(root.join("cgroup.subtree_control"), format!("+{name}"))
        {
            eprintln!("WARN process-native 无法启用 cgroup 控制器 {name}：{error}");
        }
    }
    Ok(root)
}

pub struct Group {
    path: PathBuf,
    removed: bool,
}

impl Group {
    fn new(root: &Path, limits: &ResourceLimits, run: Uuid) -> Result<Self> {
        limits.validate().map_err(anyhow::Error::msg)?;
        let path = root.join(format!("gsm-run-{run}"));
        fs::create_dir(&path).context("无法创建逐运行 cgroup")?;
        let group = Self {
            path,
            removed: false,
        };
        // 缺少原子的整组终止时不以裸 PID 枚举冒充全树，最低为 Linux 5.14。
        let _ = writable(&group.path, "cgroup.kill")
            .context("无法打开 cgroup.kill（需要 Linux 5.14+）")?;
        let _ = group.entry()?;
        ensure!(!group.populated()?, "新建逐运行 cgroup 已有进程");
        if let Some(cpu) = limits.cpu_millicores {
            group.apply("cpu.max", &cpu_max(cpu)?)?;
        }
        if let Some(memory) = limits.memory_bytes {
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            ensure!(
                page > 0 && memory.is_multiple_of(page as u64) && memory <= i64::MAX as u64,
                "cgroup 内存上限须按实际页面对齐且不能溢出"
            );
            group.apply("memory.max", &memory.to_string())?;
        }
        if let Some(tasks) = limits.task_limit {
            group.apply("pids.max", &tasks.to_string())?;
        }
        Ok(group)
    }

    fn apply(&self, name: &str, expected: &str) -> Result<()> {
        fs::write(self.path.join(name), expected)
            .with_context(|| format!("无法设置 {name}（控制器未委派、不可用或值不可表示）"))?;
        ensure!(
            read(&self.path, name)? == expected,
            "内核未确认 {name}={expected}"
        );
        Ok(())
    }

    pub fn entry(&self) -> Result<File> {
        Ok(writable(&self.path, "cgroup.procs")?)
    }

    pub fn populated(&self) -> Result<bool> {
        match field(&read(&self.path, "cgroup.events")?, "populated") {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => bail!("cgroup.events 缺少有效 populated 状态"),
        }
    }

    pub fn kill(&self) -> Result<()> {
        fs::write(self.path.join("cgroup.kill"), b"1").context("无法终止此运行的整个 cgroup")
    }

    pub fn remove(&mut self) -> Result<()> {
        fs::remove_dir(&self.path).context("无法删除已空的逐运行 cgroup")?;
        self.removed = true;
        Ok(())
    }

    pub fn sample(&self) -> Result<(Option<u64>, ResourceSample)> {
        let cpu = read(&self.path, "cpu.stat")
            .ok()
            .and_then(|text| field(&text, "usage_usec"))
            .and_then(|micros| micros.checked_mul(1000));
        let memory = read(&self.path, "memory.current")
            .ok()
            .and_then(|text| text.parse().ok());
        let tasks = read(&self.path, "pids.current")
            .ok()
            .and_then(|text| text.parse().ok());
        Ok((
            cpu,
            ResourceSample {
                memory_bytes: memory,
                memory_kind: memory.map(|_| "linux_cgroup_v2_memory_current".into()),
                task_count: tasks,
                task_kind: tasks.map(|_| "linux_cgroup_v2_tasks".into()),
                ..ResourceSample::default()
            },
        ))
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if !self.removed
            && let Err(error) = self.remove()
        {
            eprintln!(
                "WARN process-native 无法清理逐运行 cgroup {}：{error:#}",
                self.path.display()
            );
        }
    }
}

// 仅限 fork 后、exec 前使用。cgroup.procs 写 0 指当前子进程；不分配、不取锁、不查 PID。
pub fn enter_current(entry: &File) -> io::Result<()> {
    loop {
        match unsafe { libc::write(entry.as_raw_fd(), c"0".as_ptr().cast(), 1) } {
            1 => return Ok(()),
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => return Err(io::Error::from_raw_os_error(libc::EIO)),
        }
    }
}

fn cpu_max(millicores: u32) -> Result<String> {
    let quota = u64::from(millicores) * (PERIOD_US / 1000);
    ensure!(
        quota >= 1000,
        "Linux cgroup CPU 硬上限最低 10 millicores（周期 100ms）"
    );
    Ok(format!("{quota} {PERIOD_US}"))
}

fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (name == key).then(|| value.trim().parse().ok()).flatten()
    })
}

fn read(directory: &Path, name: &str) -> io::Result<String> {
    fs::read_to_string(directory.join(name)).map(|text| text.trim().to_owned())
}

fn writable(directory: &Path, name: &str) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_cpu_precision_and_statistics_fields() {
        assert!(cpu_max(0).is_err());
        assert!(cpu_max(9).is_err());
        assert_eq!(cpu_max(10).unwrap(), "1000 100000");
        assert_eq!(cpu_max(1750).unwrap(), "175000 100000");
        assert_eq!(
            field("user_usec 7\nusage_usec 88\n", "usage_usec"),
            Some(88)
        );
        assert_eq!(field("usage_usec \n", "usage_usec"), None);
    }

    #[test]
    fn absent_delegation_preserves_only_unlimited_start() {
        let resources = Resources::new(Path::new("/unused"), false);
        assert!(
            resources
                .group(&ResourceLimits::default(), Uuid::new_v4())
                .unwrap()
                .is_none()
        );
        let limits = ResourceLimits {
            task_limit: Some(32),
            ..ResourceLimits::default()
        };
        assert!(resources.group(&limits, Uuid::new_v4()).is_err());
    }
}
