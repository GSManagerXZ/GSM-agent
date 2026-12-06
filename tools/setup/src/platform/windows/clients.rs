use super::*;
use windows_sys::Win32::{
    Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{PROCESS_TERMINATE, TerminateProcess},
    },
};

pub(crate) fn stop_clients(executable: &Path) -> Result<()> {
    let expected = executable.canonicalize()?;
    let name = executable.file_name().context("调试客户端路径缺少文件名")?;
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    ensure!(
        snapshot != INVALID_HANDLE_VALUE,
        "无法枚举客户端进程：{}",
        io::Error::last_os_error()
    );
    let snapshot = Handle(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut next = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while next != 0 {
        let length = entry
            .szExeFile
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(entry.szExeFile.len());
        let image = OsString::from_wide(&entry.szExeFile[..length]);
        if image.eq_ignore_ascii_case(name) {
            stop_if_owned(entry.th32ProcessID, &expected).with_context(|| {
                format!("无法确认调试客户端 PID {} 已停止", entry.th32ProcessID)
            })?;
        }
        next = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    let error = io::Error::last_os_error();
    ensure!(
        error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32),
        "枚举客户端进程中断：{error}"
    );
    Ok(())
}

fn stop_if_owned(pid: u32, expected: &Path) -> Result<()> {
    let Some(original) = process(pid)? else {
        return Ok(());
    };
    if wait(original.0, Duration::ZERO)? {
        return Ok(());
    }
    let mut path = vec![0; 32768];
    let mut size = path.len() as u32;
    if unsafe { QueryFullProcessImageNameW(original.0, 0, path.as_mut_ptr(), &mut size) } == 0 {
        let error = io::Error::last_os_error();
        if wait(original.0, Duration::ZERO)? {
            return Ok(());
        }
        return Err(error).context("无法核对调试客户端映像路径");
    }
    let image = PathBuf::from(OsString::from_wide(&path[..size as usize]));
    if image.canonicalize()? != expected || wait(original.0, Duration::ZERO)? {
        return Ok(());
    }
    // 保留原句柄阻止 PID 回收；第二个句柄只为已核验的映像申请终止权限。
    let target = unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid) };
    if target.is_null() {
        let error = io::Error::last_os_error();
        if wait(original.0, Duration::ZERO)? {
            return Ok(());
        }
        return Err(error).context("没有权限停止本安装的调试客户端");
    }
    let target = Handle(target);
    if unsafe { TerminateProcess(target.0, 0) } == 0 {
        let error = io::Error::last_os_error();
        if !wait(target.0, Duration::ZERO)? {
            return Err(error).context("无法停止本安装的调试客户端");
        }
    }
    ensure!(wait(target.0, STOP_TIMEOUT)?, "等待调试客户端退出超时");
    Ok(())
}
