use std::{
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, GetHandleInformation, HANDLE_FLAG_INHERIT,
        LocalFree,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    },
    System::{
        Pipes::GetNamedPipeServerProcessId,
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

pub(super) struct PipeSecurity {
    sid: String,
}

impl PipeSecurity {
    pub(super) fn current() -> io::Result<Self> {
        let sid = process_sid(unsafe { GetCurrentProcess() })?;
        Ok(Self { sid })
    }

    pub(super) fn descriptor(&self) -> io::Result<PipeDescriptor> {
        // 显式设置所有者为 TokenUser，避免提权后把内置 Administrators 组当成节点身份。
        let user_ace = if self.sid == "S-1-5-18" {
            String::new()
        } else {
            format!("(A;;GA;;;{})", self.sid)
        };
        let sddl: Vec<u16> = format!("O:{}D:P(A;;GA;;;SY){user_ace}", self.sid)
            .encode_utf16()
            .chain([0])
            .collect();
        let mut raw = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut raw,
                null_mut(),
            )
        })?;
        Ok(PipeDescriptor(LocalAllocation(raw)))
    }

    pub(super) fn verify_server(&self, pipe: RawHandle) -> io::Result<()> {
        // 在同一已打开的管道句柄上查询对象所有者和服务端 PID，避免按名字检查后再连接。
        let mut owner = null_mut();
        let mut raw = null_mut();
        let status = unsafe {
            GetSecurityInfo(
                pipe,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut raw,
            )
        };
        let _descriptor = LocalAllocation(raw);
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        if sid_string(owner)? != self.sid {
            return Err(identity_mismatch());
        }

        let mut pid = 0;
        check(unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) })?;
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        if process_sid(process.as_raw_handle())? != self.sid {
            return Err(identity_mismatch());
        }
        Ok(())
    }
}

pub(super) struct PipeDescriptor(LocalAllocation);

impl PipeDescriptor {
    pub(super) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

struct LocalAllocation(RawHandle);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

pub(super) fn verify_non_inheritable(handle: RawHandle) -> io::Result<()> {
    let mut flags = 0;
    check(unsafe { GetHandleInformation(handle, &mut flags) })?;
    if flags & HANDLE_FLAG_INHERIT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Runner 管道句柄不可继承",
        ));
    }
    Ok(())
}

fn identity_mismatch() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Runner 管道服务端不是当前节点账户",
    )
}

fn process_sid(process: RawHandle) -> io::Result<String> {
    let mut raw = null_mut();
    check(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) })?;
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut len = 0;
    let result =
        unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut len) };
    if result == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
    }
    let bytes = len as usize;
    if bytes < size_of::<TOKEN_USER>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows 账户令牌无效",
        ));
    }
    // TOKEN_USER 含指针，因此按机器字分配缓冲区，令牌中 SID 指针仅在此缓冲区存活时使用。
    let mut data = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    })?;
    let user = unsafe { &*data.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

fn sid_string(sid: PSID) -> io::Result<String> {
    if sid.is_null() {
        return Err(identity_mismatch());
    }
    let mut raw = null_mut();
    check(unsafe { ConvertSidToStringSidW(sid, &mut raw) })?;
    let _text = LocalAllocation(raw.cast());
    let mut len = 0;
    // ConvertSidToStringSidW 返回由 LocalFree 释放的 NUL 结尾字符串。
    unsafe {
        while *raw.add(len) != 0 {
            len += 1;
        }
        String::from_utf16(std::slice::from_raw_parts(raw, len))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::{ACCESS_ALLOWED_ACE, DACL_SECURITY_INFORMATION, GetAce};

    #[tokio::test]
    async fn kernel_dacl_grants_access_only_to_node_account_and_system() -> io::Result<()> {
        let name = format!(
            r"\\.\pipe\gsm-process-native-dacl-test-{}",
            uuid::Uuid::new_v4().simple()
        );
        let _listener = super::super::Listener::bind(&name)?;
        let client = super::super::connect(&name).await?;
        let security = PipeSecurity::current()?;
        let mut owner = null_mut();
        let mut dacl = null_mut();
        let mut raw = null_mut();
        let code = unsafe {
            GetSecurityInfo(
                client.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut raw,
            )
        };
        let _descriptor = LocalAllocation(raw);
        if code != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        assert_eq!(sid_string(owner)?, security.sid);
        assert!(!dacl.is_null());
        let mut actual = Vec::new();
        for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
            let mut ace = null_mut();
            check(unsafe { GetAce(dacl, index, &mut ace) })?;
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            // ACCESS_ALLOWED_ACE_TYPE == 0；不允许继承型、拒绝型或其他访问控制项。
            assert_eq!(unsafe { (*ace).Header.AceType }, 0);
            assert_eq!(unsafe { (*ace).Header.AceFlags }, 0);
            actual.push(sid_string(unsafe { (&raw mut (*ace).SidStart).cast() })?);
        }
        let mut expected = vec![security.sid, "S-1-5-18".to_owned()];
        expected.sort();
        expected.dedup();
        actual.sort();
        assert_eq!(actual, expected);
        assert_eq!(
            PipeSecurity {
                sid: "S-1-0-0".to_owned()
            }
            .verify_server(client.as_raw_handle())
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        Ok(())
    }
}
