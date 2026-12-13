use super::{PlatformControl, PlatformSession};
use crate::model::{CreateSpec, ExitInfo};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::env;
use std::ffi::{CStr, OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

pub(super) fn inherited_environment(overrides: &[(&str, &OsStr)]) -> Result<Option<Vec<u16>>> {
    if overrides.is_empty() {
        return Ok(None);
    }
    let mut vars: Vec<_> = env::vars_os().collect();
    for &(name, value) in overrides {
        anyhow::ensure!(
            !name.is_empty() && !name.contains(['=', '\0']) && !value.encode_wide().any(|c| c == 0),
            "子进程环境变量无效"
        );
        vars.retain(|(key, _)| !key.eq_ignore_ascii_case(OsStr::new(name)));
        vars.push((name.into(), value.into()));
    }
    vars.sort_by_cached_key(|(key, _)| key.to_ascii_uppercase());
    let mut block = Vec::new();
    for (key, value) in vars {
        block.extend(key.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    Ok(Some(block))
}

#[test]
fn replaces_inherited_keys_without_case_duplicates() {
    let block = inherited_environment(&[
        ("Path", OsStr::new("old")),
        ("PATH", OsStr::new("jdk bin;old")),
        ("JAVA_HOME", OsStr::new("jdk home")),
    ])
    .unwrap()
    .unwrap();
    let text = String::from_utf16_lossy(&block);
    assert!(text.ends_with("\0\0"));
    assert_eq!(
        text.split('\0')
            .filter(|s| s.to_ascii_uppercase().starts_with("PATH="))
            .collect::<Vec<_>>(),
        ["PATH=jdk bin;old"]
    );
    assert!(text.contains("JAVA_HOME=jdk home\0"));
}

pub(super) fn spawn(spec: &CreateSpec, overrides: &[(&str, &OsStr)]) -> Result<PlatformSession> {
    spawn_with_environment(spec, inherited_environment(overrides)?.as_deref(), false)
}

pub(super) fn spawn_private(
    spec: &CreateSpec,
    environment: &BTreeMap<String, OsString>,
) -> Result<PlatformSession> {
    let mut block = Vec::new();
    for (name, value) in environment {
        anyhow::ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'),
            "私有控制台环境变量名无效"
        );
        anyhow::ensure!(
            !value.encode_wide().any(|unit| unit == 0),
            "私有控制台环境变量包含 NUL"
        );
        block.extend(name.encode_utf16());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    spawn_with_environment(spec, Some(&block), true)
}

fn spawn_with_environment(
    spec: &CreateSpec,
    environment: Option<&[u16]>,
    private: bool,
) -> Result<PlatformSession> {
    spec.validate()?;
    let mut in_job = 0;
    win32(
        unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) },
        "IsProcessInJob",
    )?;
    // 只有独立 Runner 必须比调用方活得久。私有会话继承外层 Job，
    // 仍须在恢复线程前成功绑定自己的 Job；系统不允许嵌套时启动失败。
    if in_job != 0 && !private {
        bail!("Windows PTY Runner 位于外部 Job 内，无法独立托管进程");
    }

    let cwd = spec.cwd.as_deref().map(std::path::absolute).transpose()?;
    let program = resolve_program(&spec.program, cwd.as_deref())?;
    let application = wide_nul(program.as_os_str());
    let mut command = command_line(OsStr::new(&spec.program), &spec.args)?;
    let cwd = cwd.as_deref().map(|path| wide_nul(path.as_os_str()));
    let size = dimensions(spec.cols, spec.rows)?;
    let conpty = ConPtyApi::load()?;
    let job = create_job()?;
    let (con_input, input) = pipe()?;
    let (output, con_output) = pipe()?;
    let mut hpc = 0;
    check_hresult(
        unsafe { (conpty.create)(size, raw(&con_input), raw(&con_output), 0, &mut hpc) },
        "CreatePseudoConsole",
    )?;
    let console = Console(hpc, conpty);
    // ConPTY 已复制它的端点；Runner 不得保留会阻止 EOF 的多余端点。
    drop(con_input);
    drop(con_output);

    let (process, pid) = match start_process(
        &application,
        &mut command,
        cwd.as_deref(),
        environment,
        &console,
        &job,
    ) {
        Ok(process) => process,
        Err(error) => {
            // 未启动输出线程；先断开管道，避免旧版 ConHost 同步关闭时等读端。
            drop(input);
            drop(output);
            drop(job);
            drop(console);
            return Err(error);
        }
    };
    let control = Arc::new(Control(Mutex::new(State {
        job: Some(job),
        console: Some(console),
        terminated: false,
    })));
    let waiter = Arc::clone(&control);
    Ok(PlatformSession {
        pid,
        reader: Box::new(File::from(output)),
        writer: Box::new(File::from(input)),
        control,
        wait: Box::new(move || waiter.wait(process)),
    })
}

fn resolve_program(program: &str, cwd: Option<&Path>) -> Result<PathBuf> {
    if program.contains('"') {
        bail!("Windows 程序路径不能包含双引号；参数应单独传递");
    }
    let program = Path::new(program);
    reject_batch(program)?;
    let cwd = match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => env::current_dir()?,
    };
    let explicit = program.file_name() != Some(program.as_os_str());
    let resolve = |path: PathBuf| -> Result<Option<PathBuf>> {
        let path = std::path::absolute(path)?;
        let mut candidate = path.clone();
        if candidate.extension().is_none() {
            candidate.set_extension("exe");
            if candidate.is_file() {
                return checked_executable(candidate).map(Some);
            }
        }
        if path.is_file() {
            return checked_executable(path).map(Some);
        }
        Ok(None)
    };
    if let Some(path) = resolve(cwd.join(program))? {
        return Ok(path);
    }
    if !explicit && let Some(path) = env::var_os("PATH") {
        for directory in env::split_paths(&path) {
            if let Some(path) = resolve(cwd.join(directory).join(program))? {
                return Ok(path);
            }
        }
    }
    Err(io::Error::from(io::ErrorKind::NotFound))
        .with_context(|| format!("找不到 Windows 程序 {program:?}"))
}

fn checked_executable(path: PathBuf) -> Result<PathBuf> {
    // 解析 NT 路径和符号链接后再判断，避免别名把原生启动意外变成脚本解释。
    let path = path
        .canonicalize()
        .with_context(|| format!("无法解析程序路径 {path:?}"))?;
    reject_batch(&path)?;
    create_process_path(path)
}

fn create_process_path(path: PathBuf) -> Result<PathBuf> {
    let Some(value) = path.to_str() else {
        return Ok(path);
    };
    if let Some(drive_path) = value.strip_prefix(r"\\?\") {
        let bytes = drive_path.as_bytes();
        if bytes.len() >= 3 && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') {
            if drive_path.encode_utf16().count() < 260 {
                return Ok(PathBuf::from(drive_path));
            }
        }
        if let Some(unc_path) = drive_path.strip_prefix("UNC\\") {
            let conventional = format!(r"\\{unc_path}");
            if conventional.encode_utf16().count() < 260 {
                return Ok(PathBuf::from(conventional));
            }
        }
    }
    Ok(path)
}

fn reject_batch(path: &Path) -> Result<()> {
    if let Some(name) = path.file_name() {
        let name = name.to_string_lossy();
        let name = name
            .split(':')
            .next()
            .unwrap_or_default()
            .trim_end_matches([' ', '.']);
        if Path::new(name).extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
        }) {
            bail!("不能直接启动 Windows 批处理文件；需要时请显式指定 cmd.exe");
        }
    }
    Ok(())
}

fn wide_nul(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn command_line(program: &OsStr, args: &[String]) -> Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    let mut line = vec![QUOTE];
    // CRT 对 argv[0] 使用独立规则；合法程序路径本身不含引号。
    line.extend(program.encode_wide());
    line.push(QUOTE);
    for arg in args {
        line.push(b' ' as u16);
        push_argument(&mut line, arg);
    }
    line.push(0);
    if line.len() > 32_767 {
        bail!("Windows 命令行超过 32767 个 UTF-16 单元（含终止符）");
    }
    Ok(line)
}

fn push_argument(line: &mut Vec<u16>, arg: &str) {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        line.extend(arg.encode_utf16());
        return;
    }
    line.push(QUOTE);
    let mut slashes = 0;
    for unit in arg.encode_utf16() {
        if unit == SLASH {
            slashes += 1;
            continue;
        }
        line.extend(std::iter::repeat_n(
            SLASH,
            if unit == QUOTE {
                slashes * 2 + 1
            } else {
                slashes
            },
        ));
        line.push(unit);
        slashes = 0;
    }
    line.extend(std::iter::repeat_n(SLASH, slashes * 2));
    line.push(QUOTE);
}

fn pipe() -> Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (null_mut(), null_mut());
    win32(
        unsafe { CreatePipe(&mut read, &mut write, null(), 0) },
        "CreatePipe",
    )?;
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        )
    })
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}

fn create_job() -> Result<OwnedHandle> {
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(last_error("CreateJobObjectW"));
    }
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    win32(
        unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        },
        "SetInformationJobObject",
    )?;
    Ok(job)
}

type RawProc = unsafe extern "system" fn() -> isize;
type CreateConsole = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type ResizeConsole = unsafe extern "system" fn(HPCON, COORD) -> i32;
type CloseConsole = unsafe extern "system" fn(HPCON);

struct ConPtyApi {
    create: CreateConsole,
    resize: ResizeConsole,
    close: CloseConsole,
}

impl ConPtyApi {
    fn load() -> Result<Self> {
        // 只在启动 PTY 时解析；否则普通模式在没有 ConPTY 的系统上会因导入缺失而无法启动。
        let kernel32 = unsafe { GetModuleHandleA(c"kernel32.dll".as_ptr().cast()) };
        if kernel32.is_null() {
            return Err(last_error("GetModuleHandleA(kernel32.dll)"));
        }
        unsafe {
            Self::resolve(|name| {
                GetProcAddress(kernel32, name.as_ptr().cast()).ok_or_else(io::Error::last_os_error)
            })
        }
    }

    // lookup 返回的地址必须与名称对应的 Win32 签名匹配，并在使用期间有效。
    unsafe fn resolve(mut lookup: impl FnMut(&CStr) -> io::Result<RawProc>) -> Result<Self> {
        let mut symbol = |name: &CStr| {
            lookup(name).with_context(|| {
                format!(
                    "当前 Windows 不支持 ConPTY：缺少 {}",
                    name.to_string_lossy()
                )
            })
        };
        // kernel32 在进程生命周期内保持加载，函数签名与 Win32 声明一致。
        Ok(Self {
            create: unsafe {
                std::mem::transmute::<RawProc, CreateConsole>(symbol(c"CreatePseudoConsole")?)
            },
            resize: unsafe {
                std::mem::transmute::<RawProc, ResizeConsole>(symbol(c"ResizePseudoConsole")?)
            },
            close: unsafe {
                std::mem::transmute::<RawProc, CloseConsole>(symbol(c"ClosePseudoConsole")?)
            },
        })
    }
}

struct Console(HPCON, ConPtyApi);

impl Drop for Console {
    fn drop(&mut self) {
        unsafe { (self.1.close)(self.0) };
    }
}

struct Attributes {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<usize>,
}

impl Attributes {
    fn new(console: &Console) -> Result<Self> {
        let mut bytes = 0;
        // 第一次调用只探测缓冲区长度；ERROR_INSUFFICIENT_BUFFER 是预期结果。
        let rc = unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        let error = io::Error::last_os_error();
        if rc != 0 || bytes == 0 || error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error).context("InitializeProcThreadAttributeList（查询长度）");
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast::<c_void>();
        win32(
            unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) },
            "InitializeProcThreadAttributeList",
        )?;
        let attributes = Self {
            list,
            _storage: storage,
        };
        // 此属性接收 HPCON 值本身，不是 HPCON 变量的地址。
        win32(
            unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    console.0 as *const c_void,
                    size_of::<HPCON>(),
                    null_mut(),
                    null(),
                )
            },
            "UpdateProcThreadAttribute(PSEUDOCONSOLE)",
        )?;
        Ok(attributes)
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

struct PendingProcess(Option<OwnedHandle>);

impl Drop for PendingProcess {
    fn drop(&mut self) {
        if let Some(process) = &self.0 {
            // Job 分配失败时，挂起的进程还不受 KILL_ON_JOB_CLOSE 保护。
            unsafe { TerminateProcess(raw(process), 1) };
        }
    }
}

fn start_process(
    application: &[u16],
    command: &mut [u16],
    cwd: Option<&[u16]>,
    environment: Option<&[u16]>,
    console: &Console,
    job: &OwnedHandle,
) -> Result<(OwnedHandle, u32)> {
    let attributes = Attributes::new(console)?;
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // 即使禁用句柄继承，Windows 也可能复制 Runner 重定向的标准句柄。
    // 显式指定三个空句柄，让 ConPTY 初始化子进程的标准 I/O。
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.lpAttributeList = attributes.list;
    let mut flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED;
    if environment.is_some() {
        flags |= CREATE_UNICODE_ENVIRONMENT;
    }
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    win32(
        unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                0,
                flags,
                environment.map_or(null(), |block| block.as_ptr().cast::<c_void>()),
                cwd.map_or(null(), |cwd| cwd.as_ptr()),
                &startup.StartupInfo,
                &mut info,
            )
        },
        "CreateProcessW",
    )?;
    let mut pending = PendingProcess(Some(unsafe { OwnedHandle::from_raw_handle(info.hProcess) }));
    let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
    win32(
        unsafe { AssignProcessToJobObject(raw(job), info.hProcess) },
        "AssignProcessToJobObject",
    )?;
    match unsafe { ResumeThread(raw(&thread)) } {
        1 => Ok((
            pending.0.take().expect("pending process owns handle"),
            info.dwProcessId,
        )),
        u32::MAX => Err(last_error("ResumeThread")),
        count => bail!("ResumeThread 返回异常的原挂起计数 {count}"),
    }
}

struct Control(Mutex<State>);

struct State {
    // 自动析构时先关 Job，再关闭控制台。
    job: Option<OwnedHandle>,
    console: Option<Console>,
    terminated: bool,
}

impl Control {
    fn wait(&self, process: OwnedHandle) -> Result<ExitInfo> {
        let result = wait_process(&process);
        let (job_result, job, console) = {
            let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
            // 主进程自然退出后也不能遗留该会话的子进程。
            let job_result = state.terminate_job();
            (job_result, state.job.take(), state.console.take())
        };
        let members = job.as_ref().map(wait_job_empty).transpose();
        drop(job);
        // 关闭可能同步写出剩余终端数据；必须让独立输出线程继续读到 EOF。
        // 不在持锁期间关闭，也不要求输入线程先完成可能阻塞的写入。
        drop(console);
        let code = result?;
        job_result?;
        members?;
        Ok(ExitInfo {
            code: Some(code),
            signal: None,
            stopped: false,
        })
    }
}

impl State {
    fn terminate_job(&mut self) -> Result<()> {
        if let Some(job) = &self.job
            && !self.terminated
        {
            win32(
                unsafe { TerminateJobObject(raw(job), 1) },
                "TerminateJobObject",
            )?;
            self.terminated = true;
        }
        Ok(())
    }
}

impl PlatformControl for Control {
    fn resize(&self, cols: u16, rows: u16) -> Result<(u16, u16)> {
        let size = dimensions(cols, rows)?;
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let console = state.console.as_ref().context("Windows 伪控制台已关闭")?;
        check_hresult(
            unsafe { (console.1.resize)(console.0, size) },
            "ResizePseudoConsole",
        )?;
        Ok((cols, rows))
    }

    fn kill(&self) -> Result<()> {
        self.kill_now()
    }

    fn kill_now(&self) -> Result<()> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .terminate_job()
    }
}

fn wait_job_empty(job: &OwnedHandle) -> Result<()> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        win32(
            unsafe {
                QueryInformationJobObject(
                    raw(job),
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    null_mut(),
                )
            },
            "QueryInformationJobObject",
        )?;
        if info.ActiveProcesses == 0 {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "未能确认原 Windows PTY Job 已清空"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_process(process: &OwnedHandle) -> Result<i32> {
    match unsafe { WaitForSingleObject(raw(process), INFINITE) } {
        WAIT_OBJECT_0 => {}
        WAIT_FAILED => return Err(last_error("WaitForSingleObject")),
        status => bail!("WaitForSingleObject 返回异常状态 {status:#x}"),
    }
    let mut code = 0;
    win32(
        unsafe { GetExitCodeProcess(raw(process), &mut code) },
        "GetExitCodeProcess",
    )?;
    Ok(code as i32)
}

fn dimensions(cols: u16, rows: u16) -> Result<COORD> {
    if cols == 0 || rows == 0 {
        bail!("Windows 伪控制台的行列必须大于 0");
    }
    Ok(COORD {
        X: i16::try_from(cols)?,
        Y: i16::try_from(rows)?,
    })
}

fn check_hresult(status: i32, operation: &str) -> Result<()> {
    if status < 0 {
        bail!("{operation} 失败（HRESULT 0x{:08X}）", status as u32);
    }
    Ok(())
}

fn last_error(operation: &str) -> anyhow::Error {
    anyhow::Error::new(io::Error::last_os_error()).context(operation.to_owned())
}

fn win32(success: i32, operation: &str) -> Result<()> {
    if success == 0 {
        return Err(last_error(operation));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conpty_loader_names_each_missing_symbol() {
        unsafe extern "system" fn create(
            _: COORD,
            _: HANDLE,
            _: HANDLE,
            _: u32,
            _: *mut HPCON,
        ) -> i32 {
            0
        }
        unsafe extern "system" fn resize(_: HPCON, _: COORD) -> i32 {
            0
        }
        unsafe extern "system" fn close(_: HPCON) {}

        let symbols = unsafe {
            [
                (
                    c"CreatePseudoConsole",
                    std::mem::transmute::<CreateConsole, RawProc>(create),
                ),
                (
                    c"ResizePseudoConsole",
                    std::mem::transmute::<ResizeConsole, RawProc>(resize),
                ),
                (
                    c"ClosePseudoConsole",
                    std::mem::transmute::<CloseConsole, RawProc>(close),
                ),
            ]
        };
        for (missing, _) in symbols {
            let result = unsafe {
                ConPtyApi::resolve(|name| {
                    symbols
                        .iter()
                        .find_map(|&(symbol, proc)| {
                            (symbol == name && symbol != missing).then_some(proc)
                        })
                        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                })
            };
            let error = result
                .err()
                .expect("missing symbol must fail PTY initialization");
            assert!(error.to_string().contains(missing.to_str().unwrap()));
        }
    }

    #[test]
    fn crt_command_line_keeps_arguments_and_metacharacters_separate() {
        let args = [
            "",
            "ordinary",
            "a b",
            "a\tb",
            "x\"y",
            r#"a\"b"#,
            r"x y\",
            "&|^%PATH%!<>",
        ]
        .map(str::to_owned);
        let line = command_line(OsStr::new(r"C:\space dir\run.exe"), &args).unwrap();
        let expected = concat!(
            r#""C:\space dir\run.exe" "" ordinary "a b" "#,
            "\"a\tb\"",
            r#" "x\"y" "a\\\"b" "x y\\" &|^%PATH%!<>"#,
            "\0",
        );
        assert_eq!(String::from_utf16(&line).unwrap(), expected);
    }

    #[test]
    fn create_process_path_normalizes_extended_dos_and_unc_paths() {
        assert_eq!(
            create_process_path(PathBuf::from(
                r"\\?\C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
            ))
            .unwrap(),
            PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
        );
        assert_eq!(
            create_process_path(PathBuf::from(r"\\?\UNC\server\share\worker.exe")).unwrap(),
            PathBuf::from(r"\\server\share\worker.exe")
        );
        assert_eq!(
            create_process_path(PathBuf::from(r"\\?\Volume{abc}\worker.exe")).unwrap(),
            PathBuf::from(r"\\?\Volume{abc}\worker.exe")
        );
        let long_path = PathBuf::from(format!(r"\\?\C:\{}", "x".repeat(260)));
        assert_eq!(create_process_path(long_path.clone()).unwrap(), long_path);
    }

    #[test]
    fn batch_paths_are_rejected_without_disabling_explicit_shells() {
        for name in ["test.bat", "test.CmD. ", r"C:\test dir\test.BAT::$DATA"] {
            assert!(reject_batch(Path::new(name)).is_err(), "{name}");
        }
        for name in ["cmd.exe", "pwsh", "test.cmd.exe", r"C:\dir.cmd\test.exe"] {
            assert!(reject_batch(Path::new(name)).is_ok(), "{name}");
        }
    }

    #[test]
    fn command_line_limit_includes_the_nul_terminator() {
        assert!(command_line(OsStr::new("p"), &["a".repeat(32_762)]).is_ok());
        assert!(command_line(OsStr::new("p"), &["a".repeat(32_763)]).is_err());
    }
}
