use super::{
    Package, Store, WorkerGuard, check_dir, is_digest, read_json, sha256_file, sync_directory,
    worker_filename, write_json,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use tokio::process::Child;
use uuid::Uuid;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Identity {
    version: u32,
    node_id: String,
    plugin_id: String,
    generation: u64,
    package_digest: String,
    binary_sha256: String,
    scope: Scope,
    pid: u32,
    start_tick: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Scope {
    boot_id: String,
    machine_id: Option<String>,
    pid_namespace: u64,
    boottime_offset: (i64, u32),
}

impl WorkerGuard {
    pub(crate) fn record_identity(
        &self,
        store: &Store,
        package: &Package,
        generation: u64,
        binary: &Path,
        child: &Child,
    ) -> Result<()> {
        let pid = child.id().context("Worker 尚无可核验的 PID")?;
        let scope = Scope::current()?;
        let first = ProcessStat::read(pid)?;
        // spawn 已完成 exec，尚未收割此 Child。用已校验载荷的文件身份核对实际映像。
        let expected = fs::symlink_metadata(binary)?;
        let image = fs::metadata(format!("/proc/{pid}/exe"))?;
        let second = ProcessStat::read(pid)?;
        ensure!(
            first.parent == std::process::id()
                && first == second
                && first.start_tick != 0
                && expected.is_file()
                && expected.dev() == image.dev()
                && expected.ino() == image.ino(),
            "实际 Worker 进程与已校验载荷不匹配"
        );
        let identity = Identity {
            version: 1,
            node_id: node_id(store.state_directory())?,
            plugin_id: package.manifest.plugin_id.clone(),
            generation,
            package_digest: package.digest.clone(),
            binary_sha256: package.binary_sha256.clone(),
            scope,
            pid,
            start_tick: first.start_tick,
        };
        write_json(&self.0, &identity)?;
        sync_directory(self.0.parent().expect("marker has a parent"))?;
        Ok(())
    }
}

impl Store {
    // 只在 offline_change 的独占节点锁下调用；在线路径仍仅接受 Child 的退出回执。
    pub(crate) fn confirm_worker_exits(&self, id: &str) -> Result<()> {
        let bucket = self.bucket(id);
        match fs::symlink_metadata(&bucket) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => {
                result?;
            }
        }
        check_dir(&self.state.join("plugins"))?;
        check_dir(&bucket)?;
        let mut markers = Vec::new();
        for entry in fs::read_dir(&bucket)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(number) = name
                .to_str()
                .and_then(|name| name.strip_prefix("worker-"))
                .and_then(|n| n.strip_suffix(".running"))
            {
                markers.push((entry.path(), number.to_owned()));
            }
        }
        if markers.is_empty() {
            return Ok(());
        }
        let current = Scope::current().context("无法核验本机 Linux 进程视图")?;
        let node = node_id(&self.state)?;
        let last: u64 = read_json(&self.state.join("worker-generation.json"))?;
        for (path, number) in &markers {
            let confirm = || -> Result<()> {
                let record: Identity = read_json(path)
                    .context("缺少可核验的 Worker 身份（旧版空标记或记录不完整）")?;
                ensure!(
                    record.version == 1
                        && record.node_id == node
                        && record.plugin_id == id
                        && record.generation != 0
                        && record.generation <= last
                        && record.generation.to_string() == *number
                        && record.pid > 0
                        && i32::try_from(record.pid).is_ok()
                        && record.start_tick != 0
                        && is_digest(&record.package_digest)
                        && is_digest(&record.binary_sha256),
                    "Worker 标记与节点、代次或载荷摘要不匹配"
                );
                let dir = bucket.join(&record.package_digest);
                check_dir(&dir)?;
                ensure!(
                    sha256_file(&dir.join(worker_filename()))? == record.binary_sha256,
                    "Worker 载荷摘要已改变"
                );
                ensure!(
                    record.exited(&current, observe_process)?,
                    "原 Worker 进程仍存活"
                );
                Ok(())
            };
            confirm().with_context(|| {
                format!("插件 {id} 的 Worker 代次 {number} 未确认退出；未移除 Worker 载荷")
            })?;
        }
        // 全部代次确认后才提交；任何未知代次都保留当前标记和载荷。
        for (path, _) in markers {
            fs::remove_file(path)?;
        }
        sync_directory(&bucket)?;
        Ok(())
    }
}

fn node_id(state: &Path) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Node {
        node_id: String,
    }
    let node: Node = read_json(&state.join("node-identity.json"))?;
    let id = Uuid::parse_str(&node.node_id)?;
    ensure!(!id.is_nil(), "节点身份无效");
    Ok(id.to_string())
}

impl Identity {
    fn exited(
        &self,
        current: &Scope,
        observe: impl FnOnce(u32) -> Result<Option<u64>>,
    ) -> Result<bool> {
        let prior = &self.scope;
        ensure!(
            prior.pid_namespace != 0
                && prior.boottime_offset.1 < 1_000_000_000
                && valid_boot_id(&prior.boot_id),
            "Worker 记录中的 Linux 作用域无效"
        );
        if prior.boot_id != current.boot_id {
            ensure!(
                prior.machine_id.is_some() && prior.machine_id == current.machine_id,
                "启动标识已变化，但无法确认是同一台机器重启"
            );
            return Ok(true);
        }
        ensure!(
            prior.pid_namespace == current.pid_namespace,
            "当前 PID 命名空间与启动 Worker 时不同"
        );
        match observe(self.pid)? {
            None => Ok(true),
            Some(tick) => {
                ensure!(
                    prior.boottime_offset == current.boottime_offset,
                    "当前启动时钟偏移不同，不能对比 PID 启动时钟"
                );
                Ok(tick != self.start_tick)
            }
        }
    }
}

impl Scope {
    fn current() -> Result<Self> {
        // NSpid 以 procfs 挂载者的命名空间为首列；同一命名空间只能有本进程的一列。
        let status = proc_bytes(Path::new("/proc/self/status"))?;
        let status = String::from_utf8_lossy(&status);
        let pids = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .context("/proc 未提供可核验的 PID 命名空间")?;
        let mut pids = pids.split_ascii_whitespace();
        ensure!(
            pids.next().and_then(|pid| pid.parse().ok()) == Some(std::process::id())
                && pids.next().is_none(),
            "/proc 不属于当前 PID 命名空间"
        );
        let boot = proc_bytes(Path::new("/proc/sys/kernel/random/boot_id"))?;
        let boot_id = std::str::from_utf8(&boot)?.trim().to_owned();
        ensure!(valid_boot_id(&boot_id), "Linux 启动标识无效");
        let pid_namespace = fs::metadata("/proc/self/ns/pid")?.ino();
        ensure!(pid_namespace != 0, "PID 命名空间身份无效");
        let machine_id = fs::read_to_string("/etc/machine-id")
            .ok()
            .and_then(|value| {
                let encoded = value.trim();
                let id = Uuid::parse_str(encoded).ok()?;
                (!id.is_nil() && id.simple().to_string() == encoded).then(|| encoded.to_owned())
            });
        let boottime_offset = match proc_bytes(Path::new("/proc/self/timens_offsets")) {
            Ok(bytes) => {
                let offsets = std::str::from_utf8(&bytes)?;
                let mut fields = offsets
                    .lines()
                    .filter_map(|line| {
                        let mut fields = line.split_ascii_whitespace();
                        (fields.next() == Some("boottime")).then_some(fields)
                    })
                    .next()
                    .context("缺少启动时钟偏移")?;
                let seconds = fields.next().context("缺少启动时钟偏移秒数")?.parse()?;
                let nanos: u32 = fields.next().context("缺少启动时钟偏移纳秒数")?.parse()?;
                ensure!(
                    nanos < 1_000_000_000 && fields.next().is_none(),
                    "启动时钟偏移无效"
                );
                (seconds, nanos)
            }
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && fs::read_link("/proc/self/ns/time")
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                (0, 0)
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            boot_id,
            machine_id,
            pid_namespace,
            boottime_offset,
        })
    }
}

fn valid_boot_id(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

fn proc_bytes(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stats) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        stats.f_type == libc::PROC_SUPER_MAGIC,
        "不是 Linux procfs：{}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(65_537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65_536, "Linux 进程记录超出上限");
    Ok(bytes)
}

#[derive(Debug, Eq, PartialEq)]
struct ProcessStat {
    parent: u32,
    start_tick: u64,
}

impl ProcessStat {
    fn read(pid: u32) -> Result<Self> {
        Self::parse(pid, &proc_bytes(Path::new(&format!("/proc/{pid}/stat")))?)
    }

    fn parse(pid: u32, bytes: &[u8]) -> Result<Self> {
        // comm 可能含空格、括号和非 UTF-8 字节；数字字段在最后一个右括号之后。
        let open = bytes
            .iter()
            .position(|&byte| byte == b'(')
            .context("缺少进程名字段")?;
        let close = bytes
            .iter()
            .rposition(|&byte| byte == b')')
            .context("进程名字段不完整")?;
        ensure!(
            open < close && std::str::from_utf8(&bytes[..open])?.trim().parse::<u32>()? == pid,
            "进程记录 PID 不匹配"
        );
        let fields = std::str::from_utf8(&bytes[close + 1..])?;
        let mut fields = fields.split_ascii_whitespace();
        let parent = fields.nth(1).context("缺少父进程字段")?.parse()?;
        let start_tick = fields.nth(17).context("缺少启动时钟字段")?.parse()?;
        Ok(Self { parent, start_tick })
    }
}

fn observe_process(pid: u32) -> Result<Option<u64>> {
    // procfs 的 ENOENT 可由 hidepid 造成。使用 pidfd 的 ESRCH 或退出就绪，不用文件缺失作证。
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(error).context("无法查询 Worker 进程句柄");
    }
    let handle = unsafe { File::from_raw_fd(fd as _) };
    if exited(&handle)? {
        return Ok(None);
    }
    let stat = ProcessStat::read(pid);
    // 观测期间可能退出；句柄始终指向第一次命中的进程，不会指向复用者。
    if exited(&handle)? {
        return Ok(None);
    }
    let tick = stat.context("无法核验 Worker 的启动时钟")?.start_tick;
    ensure!(tick != 0, "进程启动时钟不完整");
    Ok(Some(tick))
}

fn exited(handle: &File) -> Result<bool> {
    let mut fd = libc::pollfd {
        fd: handle.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
        return Err(io::Error::last_os_error()).context("无法查询 Worker 的退出状态");
    }
    if fd.revents == 0 {
        return Ok(false);
    }
    ensure!(
        fd.revents & libc::POLLIN != 0 && fd.revents & !(libc::POLLIN | libc::POLLHUP) == 0,
        "Worker 句柄返回未知状态"
    );
    Ok(true)
}

#[cfg(test)]
mod tests;
