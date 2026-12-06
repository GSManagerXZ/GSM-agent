use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub(crate) fn stop_clients(executable: &Path) -> Result<()> {
    let expected = executable.canonicalize()?;
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let image = entry.path().join("exe");
        if owns_image(&image, &expected)? {
            stop_if_owned(pid, &image, &expected)
                .with_context(|| format!("无法确认调试客户端 PID {pid} 已停止"))?;
        }
    }
    Ok(())
}

fn owns_image(image: &Path, expected: &Path) -> Result<bool> {
    match fs::read_link(image) {
        Ok(path) => Ok(path == expected
            || path.as_os_str().as_bytes().strip_suffix(b" (deleted)")
                == Some(expected.as_os_str().as_bytes())),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).context("无法核对进程映像路径"),
    }
}

fn stop_if_owned(pid: u32, image: &Path, expected: &Path) -> Result<()> {
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if raw < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(error).context("无法打开调试客户端的 pidfd");
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    if !owns_image(image, expected)? {
        return Ok(());
    }
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("无法向调试客户端发送停止信号");
        }
    }
    let mut event = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let timeout = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as i32;
        let result = unsafe { libc::poll(&mut event, 1, timeout) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted && timeout > 0 {
                continue;
            }
            return Err(error).context("无法等待调试客户端退出");
        }
        ensure!(
            result > 0 && event.revents & (libc::POLLIN | libc::POLLHUP) != 0,
            "未确认调试客户端在时限内退出"
        );
        return Ok(());
    }
}
