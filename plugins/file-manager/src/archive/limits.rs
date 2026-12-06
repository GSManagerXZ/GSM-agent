use crate::tree::MAX_BYTES;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

const MAX_SCRATCH: u64 = MAX_BYTES + (128 << 20);
const DECODER_MEMORY: usize = 384 << 20;
const DECODER_CPU_SECONDS: u64 = 180;

pub struct Scratch {
    file: File,
    position: u64,
    len: u64,
}
impl Scratch {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            file: tempfile::tempfile()?,
            position: 0,
            len: 0,
        })
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn into_file(self) -> File {
        self.file
    }
}
impl Read for Scratch {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(out)?;
        self.position += n as u64;
        Ok(n)
    }
}
impl Write for Scratch {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > MAX_SCRATCH - self.position {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "归档暂存超过 8 GiB 加元数据预算",
            ));
        }
        let n = self.file.write(data)?;
        self.position += n as u64;
        self.len = self.len.max(self.position);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
impl Seek for Scratch {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        }
        .filter(|v| *v <= MAX_SCRATCH)
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.position = self.file.seek(SeekFrom::Start(target))?;
        Ok(self.position)
    }
}

#[cfg(unix)]
pub fn decoder_input(parent: u32) -> io::Result<File> {
    use std::os::fd::{AsFd, FromRawFd};
    let memory = libc::rlimit {
        rlim_cur: DECODER_MEMORY as _,
        rlim_max: DECODER_MEMORY as _,
    };
    let cpu = libc::rlimit {
        rlim_cur: DECODER_CPU_SECONDS as _,
        rlim_max: DECODER_CPU_SECONDS as _,
    };
    // 子进程不解析任何字节，直到硬资源限额和父进程退出保护已生效。
    unsafe {
        if libc::setrlimit(libc::RLIMIT_AS, &memory) != 0
            || libc::setrlimit(libc::RLIMIT_CPU, &cpu) != 0
        {
            return Err(io::Error::last_os_error());
        }
        #[cfg(target_os = "linux")]
        {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
        }
    }
    let input = io::stderr().as_fd().try_clone_to_owned()?;
    use std::os::fd::IntoRawFd;
    // 将已克隆而独占的 fd 转为可 seek 的 File。
    Ok(unsafe { File::from_raw_fd(input.into_raw_fd()) })
}

#[cfg(windows)]
pub fn decoder_input(_: u32) -> io::Result<File> {
    use std::os::windows::io::AsHandle;
    // Windows 父进程在 CreateProcess 之后、解码开始之前发送一个独立的启动字节。
    let input = io::stderr().as_handle().try_clone_to_owned()?;
    Ok(File::from(input))
}

#[cfg(windows)]
pub struct Job(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Job {
    pub fn attach(child: &std::process::Child) -> io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        use std::{mem, ptr};
        use windows_sys::Win32::System::JobObjects::*;
        // Job 句柄由 Worker 持有。其关闭时系统收尾解析进程，包括 Worker 崩溃。
        unsafe {
            let raw = CreateJobObjectW(ptr::null(), ptr::null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(std::os::windows::io::OwnedHandle::from_raw_handle(raw));
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_PROCESS_MEMORY
                | JOB_OBJECT_LIMIT_PROCESS_TIME;
            limits.ProcessMemoryLimit = DECODER_MEMORY;
            limits.BasicLimitInformation.PerProcessUserTimeLimit =
                (DECODER_CPU_SECONDS * 10_000_000) as i64;
            if SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                mem::size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle()) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }
}
