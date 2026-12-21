use super::*;
use crate::platform::Notification;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::DuplicateHandle,
    System::{Console::*, Pipes::PeekNamedPipe, SystemServices::JOB_OBJECT_QUERY},
};

mod input;
pub(super) use input::write_input;

// 查询句柄由 Runner 从原运行复制；不按外部传入的 PID 或 Job 名称重新认领目标。
fn inherit(source: &OwnedHandle, access: u32) -> Result<OwnedHandle> {
    let current = unsafe { GetCurrentProcess() };
    let mut handle = null_mut();
    check(
        unsafe { DuplicateHandle(current, raw(source), current, &mut handle, access, 1, 0) },
        "无法为控制台操作复制查询句柄",
    )?;
    Ok(owned(handle)?)
}

fn launch(
    process: &OwnedHandle,
    job: &OwnedHandle,
    input: Option<&OwnedHandle>,
) -> Result<(OwnedHandle, OwnedHandle)> {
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
    let handles = [
        raw(&writer),
        raw(&process),
        raw(&job),
        input.map_or(null_mut(), raw),
    ];
    let inherited = &handles[..3 + usize::from(input.is_some())];
    let attributes = Attributes::new(inherited)?;
    let exe = std::env::current_exe().context("无法定位本代 Runner")?;
    #[cfg(not(test))]
    let mut args = vec!["--interrupt-helper".into()];
    #[cfg(test)]
    let mut args = vec![
        "--ignored".into(),
        "--exact".into(),
        "platform::windows::interrupt::tests::sender".into(),
    ];
    args.extend(inherited[1..].iter().map(|h| (*h as usize).to_string()));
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
        "无法启动独立控制台辅助进程",
    )?;
    drop(owned(info.hThread)?);
    Ok((owned(info.hProcess)?, reader))
}

pub(super) fn send(process: &OwnedHandle, job: &OwnedHandle) -> Result<Notification> {
    let (helper, reader) = match launch(process, job, None) {
        Ok(handles) => handles,
        Err(error) => {
            return Ok(Notification::Unavailable(format!(
                "未发送 Ctrl+C：{error:#}"
            )));
        }
    };
    match wait(helper, reader, Duration::from_millis(1500))? {
        Reply::Sent => Ok(Notification::Sent),
        Reply::Refused(reason) => Ok(Notification::Unavailable(format!(
            "未发送 Ctrl+C：{reason}"
        ))),
        Reply::Events(_) => bail!("Ctrl+C 回执类型不匹配，请核对原运行"),
    }
}

enum Reply {
    Sent,
    Refused(String),
    Events(usize),
}

fn wait(helper: OwnedHandle, reader: OwnedHandle, limit: Duration) -> Result<Reply> {
    let waited = unsafe { WaitForSingleObject(raw(&helper), limit.as_millis().min(1500) as u32) };
    if waited != WAIT_OBJECT_0 {
        // 只清理发送端；通知有可能已经发出，不得重放或改为终止目标。
        check(
            unsafe { TerminateProcess(raw(&helper), 1) },
            "控制台辅助进程等待失败，清理未确认",
        )?;
        bail!("控制台辅助进程未按时返回（WaitForSingleObject={waited}），请核对原运行");
    }
    let mut code = 0;
    check(
        unsafe { GetExitCodeProcess(raw(&helper), &mut code) },
        "无法确认控制台操作结果",
    )?;
    match code {
        SENT => Ok(Reply::Sent),
        EVENTS..=MAX_EVENTS_CODE => Ok(Reply::Events((code - EVENTS) as usize)),
        REFUSED | UNKNOWN => {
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
                "无法读取控制台操作失败原因",
            )?;
            let reason = String::from_utf8_lossy(&data[..count as usize]);
            ensure!(code != UNKNOWN, "{reason}");
            Ok(Reply::Refused(reason.into_owned()))
        }
        _ => bail!("控制台辅助进程异常退出（退出码 {code}），请核对原运行"),
    }
}

const SENT: u32 = 0x43540001;
const REFUSED: u32 = 0x43540002;
const UNKNOWN: u32 = 0x43540003;
const EVENTS: u32 = 0x43550000;
const MAX_EVENTS_CODE: u32 = EVENTS + 4096 * 2;

pub fn interrupt_helper(args: impl Iterator<Item = std::ffi::OsString>) -> ! {
    let errors = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let mut failure = REFUSED;
    let code = match notify(args, &mut failure) {
        Ok(code) => code,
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
            failure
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

fn notify(args: impl Iterator<Item = std::ffi::OsString>, failure: &mut u32) -> Result<u32> {
    let mut handles = args.map(|arg| -> Result<HANDLE> {
        let value = arg
            .to_str()
            .context("控制台操作句柄无效")?
            .parse::<usize>()?;
        ensure!(value != 0 && value != usize::MAX, "控制台操作句柄无效");
        Ok(value as HANDLE)
    });
    let process = handles.next().context("缺少首进程查询句柄")??;
    let job = handles.next().context("缺少 Job 查询句柄")??;
    let keys = handles
        .next()
        .transpose()?
        .map(input::read_keys)
        .transpose()?;
    ensure!(handles.next().is_none(), "多余的控制台操作参数");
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
    // 先打开输入缓冲区，再做最后一次成员核对，避免打开设备期间目标已切换。
    let input = match keys {
        Some(keys) => Some((input::open()?, keys)),
        None => None,
    };
    // 句柄钉住原对象，附加后即使目标换了控制台，发送端也不会跟随它切换。
    ensure!(
        resources::live_member(job, process) && members()? == pids,
        "控制台成员已变化或原运行已退出"
    );
    if let Some((handle, keys)) = input {
        *failure = UNKNOWN;
        return input::inject(&handle, &keys);
    }
    check(
        unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) },
        "系统拒绝向原运行控制台发送 Ctrl+C",
    )?;
    Ok(SENT)
}

#[cfg(test)]
mod tests;
