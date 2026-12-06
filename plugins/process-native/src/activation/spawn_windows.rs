use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use uuid::Uuid;
use windows_sys::Win32::System::{
    JobObjects::IsProcessInJob,
    Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CreateProcessW, GetCurrentProcess,
        PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
    },
};

pub(in super::super) fn spawn(
    binary: &Path,
    state: &Path,
    node_id: Uuid,
    request: Uuid,
) -> Result<()> {
    let node_id = node_id.to_string();
    let request = request.to_string();
    let args = [
        OsStr::new("runner"),
        OsStr::new("--state"),
        state.as_os_str(),
        OsStr::new("--node-id"),
        OsStr::new(&node_id),
        OsStr::new("--dev-request"),
        OsStr::new(&request),
    ];
    let mut in_job = 0;
    // Runner 入口还会确认自己不在 Job 内；脱离失败不降级为继承。
    if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) } == 0 {
        return Err(io::Error::last_os_error()).context("无法核对 Worker 所在的 Windows Job");
    }
    start(binary, &args, None, in_job != 0).map(drop)
}

fn start(
    binary: &Path,
    args: &[&OsStr],
    cwd: Option<&Path>,
    breakaway: bool,
) -> Result<(OwnedHandle, OwnedHandle)> {
    let application = wide_nul(binary.as_os_str())?;
    let mut command = command_line(binary.as_os_str(), args)?;
    let cwd = cwd.map(|path| wide_nul(path.as_os_str())).transpose()?;
    let flags = CREATE_NO_WINDOW
        | if breakaway {
            CREATE_BREAKAWAY_FROM_JOB
        } else {
            0
        };
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: null_mut(),
        hStdOutput: null_mut(),
        hStdError: null_mut(),
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // 指定应用路径且禁止继承所有句柄；不将 Worker 或 Agent 的三条 IPC 管道留给 Runner。
    if unsafe {
        CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            flags,
            null(),
            cwd.as_ref().map_or(null(), |path| path.as_ptr()),
            &startup,
            &mut process,
        )
    } == 0
    {
        return Err(io::Error::last_os_error())
            .context("无法独立启动 Windows 原生进程 Runner；不会回退为继承宿主生命周期的进程");
    }
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(process.hProcess),
            OwnedHandle::from_raw_handle(process.hThread),
        )
    })
}

fn wide_nul(value: &OsStr) -> Result<Vec<u16>> {
    let mut units: Vec<_> = value.encode_wide().collect();
    ensure!(!units.contains(&0), "Windows 路径包含 NUL");
    units.push(0);
    Ok(units)
}

fn command_line(program: &OsStr, args: &[&OsStr]) -> Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut command = vec![QUOTE];
    // CRT 对 argv[0] 采用独立规则；为每个独立参数保留原始 UTF-16，包括非 Unicode 路径。
    for unit in program.encode_wide() {
        ensure!(
            unit != 0 && unit != QUOTE,
            "Windows 应用路径包含 NUL 或双引号"
        );
        command.push(unit);
    }
    command.push(QUOTE);
    for arg in args {
        command.extend([b' ' as u16, QUOTE]);
        let mut slashes = 0;
        for unit in arg.encode_wide() {
            ensure!(unit != 0, "Windows Runner 参数包含 NUL");
            if unit == SLASH {
                slashes += 1;
                continue;
            }
            command.extend(std::iter::repeat_n(
                SLASH,
                if unit == QUOTE {
                    slashes * 2 + 1
                } else {
                    slashes
                },
            ));
            command.push(unit);
            slashes = 0;
        }
        command.extend(std::iter::repeat_n(SLASH, slashes * 2));
        command.push(QUOTE);
    }
    command.push(0);
    ensure!(
        command.len() <= 32_767,
        "Windows Runner 命令行超过 32767 个 UTF-16 单元（含终止符）"
    );
    Ok(command)
}

#[cfg(test)]
mod tests;
