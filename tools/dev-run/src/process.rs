use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Owner {
    pub pid: u32,
    started: u64,
    exe: PathBuf,
    pub port: Option<u16>,
}

#[cfg(target_os = "linux")]
fn identity(pid: u32) -> Result<Option<(u64, PathBuf)>> {
    fn started(path: &Path) -> Result<Option<u64>> {
        let stat = match std::fs::read(path.join("stat")) {
            Ok(stat) => String::from_utf8_lossy(&stat).into_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // comm 可能包含空格和括号；第 22 个字段是启动计时。
        let (_, fields) = stat.rsplit_once(')').context("无效进程状态")?;
        Ok(Some(
            fields
                .split_whitespace()
                .nth(19)
                .context("缺少进程启动计时")?
                .parse()?,
        ))
    }
    let path = PathBuf::from(format!("/proc/{pid}"));
    let Some(start) = started(&path)? else {
        return Ok(None);
    };
    let link = path.join("exe");
    let exe = match link.canonicalize() {
        Ok(exe) => exe,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            use std::os::unix::ffi::OsStrExt;
            let target = match link.read_link() {
                Ok(target) => target,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            // Linux 上删除正在运行的程序不会结束进程；继续按原路径和启动时间核验。
            let Some(original) = target.as_os_str().as_bytes().strip_suffix(b" (deleted)") else {
                return Ok(None);
            };
            PathBuf::from(std::ffi::OsStr::from_bytes(original))
        }
        Err(error) => return Err(error.into()),
    };
    Ok((started(&path)? == Some(start)).then_some((start, exe)))
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, STILL_ACTIVE},
        System::Threading::{
            GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    };

    pub struct Handle(pub HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub fn open(pid: u32, extra: u32) -> Result<Option<Handle>> {
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | extra, 0, pid) };
        if raw.is_null() {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return Ok(None);
            }
            return Err(error).context("无法打开目标进程句柄");
        }
        Ok(Some(Handle(raw)))
    }

    pub fn inspect(handle: &Handle) -> Result<Option<(u64, PathBuf)>> {
        let mut code = 0;
        if unsafe { GetExitCodeProcess(handle.0, &mut code) } == 0 {
            return Err(std::io::Error::last_os_error()).context("无法查询进程状态");
        }
        if code != STILL_ACTIVE as u32 {
            return Ok(None);
        }
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) }
            == 0
        {
            return Err(std::io::Error::last_os_error()).context("无法核对进程创建时间");
        }
        if exited.dwHighDateTime != 0 || exited.dwLowDateTime != 0 {
            return Ok(None);
        }
        let created = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        let mut path = vec![0; 32768];
        let mut len = path.len() as u32;
        if unsafe { QueryFullProcessImageNameW(handle.0, 0, path.as_mut_ptr(), &mut len) } == 0 {
            return Err(std::io::Error::last_os_error()).context("无法核对进程可执行文件");
        }
        let path = PathBuf::from(OsString::from_wide(&path[..len as usize]));
        match path.canonicalize() {
            Ok(path) => Ok(Some((created, path))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(windows)]
fn identity(pid: u32) -> Result<Option<(u64, PathBuf)>> {
    match win::open(pid, 0)? {
        Some(handle) => win::inspect(&handle),
        None => Ok(None),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn identity(_pid: u32) -> Result<Option<(u64, PathBuf)>> {
    bail!("开发工具目前只支持 Windows 与 Linux")
}

impl Owner {
    pub fn binary_path(&self) -> &Path {
        &self.exe
    }

    pub fn matches_binary(&self, path: &Path) -> Result<bool> {
        Ok(self.exe == path.canonicalize()?)
    }

    pub fn alive(&self) -> Result<bool> {
        Ok(identity(self.pid)?
            .is_some_and(|(started, exe)| started == self.started && exe == self.exe))
    }
}

pub fn detached(exe: &Path, state: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .current_dir(state)
        .env_remove(crate::release::SIGNING_KEY_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x00000008 | 0x00000200);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

pub fn launch(
    command: &mut Command,
    exe: &Path,
    port: Option<u16>,
    label: &str,
    mut ready: impl FnMut(u32) -> Result<()>,
) -> Result<Owner> {
    let exe = exe.canonicalize()?;
    let mut child = command
        .spawn()
        .with_context(|| format!("无法启动{label}"))?;
    let result = wait_ready(&mut child, &exe, port, label, &mut ready);
    if result.is_err() && child.try_wait().ok().flatten().is_none() {
        // 这里持有本次 spawn 的真实句柄，不能误停其他进程。
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn wait_ready(
    child: &mut Child,
    exe: &Path,
    port: Option<u16>,
    label: &str,
    ready: &mut impl FnMut(u32) -> Result<()>,
) -> Result<Owner> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("{label}在就绪前退出（{status}）；请查看状态目录日志");
        }
        if let Some((started, path)) = identity(child.id())?
            && path == exe
        {
            match ready(child.id()) {
                Ok(()) => {
                    return Ok(Owner {
                        pid: child.id(),
                        started,
                        exe: path,
                        port,
                    });
                }
                Err(error) if Instant::now() >= deadline => {
                    return Err(error).with_context(|| format!("{label}就绪校验失败"));
                }
                Err(_) => {}
            }
        }
        ensure!(Instant::now() < deadline, "无法验证{label}的进程身份");
        thread::sleep(Duration::from_millis(150));
    }
}

pub fn wait_stopped(owner: &Owner, label: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while owner.alive()? {
        ensure!(Instant::now() < deadline, "等待{label}退出超时；未强制停止");
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn stop_client(owner: &Owner) -> Result<()> {
    if !owner.alive()? {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // pidfd 固定目标，避免在身份核对与发送信号之间 PID 被回收。
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, owner.pid, 0) };
        if fd < 0 {
            if !owner.alive()? {
                return Ok(());
            }
            return Err(std::io::Error::last_os_error()).context("无法打开客户端 pidfd");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd.try_into()?) };
        if !owner.alive()? {
            return Ok(());
        }
        let status = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                libc::SIGTERM,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if status != 0 && owner.alive()? {
            return Err(std::io::Error::last_os_error()).context("无法停止开发客户端");
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{PROCESS_TERMINATE, TerminateProcess};
        let Some(handle) = win::open(owner.pid, PROCESS_TERMINATE)? else {
            return Ok(());
        };
        // 用同一句柄读取创建时间并终止进程，避免 PID 重用。
        if !win::inspect(&handle)?
            .is_some_and(|(start, path)| start == owner.started && path == owner.exe)
        {
            return Ok(());
        }
        if unsafe { TerminateProcess(handle.0, 0) } == 0 && owner.alive()? {
            return Err(std::io::Error::last_os_error()).context("无法停止开发客户端");
        }
    }
    wait_stopped(owner, "开发客户端")
}

pub fn port() -> Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

pub fn web_ready(port: u16) -> Result<()> {
    http_ready(port, "/health")
}

pub fn http_ready(port: u16, path: &str) -> Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_millis(500);
    let mut conn = TcpStream::connect_timeout(&addr, timeout).context("客户端尚未监听")?;
    conn.set_read_timeout(Some(timeout))?;
    conn.set_write_timeout(Some(timeout))?;
    write!(
        conn,
        "GET {path} HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let mut line = String::new();
    BufReader::new(conn).read_line(&mut line)?;
    ensure!(
        line.split_whitespace().nth(1) == Some("200"),
        "客户端健康检查未返回 200"
    );
    Ok(())
}

pub fn open_browser(url: &str) {
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(windows))]
    let mut command = Command::new("xdg-open");
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        let _ = command
            .env_remove(crate::release::SIGNING_KEY_ENV)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}
