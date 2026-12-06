use super::{Exit, Spawned, candidates, cwd};
use crate::model::Config;
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        WAIT_OBJECT_0,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::{JobObjects::*, Pipes::CreatePipe, Threading::*},
};

pub struct Process {
    process: OwnedHandle,
    job: OwnedHandle,
    stopping: bool,
    terminated: bool,
}

pub fn spawn(config: &Config, default_dir: &Path) -> Result<Spawned> {
    let mut in_job = 0;
    check(
        unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) },
        "无法查询 Runner 的 Windows Job",
    )?;
    ensure!(in_job == 0, "原生 Runner 位于外部 Job，不能创建独立进程树");
    let directory = cwd(config, default_dir)?;
    let program = resolve(Path::new(&config.program), &directory)?;
    let application = wide(program.as_os_str());
    let directory = wide(win32_path(directory).as_os_str());
    let mut command = command_line(OsStr::new(&config.program), &config.args)?;
    let job = owned(unsafe { CreateJobObjectW(null(), null()) }).context("无法创建进程树 Job")?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(
        unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        },
        "无法设置进程树 Job",
    )?;
    let mut access = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let input = owned(unsafe {
        CreateFileW(
            wide(OsStr::new("NUL")).as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &mut access,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    })
    .context("无法打开空标准输入")?;
    let (output, stdout) = pipe(&access)?;
    let (errors, stderr) = pipe(&access)?;
    let mut handles = [raw(&input), raw(&stdout), raw(&stderr)];
    let attributes = Attributes::new(&mut handles)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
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
                CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                null(),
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
        process: Process {
            process,
            job,
            stopping: false,
            terminated: false,
        },
        pid: info.dwProcessId,
        stdout: Box::new(File::from(output)),
        stderr: Box::new(File::from(errors)),
    })
}

impl Process {
    pub fn request_stop(&mut self) {
        self.stopping = true;
    }
    pub fn stopping(&self) -> bool {
        self.stopping
    }

    pub fn poll(&mut self) -> Result<Option<Exit>> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        check(
            unsafe {
                QueryInformationJobObject(
                    raw(&self.job),
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    null_mut(),
                )
            },
            "无法查询 Windows 进程树",
        )?;
        if info.ActiveProcesses != 0 {
            if self.stopping && !self.terminated {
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

struct Attributes(Vec<usize>);
impl Attributes {
    fn new(handles: &mut [HANDLE; 3]) -> Result<Self> {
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
                    size_of::<[HANDLE; 3]>(),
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

fn pipe(access: &SECURITY_ATTRIBUTES) -> Result<(OwnedHandle, OwnedHandle)> {
    let mut read = null_mut();
    let mut write = null_mut();
    check(
        unsafe { CreatePipe(&mut read, &mut write, access, 0) },
        "无法创建输出管道",
    )?;
    let reader = owned(read)?;
    let writer = owned(write)?;
    check(
        unsafe { SetHandleInformation(raw(&reader), HANDLE_FLAG_INHERIT, 0) },
        "无法禁止继承管道的读端",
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
