use std::{
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::null_mut,
};

use sha2::{Digest, Sha256};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions};
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED,
        INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA,
        OPEN_EXISTING, READ_CONTROL, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
    },
};

mod security;
use security::{PipeSecurity, verify_non_inheritable};

const PREFIX: &str = r"\\.\pipe\";

pub(super) fn pipe_name(state_dir: &Path, node_id: &str) -> io::Result<String> {
    if node_id.len() != 32 || !node_id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "节点 ID 必须是 32 位十六进制",
        ));
    }
    let path = state_dir.canonicalize()?;
    let mut digest = Sha256::new();
    for unit in path.as_os_str().encode_wide() {
        digest.update(unit.to_le_bytes());
    }
    Ok(format!(
        "{PREFIX}gsm-terminal-pty-{}-{}",
        node_id.to_ascii_lowercase(),
        hex::encode(digest.finalize())
    ))
}

fn check_local_name(name: &str) -> io::Result<()> {
    match name.strip_prefix(PREFIX) {
        Some(suffix) if !suffix.is_empty() && !suffix.contains(['\\', '/', '\0']) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Runner 管道必须是本机命名管道",
        )),
    }
}

pub(super) struct Listener {
    name: String,
    security: PipeSecurity,
    pending: NamedPipeServer,
}

impl Listener {
    pub(super) fn bind(name: &str) -> io::Result<Self> {
        check_local_name(name)?;
        let security = PipeSecurity::current()?;
        let pending = Self::instance(name, &security, true)?;
        Ok(Self {
            name: name.to_owned(),
            security,
            pending,
        })
    }

    fn instance(name: &str, security: &PipeSecurity, first: bool) -> io::Result<NamedPipeServer> {
        let descriptor = security.descriptor()?;
        let mut attributes = descriptor.attributes();
        // Tokio 在此同步创建不可继承的 overlapped 句柄，描述符由本次调用持有。
        let server = unsafe {
            ServerOptions::new()
                .pipe_mode(PipeMode::Byte)
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast())?
        };
        verify_non_inheritable(server.as_raw_handle())?;
        Ok(server)
    }

    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        loop {
            let result = self.pending.connect().await;
            // 先创建下一实例，再移交已连接实例，端点不会在实例交接时消失。
            match result {
                Ok(()) => {
                    let next = Self::instance(&self.name, &self.security, false)?;
                    return Ok(std::mem::replace(&mut self.pending, next));
                }
                Err(error)
                    if matches!(
                        error.raw_os_error().map(|code| code as u32),
                        Some(ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
                    ) =>
                {
                    // 客户端可能在 ConnectNamedPipe 之前就关闭。仅轮换空连接，不处理请求。
                    self.pending = Self::instance(&self.name, &self.security, false)?;
                    tokio::task::yield_now().await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn open_pipe(name: &str) -> io::Result<OwnedHandle> {
    check_local_name(name)?;
    let path: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // 避免 GENERIC_WRITE 隐含 FILE_CREATE_PIPE_INSTANCE；标识级 SQOS 禁止服务端冒用调用者。
    let raw = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        // 不等候或重试，保留 ERROR_PIPE_BUSY 和 ERROR_FILE_NOT_FOUND 的区别。
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

pub(super) fn endpoint_absent(name: &str) -> io::Result<bool> {
    // 只认本次 CreateFileW 的明确缺席；管道忙也说明端点存在，不能等到它消失再认定遗失。
    match open_pipe(name) {
        Ok(_) => Ok(false),
        Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => Ok(true),
        Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) async fn connect(name: &str) -> io::Result<NamedPipeClient> {
    // 从这里开始，权限检查失败也会关闭句柄；仅验证成功后交给 Tokio。
    let handle = open_pipe(name)?;
    verify_non_inheritable(handle.as_raw_handle())?;
    PipeSecurity::current()?.verify_server(handle.as_raw_handle())?;
    unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle()) }
}

#[cfg(test)]
mod tests;
