mod cgroup;
pub use cgroup::Resources;

use super::{Exit, Spawned, candidates, cwd};
use crate::model::Config;
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::resource::ResourceSample;
use std::{
    fs,
    io::{self, PipeWriter, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::PermissionsExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub struct Process {
    child: Child,
    leader: OwnedFd,
    stdin: Option<PipeWriter>,
    sid: i32,
    stop_at: Option<Instant>,
    graceful_only: bool,
    force: bool,
    empty_scans: u8,
    group: Option<cgroup::Group>,
    group_stop_signalled: bool,
}

fn affinity_mask(cores: &[u16]) -> Result<libc::cpu_set_t> {
    let mut mask = unsafe { std::mem::zeroed() };
    for &core in cores {
        ensure!(
            core <= crate::model::MAX_CORE,
            "CPU 编号超出 Linux 亲和性掩码范围：{core}"
        );
        unsafe { libc::CPU_SET(usize::from(core), &mut mask) };
    }
    Ok(mask)
}

fn current_affinity() -> io::Result<libc::cpu_set_t> {
    let mut mask = unsafe { std::mem::zeroed() };
    if unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut mask) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mask)
}

pub fn verify_cpu_cores(cores: &[u16]) -> Result<()> {
    let available = current_affinity().context("无法核实 Linux Runner 可用 CPU")?;
    for &core in cores {
        ensure!(
            core <= crate::model::MAX_CORE
                && unsafe { libc::CPU_ISSET(usize::from(core), &available) },
            "Linux Runner 无法使用 CPU {core}，请检查在线核心与可用集合后重试"
        );
    }
    Ok(())
}

pub fn spawn(
    config: &Config,
    default_dir: &Path,
    resources: &Resources,
    run: Uuid,
) -> Result<Spawned> {
    // 在创建进程前确认内核支持身份安全的信号，不能事后退回裸 PID。
    let probe = pidfd(std::process::id() as i32)
        .context("原生 Runner 需要 Linux pidfd_open（Linux 5.3+）")?;
    signal(&probe, 0).context("无法核验 pidfd_send_signal")?;
    let cwd = cwd(config, default_dir)?;
    let mut denied = None;
    let mut found = None;
    let java = config.java(default_dir)?;
    let requested = java.as_ref().map(|j| j.program(&config.program));
    for path in candidates(
        requested.as_deref().unwrap_or(Path::new(&config.program)),
        &cwd,
    ) {
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => {
                found = Some(path);
                break;
            }
            Ok(_) => denied = Some(io::Error::from(io::ErrorKind::PermissionDenied)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                ()
            }
            Err(error) => denied = Some(error),
        }
    }
    let program = found
        .ok_or_else(|| denied.unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound)))
        .with_context(|| format!("无法定位程序 {:?}", config.program))?;
    let (input, stdin) = if config.managed_stdin == Some(true) {
        let (reader, writer) = io::pipe().context("无法创建受管标准输入管道")?;
        let fd = writer.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error()).context("无法设置受管标准输入为非阻塞写入");
        }
        (Stdio::from(reader), Some(writer))
    } else {
        (Stdio::null(), None)
    };
    let mut command = Command::new(program);
    if let Some(java) = java {
        command.envs(java.overrides());
    }
    command
        .arg0(&config.program)
        .args(&config.args)
        .current_dir(cwd)
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let affinity = config.cpu_cores.as_deref().map(affinity_mask).transpose()?;
    let group = resources.group(&config.limits, run)?;
    let entry = group.as_ref().map(cgroup::Group::entry).transpose()?;
    unsafe {
        command.pre_exec(move || {
            // 后台启动的 Runner 可能继承了忽略 SIGINT 的设置，只在子进程恢复默认处理。
            if libc::setsid() < 0 || libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            if let Some(entry) = &entry {
                cgroup::enter_current(entry)?;
            }
            // 仅设置 fork 出的子进程；内核可能静默截去离线或 cgroup 不允许的核心。
            if let Some(mask) = &affinity {
                if libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), mask) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if !libc::CPU_EQUAL(mask, &current_affinity()?) {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
            }
            Ok(())
        });
    }
    let mut child = gsm_pty_runtime::container::spawn_as_game(|| Ok(command.spawn()?))
        .context("原生程序启动失败（含 exec 前入组与 CPU 绑定核验）")?;
    drop(command);
    let pid = child.id();
    let leader = match pidfd(pid as i32) {
        Ok(fd) => fd,
        Err(error) => {
            // 直属子进程尚未 wait，不可能发生 PID 回收；若已入组也终止全部后代。
            if let Some(group) = &group {
                if let Err(error) = group.kill() {
                    eprintln!("WARN process-native 启动确认失败后的整组终止未确认：{error:#}");
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("无法持有此运行的 pidfd");
        }
    };
    let stdout = Box::new(child.stdout.take().expect("stdout pipe configured"));
    let stderr = Box::new(child.stderr.take().expect("stderr pipe configured"));
    Ok(Spawned {
        process: super::Process::new(
            Process {
                child,
                leader,
                stdin,
                sid: pid as i32,
                stop_at: None,
                graceful_only: false,
                force: false,
                empty_scans: 0,
                group,
                group_stop_signalled: false,
            },
            config.limits.clone(),
        ),
        pid,
        stdout,
        stderr,
    })
}

impl Process {
    pub fn contained(&self) -> bool {
        self.group.is_some()
    }

    pub fn write_stdin(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stdin
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?
            .write(bytes)
    }

    pub fn request_stop(&mut self) {
        self.graceful_only = false;
        self.stop_at.get_or_insert_with(Instant::now);
    }

    pub fn begin_graceful_stop(&mut self) -> Result<super::Notification> {
        if !signal(&self.leader, libc::SIGINT).context("向原运行首进程发送 SIGINT 失败")?
        {
            return Ok(super::Notification::Unavailable(
                "原运行首进程已退出，无法发送 SIGINT".into(),
            ));
        }
        self.graceful_only = true;
        self.group_stop_signalled = true;
        self.stop_at.get_or_insert_with(Instant::now);
        Ok(super::Notification::Sent)
    }

    pub fn force_stop(&mut self) {
        self.force = true;
        self.stop_at.get_or_insert_with(Instant::now);
    }

    pub fn stopping(&self) -> bool {
        self.stop_at.is_some()
    }

    pub fn sample(&self) -> Result<(Option<u64>, ResourceSample)> {
        self.group
            .as_ref()
            .context("此运行沿旧启动路径启动，无法准确统计全进程树")?
            .sample()
    }

    pub fn poll(&mut self) -> Result<Option<Exit>> {
        if let Some(group) = &mut self.group {
            if group.populated()? {
                if let Some(start) = self.stop_at {
                    if self.force
                        || (!self.graceful_only && start.elapsed() >= Duration::from_millis(750))
                    {
                        // 原子整组终止，涵盖新建会话、派生及未被扫描到的后代。
                        group.kill()?;
                    } else if !self.group_stop_signalled {
                        signal(&self.leader, libc::SIGTERM).context("通知原运行首进程停止失败")?;
                        self.group_stop_signalled = true;
                    }
                }
                return Ok(None);
            }
            if !leader_exited(&self.leader)? {
                return Ok(None);
            }
            group.remove()?;
            return self.reap();
        }
        if self.stop_at.is_none() && !leader_exited(&self.leader)? {
            return Ok(None);
        }
        let signal_number = if self.force {
            Some(libc::SIGKILL)
        } else if self.graceful_only {
            None
        } else {
            self.stop_at.map(|start| {
                if start.elapsed() >= Duration::from_millis(750) {
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                }
            })
        };
        let mut live = false;
        for entry in fs::read_dir("/proc").context("无法核验 Linux 会话成员")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|value| value.parse::<i32>().ok()) else {
                continue;
            };
            let stat = entry.path().join("stat");
            let Some(before) = load_stat(&stat)? else {
                continue;
            };
            if before.session != self.sid || before.dead() {
                continue;
            }
            let fd = match pidfd(pid) {
                Ok(fd) => fd,
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
                Err(error) => return Err(error).context("无法打开 Linux 会话成员 pidfd"),
            };
            let Some(after) = load_stat(&stat)? else {
                continue;
            };
            if before.start_time != after.start_time || after.session != self.sid || after.dead() {
                continue;
            }
            // 未回收的直属会话首进程锚定 SID；信号只能发到两次核对之间打开的成员句柄。
            live = true;
            if let Some(number) = signal_number {
                signal(&fd, number).context("向已核验的 Linux 会话成员发送信号失败")?;
            }
        }
        if live || !leader_exited(&self.leader)? {
            self.empty_scans = 0;
            return Ok(None);
        }
        self.empty_scans = self.empty_scans.saturating_add(1);
        if self.empty_scans < 2 {
            return Ok(None);
        }
        self.reap()
    }

    fn reap(&mut self) -> Result<Option<Exit>> {
        let status = self.child.wait().context("无法读取直属子进程退出信息")?;
        Ok(Some(Exit {
            code: status.code().map(i64::from),
            signal: status.signal(),
        }))
    }
}

fn pidfd(pid: i32) -> io::Result<OwnedFd> {
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0_u32) };
    if raw < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(raw as i32) })
    }
}

fn signal(fd: &OwnedFd, number: i32) -> io::Result<bool> {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            number,
            std::ptr::null::<libc::siginfo_t>(),
            0_u32,
        )
    };
    if rc < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    Ok(rc == 0)
}

fn leader_exited(fd: &OwnedFd) -> io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut descriptor, 1, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(descriptor.revents & libc::POLLIN != 0)
}

struct Stat {
    state: u8,
    session: i32,
    start_time: u64,
}
impl Stat {
    fn dead(&self) -> bool {
        matches!(self.state, b'Z' | b'X' | b'x')
    }
}

fn load_stat(path: &Path) -> Result<Option<Stat>> {
    match fs::read(path) {
        Ok(raw) => parse_stat(&raw)
            .map(Some)
            .with_context(|| format!("无效的进程信息 {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Err(error)
            .with_context(|| format!("无法排除不可读进程 {} 属于此运行会话", path.display())),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn parse_stat(raw: &[u8]) -> Result<Stat> {
    let end = raw
        .iter()
        .rposition(|byte| *byte == b')')
        .context("缺少进程名结束标记")?;
    let fields = std::str::from_utf8(&raw[end + 1..])?
        .split_ascii_whitespace()
        .collect::<Vec<_>>();
    ensure!(fields.len() >= 20, "缺少会话或启动时间字段");
    Ok(Stat {
        state: *fields[0].as_bytes().first().context("缺少进程状态")?,
        session: fields[3].parse()?,
        start_time: fields[19].parse()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comm_with_brackets() {
        let stat =
            parse_stat(b"88 (has ) bracket) S 1 88 88 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 42").unwrap();
        assert_eq!(stat.session, 88);
        assert_eq!(stat.start_time, 42);
        assert!(!stat.dead());
    }
}
