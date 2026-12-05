use std::{
    ffi::{OsStr, c_void},
    fs::File,
    io,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
    ptr::null_mut,
};

type Ptr = *mut c_void;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: Ptr,
    inherit: i32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Ptr;
    fn CloseHandle(handle: Ptr) -> i32;
    fn LocalFree(memory: Ptr) -> Ptr;
    fn CreateDirectoryW(path: *const u16, attributes: *const SecurityAttributes) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Ptr, access: u32, token: *mut Ptr) -> i32;
    fn GetTokenInformation(token: Ptr, class: u32, info: Ptr, size: u32, needed: *mut u32) -> i32;
    fn ConvertSidToStringSidW(sid: Ptr, text: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut Ptr,
        size: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: Ptr,
        ty: u32,
        info: u32,
        owner: *mut Ptr,
        group: *mut Ptr,
        dacl: *mut Ptr,
        sacl: *mut Ptr,
        descriptor: *mut Ptr,
    ) -> u32;
    fn GetSecurityDescriptorControl(descriptor: Ptr, control: *mut u16, revision: *mut u32) -> i32;
    fn GetAclInformation(acl: Ptr, info: Ptr, length: u32, class: u32) -> i32;
    fn GetAce(acl: Ptr, index: u32, ace: *mut Ptr) -> i32;
    fn EqualSid(left: Ptr, right: Ptr) -> i32;
    fn IsWellKnownSid(sid: Ptr, kind: u32) -> i32;
}

struct Local(Ptr);
impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

struct Token(Ptr);
impl Drop for Token {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct UserSid(Vec<usize>);
impl UserSid {
    fn current() -> io::Result<Self> {
        // TOKEN_USER 以 SID 指针起始；缓冲区必须满足原生指针对齐。
        let mut token = null_mut();
        win(unsafe { OpenProcessToken(GetCurrentProcess(), 0x0008, &mut token) })?;
        let token = Token(token);
        let mut needed = 0;
        unsafe { GetTokenInformation(token.0, 1, null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut data = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        win(unsafe {
            GetTokenInformation(token.0, 1, data.as_mut_ptr().cast(), needed, &mut needed)
        })?;
        Ok(Self(data))
    }

    fn raw(&self) -> Ptr {
        self.0[0] as Ptr
    }

    fn text(&self) -> io::Result<String> {
        let mut text = null_mut();
        win(unsafe { ConvertSidToStringSidW(self.raw(), &mut text) })?;
        let _allocation = Local(text.cast());
        let length = (0..).find(|&n| unsafe { *text.add(n) } == 0).unwrap();
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(text, length)
        }))
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

fn win(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn create_directory(path: &Path) -> io::Result<()> {
    let user = UserSid::current()?.text()?;
    // 在创建时一次性指定所有者和受保护 DACL，不在宽权限目录写入后补收窄。
    create_with_sddl(
        path,
        &format!("O:{user}D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
    )
}

fn create_with_sddl(path: &Path, sddl: &str) -> io::Result<()> {
    let sddl = wide(OsStr::new(sddl));
    let mut descriptor = Local(null_mut());
    win(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor.0,
            null_mut(),
        )
    })?;
    let attrs = SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit: 0,
    };
    // 与标准库一致使用 Win32 verbatim 路径，保留长路径和 UNC 支持。
    let path = std::path::absolute(path)?;
    let text = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if text.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let extended: Vec<_> = if text.starts_with(&wide(OsStr::new(r"\\?\"))[..4]) {
        text.into_iter().chain([0]).collect()
    } else if text.starts_with(&[b'\\' as u16; 2]) {
        wide(OsStr::new(r"\\?\UNC\"))[..8]
            .iter()
            .copied()
            .chain(text[2..].iter().copied())
            .chain([0])
            .collect()
    } else {
        wide(OsStr::new(r"\\?\"))[..4]
            .iter()
            .copied()
            .chain(text)
            .chain([0])
            .collect()
    };
    win(unsafe { CreateDirectoryW(extended.as_ptr(), &attrs) })
}

pub fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT；只读取安全描述符。
    File::options()
        .access_mode(0x0002_0000)
        .custom_flags(0x0220_0000)
        .open(path)
}

pub fn open_record(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    File::options()
        .read(true)
        .custom_flags(0x0020_0000)
        .open(path)
}

pub fn check(file: &File, directory: bool) -> io::Result<()> {
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    let user = UserSid::current()?;
    let mut descriptor = Local(null_mut());
    let (mut owner, mut dacl) = (null_mut(), null_mut());
    let error = unsafe {
        // SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION
        GetSecurityInfo(
            file.as_raw_handle(),
            1,
            5,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor.0,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    if owner.is_null() || dacl.is_null() || unsafe { EqualSid(owner, user.raw()) } == 0 {
        return Err(denied());
    }
    if directory {
        let (mut control, mut revision) = (0, 0);
        win(unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) })?;
        // SE_DACL_PROTECTED：上级目录未来的 ACL 变化不能使旧凭据暴露。
        if control & 0x1000 == 0 {
            return Err(denied());
        }
    }
    // ACL_SIZE_INFORMATION：AceCount, AclBytesInUse, AclBytesFree。
    let mut sizes = [0u32; 3];
    win(unsafe {
        GetAclInformation(
            dacl,
            sizes.as_mut_ptr().cast(),
            size_of_val(&sizes) as u32,
            2,
        )
    })?;
    for index in 0..sizes[0] {
        let mut ace = null_mut();
        win(unsafe { GetAce(dacl, index, &mut ace) })?;
        let bytes = ace.cast::<u8>();
        // 仅接受标准允许 ACE；拒绝其他 ACE（条件、对象等），以免把宽权限误认为私有。
        if bytes.is_null() || unsafe { *bytes } != 0 {
            return Err(denied());
        }
        let sid = unsafe { bytes.add(8) }.cast();
        if unsafe {
            EqualSid(sid, user.raw()) == 0
                && IsWellKnownSid(sid, 22) == 0
                && IsWellKnownSid(sid, 26) == 0
        } {
            return Err(denied());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_windows_acl_rejects_everyone() {
        use crate::imports::{Imports, ManualNode};
        use gsm_node_api::AccessInfo;
        use uuid::Uuid;

        let root = tempfile::tempdir().unwrap();
        let imports = Imports::new(root.path().join("imports")).unwrap();
        imports.initialize().unwrap();
        let registry = imports.directory().join(".gsm-nodes");
        std::fs::create_dir(&registry).unwrap();
        let path = registry.join("manual");
        let user = UserSid::current().unwrap().text().unwrap();
        create_with_sddl(&path, &format!("O:{user}D:P(A;OICI;FA;;;WD)")).unwrap();
        let error = imports
            .save_manual(
                Uuid::new_v4(),
                &ManualNode {
                    name: "Test".into(),
                    expected_node: "node-1".into(),
                    access: AccessInfo {
                        endpoint: "https://example.invalid".into(),
                        fingerprint: None,
                        token: "test-only-secret".into(),
                    },
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read_dir(path).unwrap().count(), 0);
    }
}
