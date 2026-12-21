mod interrupt;
mod resources;
pub use interrupt::interrupt_helper;
pub use resources::Resources;

use super::{Exit, Spawned, StdinWrite, candidates, cwd};
use crate::model::Config;
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::resource::ResourceSample;
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{
        ERROR_PIPE_CONNECTED, GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        SetHandleInformation, WAIT_OBJECT_0,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT, WriteFile,
    },
    System::{
        JobObjects::*,
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, CreatePipe, GetNamedPipeClientProcessId,
            PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS,
        },
        Threading::*,
    },
};

pub struct Process {
    process: OwnedHandle,
    job: OwnedHandle,
    stop_input: Option<OwnedHandle>,
    console_input: bool,
    stop_on_stdin_eof: bool,
    notified: bool,
    force: bool,
    terminated: bool,
}

fn affinity_mask(cores: &[u16]) -> Result<usize> {
    cores.iter().try_fold(0usize, |mask, &core| {
        let bit = 1usize
            .checked_shl(u32::from(core))
            .context("CPU 编号超出 Windows 单组掩码范围")?;
        Ok(mask | bit)
    })
}

fn process_affinity(process: HANDLE) -> Result<usize> {
    let (mut mask, mut system) = (0, 0);
    check(
        unsafe { GetProcessAffinityMask(process, &mut mask, &mut system) },
        "无法查询 Windows 进程 CPU 亲和性",
    )?;
    Ok(mask)
}

pub fn verify_cpu_cores(cores: &[u16]) -> Result<()> {
    ensure!(
        unsafe { GetActiveProcessorGroupCount() } == 1,
        "Windows CPU 绑定只支持单处理器组；请解除绑定后重试"
    );
    let mask = affinity_mask(cores)?;
    let available = process_affinity(unsafe { GetCurrentProcess() })?;
    ensure!(
        mask != 0 && available & mask == mask,
        "请求的 CPU 不在 Windows Runner 可用集合内，请检查编号后重试"
    );
    Ok(())
}

pub fn spawn(
    config: &Config,
    default_dir: &Path,
    resources: &Resources,
    run: Uuid,
) -> Result<Spawned> {
    let mut in_job = 0;
    check(
        unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) },
        "无法查询 Runner 的 Windows Job",
    )?;
    ensure!(in_job == 0, "原生 Runner 位于外部 Job，不能创建独立进程树");
    spawn_isolated(config, default_dir, resources, run)
}

fn spawn_isolated(
    config: &Config,
    default_dir: &Path,
    resources: &Resources,
    run: Uuid,
) -> Result<Spawned> {
    let directory = cwd(config, default_dir)?;
    let java = config.java(default_dir)?;
    let requested = java.as_ref().map(|j| j.program(&config.program));
    let environment = match java.as_ref() {
        Some(j) => gsm_pty_runtime::Session::inherited_environment(&j.overrides())?,
        None => None,
    };
    let program = resolve(
        requested.as_deref().unwrap_or(Path::new(&config.program)),
        &directory,
    )?;
    let application = wide(program.as_os_str());
    let directory = wide(win32_path(directory).as_os_str());
    let mut command = command_line(OsStr::new(&config.program), &config.args)?;
    let job = owned(unsafe { CreateJobObjectW(null(), null()) }).context("无法创建进程树 Job")?;
    let affinity = config.cpu_cores.as_deref().map(affinity_mask).transpose()?;
    resources.configure(raw(&job), &config.limits, affinity)?;
    let access = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let console_input = !config.stop_on_stdin_eof && uses_console_input(&program, &config.args)?;
    let (input, stop_input) = if console_input {
        // GUI 程序自行 AllocConsole 时只替换空 stdin，两个输出管道仍按原样继承。
        (None, None)
    } else if config.managed_stdin == Some(true) {
        let (reader, writer) = managed_pipe(&access, run)?;
        (Some(reader), Some(writer))
    } else if config.stop_on_stdin_eof {
        let (reader, writer) = pipe(&access, true)?;
        (Some(reader), Some(writer))
    } else {
        (
            Some(
                owned(unsafe {
                    CreateFileW(
                        wide(OsStr::new("NUL")).as_ptr(),
                        GENERIC_READ,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        &access,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        null_mut(),
                    )
                })
                .context("无法打开空标准输入")?,
            ),
            None,
        )
    };
    let (output, stdout) = pipe(&access, false)?;
    let (errors, stderr) = pipe(&access, false)?;
    let handles = [
        input.as_ref().map_or(null_mut(), raw),
        raw(&stdout),
        raw(&stderr),
    ];
    let attributes = Attributes::new(&handles[usize::from(console_input)..])?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    let console = if config.stop_on_stdin_eof {
        CREATE_NO_WINDOW
    } else {
        // CTRL_C_EVENT 不能按进程组定向。每次运行独占隐藏控制台。
        startup.StartupInfo.dwFlags |= STARTF_USESHOWWINDOW;
        startup.StartupInfo.wShowWindow = 0; // SW_HIDE
        CREATE_NEW_CONSOLE
    };
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attributes.raw();
    let mut info = PROCESS_INFORMATION::default();
    check(
        unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED
                    | console
                    | EXTENDED_STARTUPINFO_PRESENT
                    | if environment.is_some() {
                        CREATE_UNICODE_ENVIRONMENT
                    } else {
                        0
                    },
                environment.as_ref().map_or(null(), |v| v.as_ptr().cast()),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        },
        "无法启动 Windows 程序",
    )?;
    let process = owned(info.hProcess)?;
    let thread = owned(info.hThread)?;
    let result = (|| {
        check(
            unsafe { AssignProcessToJobObject(raw(&job), raw(&process)) },
            "无法将暂停的进程加入独立 Job",
        )?;
        if let Some(mask) = affinity {
            ensure!(
                process_affinity(raw(&process))? == mask,
                "Windows 子进程未确认请求的 CPU 绑定，未恢复运行"
            );
        }
        if unsafe { ResumeThread(raw(&thread)) } != 1 {
            return Err(io::Error::last_os_error()).context("无法恢复已入组的进程");
        }
        Ok(())
    })();
    if let Err(error) = result {
        unsafe {
            TerminateProcess(raw(&process), 1);
            WaitForSingleObject(raw(&process), 5000);
        }
        return Err(error);
    }
    Ok(Spawned {
        process: super::Process::new(
            Process {
                process,
                job,
                stop_input,
                console_input: console_input && config.managed_stdin == Some(true),
                stop_on_stdin_eof: config.stop_on_stdin_eof,
                notified: false,
                force: false,
                terminated: false,
            },
            config.limits.clone(),
        ),
        pid: info.dwProcessId,
        stdout: Box::new(File::from(output)),
        stderr: Box::new(File::from(errors)),
    })
}

impl Process {
    pub fn request_stop(&mut self) {
        // 旧调用的行为保持不变；新面板用单独的正常停止动作。
        self.force_stop();
    }

    pub fn begin_graceful_stop(&mut self) -> Result<super::Notification> {
        if self.stop_on_stdin_eof {
            self.notified |= self.stop_input.take().is_some();
            if !self.notified {
                return Ok(super::Notification::Unavailable(
                    "标准输入写端不可用，未发送 EOF".into(),
                ));
            }
            return Ok(super::Notification::Sent);
        }
        let result = interrupt::send(&self.process, &self.job)?;
        self.notified |= matches!(result, super::Notification::Sent);
        Ok(result)
    }

    pub fn write_stdin(
        &mut self,
        bytes: &[u8],
        deadline: std::time::Instant,
    ) -> io::Result<StdinWrite> {
        if self.console_input {
            return interrupt::write_input(&self.process, &self.job, bytes, deadline);
        }
        let handle = self
            .stop_input
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        write_pipe(handle, bytes).map(StdinWrite::Bytes)
    }

    pub fn force_stop(&mut self) {
        self.force = true;
    }

    pub fn stopping(&self) -> bool {
        self.force || self.notified
    }

    pub fn sample(&self) -> Result<(Option<u64>, ResourceSample)> {
        resources::sample(raw(&self.job))
    }

    pub fn poll(&mut self) -> Result<Option<Exit>> {
        let info = resources::accounting(raw(&self.job))?;
        if info.ActiveProcesses != 0 {
            if self.force && !self.terminated {
                check(
                    unsafe { TerminateJobObject(raw(&self.job), 1) },
                    "无法终止 Windows 进程树",
                )?;
                self.terminated = true;
            }
            return Ok(None);
        }
        let waited = unsafe { WaitForSingleObject(raw(&self.process), 0) };
        ensure!(
            waited == WAIT_OBJECT_0,
            "Windows Job 已空但首进程退出尚未确认（WaitForSingleObject={waited}）"
        );
        let mut code = 0;
        check(
            unsafe { GetExitCodeProcess(raw(&self.process), &mut code) },
            "无法读取进程退出码",
        )?;
        Ok(Some(Exit {
            code: Some(i64::from(code)),
            signal: None,
        }))
    }
}

fn uses_console_input(program: &Path, args: &[String]) -> Result<bool> {
    if !program
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("srcds.exe"))
        && !args.iter().any(|arg| arg.eq_ignore_ascii_case("-console"))
    {
        return Ok(false);
    }
    // PE32 和 PE32+ 的 Subsystem 均在可选头偏移 68；普通 CUI 程序继续使用管道。
    let mut file =
        File::open(program).context("无法读取程序的 Windows 子系统，请检查读取权限后重试")?;
    let mut dos = [0; 64];
    file.read_exact(&mut dos)
        .context("无法读取 Windows 程序头")?;
    if &dos[..2] != b"MZ" {
        return Ok(false);
    }
    let offset = u32::from_le_bytes(dos[60..].try_into().unwrap());
    file.seek(SeekFrom::Start(offset.into()))?;
    let mut pe = [0; 24 + 70];
    file.read_exact(&mut pe)
        .context("无法读取 Windows PE 子系统")?;
    Ok(&pe[..4] == b"PE\0\0"
        && u16::from_le_bytes([pe[20], pe[21]]) >= 70
        && matches!(u16::from_le_bytes([pe[24], pe[25]]), 0x10b | 0x20b)
        && u16::from_le_bytes([pe[92], pe[93]]) == 2)
}

struct Attributes(Vec<usize>);
impl Attributes {
    fn new(handles: &[HANDLE]) -> Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        ensure!(
            bytes != 0,
            "无法查询 Windows 句柄属性空间：{}",
            io::Error::last_os_error()
        );
        let mut memory = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        check(
            unsafe {
                InitializeProcThreadAttributeList(memory.as_mut_ptr().cast(), 1, 0, &mut bytes)
            },
            "无法初始化 Windows 句柄属性",
        )?;
        let attributes = Self(memory);
        check(
            unsafe {
                UpdateProcThreadAttribute(
                    attributes.raw(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    null_mut(),
                    null(),
                )
            },
            "无法设置 Windows 句柄继承名单",
        )?;
        Ok(attributes)
    }
    fn raw(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_ptr().cast_mut().cast()
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

fn write_pipe(handle: &OwnedHandle, bytes: &[u8]) -> io::Result<usize> {
    let mut written = 0;
    if unsafe {
        WriteFile(
            raw(handle),
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(written as usize)
}

fn managed_pipe(inherit: &SECURITY_ATTRIBUTES, run: Uuid) -> Result<(OwnedHandle, OwnedHandle)> {
    let name = wide(OsStr::new(&format!(r"\\.\pipe\gsm-process-input-{run}")));
    // 只让写端非阻塞；程序仍以普通阻塞句柄读取 stdin。
    let writer = crate::ipc::with_private_pipe_attributes(|access| {
        owned(unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_OUTBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                0,
                0,
                &access,
            )
        })
    })
    .context("无法创建受管标准输入管道")?;
    let reader = owned(unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            0,
            inherit,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT,
            null_mut(),
        )
    })
    .context("无法打开受管标准输入读端")?;
    if unsafe { ConnectNamedPipe(raw(&writer), null_mut()) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(error).context("无法确认受管标准输入连接");
        }
    }
    let mut client_pid = 0;
    check(
        unsafe { GetNamedPipeClientProcessId(raw(&writer), &mut client_pid) },
        "无法核实受管输入读端身份",
    )?;
    ensure!(
        client_pid == std::process::id(),
        "受管输入读端未连接到本 Runner"
    );
    Ok((reader, writer))
}

fn pipe(access: &SECURITY_ATTRIBUTES, stdin: bool) -> Result<(OwnedHandle, OwnedHandle)> {
    let mut read = null_mut();
    let mut write = null_mut();
    check(
        unsafe { CreatePipe(&mut read, &mut write, access, 0) },
        "无法创建标准输入输出管道",
    )?;
    let reader = owned(read)?;
    let writer = owned(write)?;
    let parent_end = if stdin { &writer } else { &reader };
    check(
        unsafe { SetHandleInformation(raw(parent_end), HANDLE_FLAG_INHERIT, 0) },
        "无法禁止继承 Runner 保留的管道端点",
    )?;
    Ok((reader, writer))
}
fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}
fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}
fn check(success: i32, context: &'static str) -> Result<()> {
    if success == 0 {
        return Err(io::Error::last_os_error()).context(context);
    }
    Ok(())
}

fn resolve(program: &Path, cwd: &Path) -> Result<PathBuf> {
    reject_batch(program)?;
    let mut last = None;
    for candidate in candidates(program, cwd) {
        let alternatives = if candidate.extension().is_none() {
            vec![candidate.with_extension("exe"), candidate]
        } else {
            vec![candidate]
        };
        for path in alternatives {
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    let path = path.canonicalize()?;
                    reject_batch(&path)?;
                    return Ok(win32_path(path));
                }
                Ok(_) => last = Some(io::Error::from(io::ErrorKind::PermissionDenied)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    ()
                }
                Err(error) => last = Some(error),
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound)))
        .with_context(|| format!("找不到 Windows 程序 {program:?}"))
}
// CreateProcess 的短工作目录使用常规 Win32 表示，长路径保留规范前缀。
fn win32_path(path: PathBuf) -> PathBuf {
    if let Some(text) = path.to_str().and_then(|value| value.strip_prefix(r"\\?\")) {
        if let Some(unc) = text.strip_prefix("UNC\\") {
            let value = format!(r"\\{unc}");
            if value.encode_utf16().count() < 260 {
                return value.into();
            }
        } else if text.as_bytes().get(1) == Some(&b':') && text.encode_utf16().count() < 260 {
            return text.into();
        }
    }
    path
}

fn reject_batch(program: &Path) -> Result<()> {
    if let Some(name) = program.file_name() {
        let name = name.to_string_lossy();
        let name = name
            .split(':')
            .next()
            .unwrap_or_default()
            .trim_end_matches([' ', '.']);
        if Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
        {
            bail!("直接启动批处理会隐式解释参数；请显式指定 cmd.exe");
        }
    }
    Ok(())
}
fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn command_line(program: &OsStr, args: &[String]) -> Result<Vec<u16>> {
    const Q: u16 = b'"' as u16;
    const S: u16 = b'\\' as u16;
    let mut line = vec![Q];
    for value in program.encode_wide() {
        ensure!(value != Q && value != 0, "程序路径含双引号或 NUL");
        line.push(value);
    }
    line.push(Q);
    for arg in args {
        line.extend([b' ' as u16, Q]);
        let mut slashes = 0;
        for value in arg.encode_utf16() {
            if value == S {
                slashes += 1;
                continue;
            }
            line.extend(std::iter::repeat_n(
                S,
                if value == Q { slashes * 2 + 1 } else { slashes },
            ));
            line.push(value);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n(S, slashes * 2));
        line.push(Q);
    }
    line.push(0);
    ensure!(
        line.len() <= 32767,
        "Windows 命令行超过 32767 个 UTF-16 单元"
    );
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_pipe_sends_utf8_and_does_not_block_when_reader_stops() {
        use std::io::Read;
        let access = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            bInheritHandle: 1,
            ..Default::default()
        };
        let (reader, writer) = managed_pipe(&access, Uuid::new_v4()).unwrap();
        let mut reader = File::from(reader);
        let command = " 你好\n".as_bytes();
        assert_eq!(write_pipe(&writer, command).unwrap(), command.len());
        let mut observed = vec![0; command.len()];
        reader.read_exact(&mut observed).unwrap();
        assert_eq!(observed, command);
        let slow_reader = std::thread::spawn(move || {
            let block = [b'a'; 4096];
            (0..64).any(|_| write_pipe(&writer, &block).unwrap() < block.len())
        });
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !slow_reader.is_finished() && std::time::Instant::now() < limit {
            std::thread::yield_now();
        }
        let bounded = slow_reader.is_finished();
        // 即使回归为阻塞写，关闭读端也会释放夹具线程。
        drop(reader);
        assert!(bounded && slow_reader.join().unwrap());
    }

    #[test]
    #[ignore = "需在不受外部 Job 约束的独立 Windows 测试终端显式运行"]
    fn real_job_reports_child_cpu_and_private_commit_and_enforces_active_limit() {
        use gsm_plugin_sdk::resource::ResourceLimits;
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().unwrap();
        let helper = concat!(module_path!(), "::resource_fixture_child")
            .split_once("::")
            .unwrap()
            .1;
        for (task_limit, expect) in [(1, "blocked"), (2, "spawned")] {
            let cwd = directory.path().join(task_limit.to_string());
            fs::create_dir(&cwd).unwrap();
            let config = Config {
                mode: crate::model::Mode::Native,
                program: std::env::current_exe().unwrap().to_str().unwrap().into(),
                args: vec!["--ignored".into(), "--exact".into(), helper.into()],
                cwd: None,
                record_logs: false,
                cols: None,
                rows: None,
                stop_on_stdin_eof: false,
                managed_stdin: None,
                cpu_cores: None,
                environment_id: None,
                limits: ResourceLimits {
                    cpu_millicores: Some(500),
                    memory_bytes: Some(128 * 1024 * 1024),
                    task_limit: Some(task_limit),
                },
            };
            let mut run =
                spawn(&config, &cwd, &Resources::new(&cwd, false), Uuid::new_v4()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let marker = cwd.join("child.result");
            while !marker.is_file() {
                assert!(Instant::now() < deadline && run.process.poll().unwrap().is_none());
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(fs::read_to_string(marker).unwrap(), expect);
            let first = run.process.sample().unwrap().unwrap();
            assert_eq!(first.task_count, Some(u64::from(task_limit)));
            assert_eq!(
                first.memory_kind.as_deref(),
                Some("windows_job_member_private_commit")
            );
            assert!(first.memory_bytes.unwrap() > 0);
            assert_eq!(first.limits, config.limits);
            assert!(first.cpu_percent.is_none());
            std::thread::sleep(Duration::from_millis(550));
            assert!(run.process.sample().unwrap().unwrap().cpu_percent.unwrap() > 0.0);
            run.process.request_stop();
            while run.process.poll().unwrap().is_none() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(run.process.sample().unwrap().is_none());
        }
    }

    #[test]
    #[ignore = "仅由独立 Windows Job 测试驱动"]
    fn resource_fixture_child() {
        let exe = std::env::current_exe().unwrap();
        let grandchild = concat!(module_path!(), "::resource_fixture_grandchild")
            .split_once("::")
            .unwrap()
            .1;
        let child = std::process::Command::new(exe)
            .args(["--ignored", "--exact", grandchild])
            .spawn();
        fs::write(
            "child.result",
            if child.is_ok() { "spawned" } else { "blocked" },
        )
        .unwrap();
        let _keep = child;
        resource_fixture_grandchild();
    }

    #[test]
    #[ignore = "仅由独立 Windows Job 测试驱动"]
    fn resource_fixture_grandchild() {
        use std::time::{Duration, Instant};
        let end = Instant::now() + Duration::from_secs(7);
        let mut arena = vec![0u8; 8 * 1024 * 1024];
        for index in (0..arena.len()).step_by(4096) {
            arena[index] = 1;
        }
        while Instant::now() < end {
            std::hint::black_box(&arena);
        }
    }

    #[test]
    fn preserves_crt_boundaries_without_shell() {
        let line = command_line(
            OsStr::new("P A.exe"),
            &["".into(), "a & b".into(), "q\"\\".into()],
        )
        .unwrap();
        assert_eq!(
            String::from_utf16(&line[..line.len() - 1]).unwrap(),
            r#""P A.exe" "" "a & b" "q\"\\""#
        );
        assert!(reject_batch(Path::new(r"C:\a.CMD. ")).is_err());
        assert!(reject_batch(Path::new(r"C:\Windows\System32\cmd.exe")).is_ok());
    }
}
