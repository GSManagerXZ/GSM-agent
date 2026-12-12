use super::*;
use crate::platform::Notification;
use windows_sys::Win32::{
    Foundation::DuplicateHandle,
    System::{Console::*, Pipes::PeekNamedPipe, SystemServices::JOB_OBJECT_QUERY},
};

// 查询句柄由 Runner 从原运行复制；不按外部传入的 PID 或 Job 名称重新认领目标。
fn inherit(source: &OwnedHandle, access: u32) -> Result<OwnedHandle> {
    let current = unsafe { GetCurrentProcess() };
    let mut handle = null_mut();
    check(
        unsafe { DuplicateHandle(current, raw(source), current, &mut handle, access, 1, 0) },
        "无法为 Ctrl+C 通知复制查询句柄",
    )?;
    Ok(owned(handle)?)
}

fn launch(process: &OwnedHandle, job: &OwnedHandle) -> Result<(OwnedHandle, OwnedHandle)> {
    let process = inherit(
        process,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
    )?;
    let job = inherit(job, JOB_OBJECT_QUERY)?;
    let (reader, writer) = pipe(
        &SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            bInheritHandle: 1,
            ..Default::default()
        },
        false,
    )?;
    let mut handles = [raw(&process), raw(&job), raw(&writer)];
    let attributes = Attributes::new(&mut handles)?;
    let exe = std::env::current_exe().context("无法定位本代 Runner")?;
    #[cfg(not(test))]
    let mut args = vec!["--interrupt-helper".into()];
    #[cfg(test)]
    let mut args = vec![
        "--ignored".into(),
        "--exact".into(),
        "platform::windows::interrupt::tests::sender".into(),
    ];
    args.extend(handles[..2].iter().map(|h| (*h as usize).to_string()));
    let mut command = command_line(exe.as_os_str(), &args)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdError = raw(&writer);
    startup.lpAttributeList = attributes.raw();
    let mut info = PROCESS_INFORMATION::default();
    check(
        unsafe {
            CreateProcessW(
                wide(exe.as_os_str()).as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &startup.StartupInfo,
                &mut info,
            )
        },
        "无法启动独立 Ctrl+C 通知进程",
    )?;
    drop(owned(info.hThread)?);
    Ok((owned(info.hProcess)?, reader))
}

pub(super) fn send(process: &OwnedHandle, job: &OwnedHandle) -> Result<Notification> {
    let (helper, reader) = match launch(process, job) {
        Ok(handles) => handles,
        Err(error) => {
            return Ok(Notification::Unavailable(format!(
                "未发送 Ctrl+C：{error:#}"
            )));
        }
    };
    let waited = unsafe { WaitForSingleObject(raw(&helper), 1500) };
    if waited != WAIT_OBJECT_0 {
        // 只清理发送端；通知有可能已经发出，不得重放或改为终止目标。
        check(
            unsafe { TerminateProcess(raw(&helper), 1) },
            "Ctrl+C 通知进程等待失败，清理未确认",
        )?;
        bail!("Ctrl+C 通知进程未按时返回（WaitForSingleObject={waited}），请核对原运行");
    }
    let mut code = 0;
    check(
        unsafe { GetExitCodeProcess(raw(&helper), &mut code) },
        "无法确认 Ctrl+C 通知结果",
    )?;
    match code {
        SENT => Ok(Notification::Sent),
        REFUSED => {
            let mut data = [0; 1024];
            let mut count = 0;
            check(
                unsafe {
                    PeekNamedPipe(
                        raw(&reader),
                        data.as_mut_ptr().cast(),
                        data.len() as u32,
                        &mut count,
                        null_mut(),
                        null_mut(),
                    )
                },
                "无法读取 Ctrl+C 通知失败原因",
            )?;
            let reason = String::from_utf8_lossy(&data[..count as usize]);
            Ok(Notification::Unavailable(format!(
                "未发送 Ctrl+C：{reason}"
            )))
        }
        _ => bail!("Ctrl+C 通知进程异常退出（退出码 {code}），请核对原运行"),
    }
}

const SENT: u32 = 0x43540001;
const REFUSED: u32 = 0x43540002;

pub fn interrupt_helper(args: impl Iterator<Item = std::ffi::OsString>) -> ! {
    let errors = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let code = match notify(args) {
        Ok(()) => SENT,
        Err(error) => {
            let message = format!("{error:#}");
            let mut written = 0;
            unsafe {
                WriteFile(
                    errors,
                    message.as_ptr(),
                    message.len().min(1024) as u32,
                    &mut written,
                    null_mut(),
                )
            };
            REFUSED
        }
    };
    std::process::exit(code as i32)
}

fn members() -> Result<Vec<u32>> {
    let mut pids = vec![0; 32];
    loop {
        let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) } as usize;
        if count == 0 {
            return Err(io::Error::last_os_error()).context("无法核实控制台成员");
        }
        if count <= pids.len() {
            pids.truncate(count);
            pids.sort_unstable();
            return Ok(pids);
        }
        pids.resize(count, 0);
    }
}

fn notify(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
    let mut handle = || -> Result<HANDLE> {
        let arg = args.next().context("缺少通知查询句柄")?;
        let value = arg.to_str().context("通知查询句柄无效")?.parse::<usize>()?;
        ensure!(value != 0 && value != usize::MAX, "通知查询句柄无效");
        Ok(value as HANDLE)
    };
    let process = handle()?;
    let job = handle()?;
    ensure!(args.next().is_none(), "多余的通知参数");
    ensure!(
        resources::live_member(job, process),
        "首进程已结束或不属于原 Job"
    );
    let pid = unsafe { GetProcessId(process) };
    ensure!(pid != 0, "无法核实原运行首进程标识");
    check(
        unsafe { AttachConsole(pid) },
        "无法附加原运行控制台，程序可能没有控制台或已脱离",
    )?;
    // AttachConsole 会重置处理器；只能在附加后让这个短命进程忽略自身的通知。
    check(
        unsafe { SetConsoleCtrlHandler(None, 1) },
        "无法隔离发送端的 Ctrl+C 处理",
    )?;
    let pids = members()?;
    ensure!(
        pids.contains(&pid) && pids.contains(&std::process::id()),
        "控制台不再属于原运行"
    );
    let mut held = Vec::new();
    for &other in &pids {
        if other == pid || other == std::process::id() {
            continue;
        }
        let member = owned(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                other,
            )
        })
        .context("无法核实控制台进程归属")?;
        ensure!(
            resources::live_member(job, raw(&member)),
            "控制台包含原 Job 以外的进程或成员已退出"
        );
        held.push(member);
    }
    // 句柄钉住原对象，附加后即使目标换了控制台，发送端也不会跟随它切换。
    ensure!(
        resources::live_member(job, process) && members()? == pids,
        "控制台成员已变化或原运行已退出"
    );
    check(
        unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) },
        "系统拒绝向原运行控制台发送 Ctrl+C",
    )
}

#[cfg(test)]
mod tests;
