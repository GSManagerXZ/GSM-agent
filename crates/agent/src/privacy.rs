use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::{Path, PathBuf};

pub fn open(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    if !absolute.exists() {
        let parent = absolute.parent().context("state directory has no parent")?;
        fs::create_dir_all(parent)?;
        platform::create(
            &parent.canonicalize()?.join(
                absolute
                    .file_name()
                    .context("invalid state directory name")?,
            ),
        )?;
    }
    open_existing(&absolute)
}

pub fn open_existing(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    anyhow::ensure!(absolute.exists(), "state directory does not exist");
    crate::store::check_dir(&absolute)?;
    let absolute = absolute.canonicalize()?;
    platform::validate(&absolute).with_context(|| {
        format!(
            "state directory must be private and owned by this account: {}",
            absolute.display()
        )
    })?;
    Ok(absolute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_existing_rejects_missing_directory_without_creating_it() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let state = parent.path().join("not-installed");
        assert!(open_existing(&state).is_err());
        assert!(!state.exists());
        Ok(())
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    pub fn create(path: &Path) -> Result<()> {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            result => Ok(result?),
        }
    }

    pub fn validate(path: &Path) -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        // geteuid 不访问调用方内存，目录属主必须与实际运行身份相同。
        let uid = unsafe { libc::geteuid() };
        ensure!(
            meta.uid() == uid && meta.mode() & 0o077 == 0,
            "state owner or mode mismatch (expected 0700)"
        );
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
        SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetTokenInformation, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { LocalFree(self.0) };
            }
        }
    }
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    fn current_sid() -> Result<String> {
        let mut token = Token(null_mut());
        let mut size = 0;
        // 所有返回的本地分配内存由 Local 释放，令牌句柄由 Token 关闭。
        unsafe {
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token.0) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size);
            ensure!(
                size as usize >= std::mem::size_of::<TOKEN_USER>(),
                "invalid process token"
            );
            let mut buf = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
            if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), size, &mut size)
                == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            let mut out = null_mut();
            if ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut out) == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            let _out = Local(out.cast());
            let len = (0..).find(|&i| *out.add(i) == 0).unwrap();
            Ok(String::from_utf16(std::slice::from_raw_parts(out, len))?)
        }
    }

    fn expected() -> Result<Local> {
        let sid = current_sid()?;
        let users = if sid == "S-1-5-18" {
            String::new()
        } else {
            format!("(A;OICI;FA;;;{sid})")
        };
        let sddl: Vec<u16> = format!("O:{sid}D:P(A;OICI;FA;;;SY){users}")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut result = Local(null_mut());
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut result.0,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(result)
    }

    pub fn create(path: &Path) -> Result<()> {
        let descriptor = expected()?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        if unsafe { CreateDirectoryW(path.as_ptr(), &attrs) } == 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn text(descriptor: PSECURITY_DESCRIPTOR) -> Result<String> {
        let mut out = null_mut();
        let mut count = 0;
        if unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                1,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut out,
                &mut count,
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let _out = Local(out.cast());
        let words = unsafe { std::slice::from_raw_parts(out, count as usize) };
        Ok(String::from_utf16(words)?.trim_end_matches('\0').to_owned())
    }

    pub fn validate(path: &Path) -> Result<()> {
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut actual = Local(null_mut());
        let status = unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut actual.0,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32).into());
        }
        let expected = expected()?;
        let actual_text = text(actual.0)?;
        let expected_text = text(expected.0)?;
        let (owner_actual, acl_actual) =
            actual_text.split_once("D:").context("missing state DACL")?;
        let (owner_expected, acl_expected) = expected_text
            .split_once("D:")
            .context("missing expected DACL")?;
        // Windows 可以在保护标记之后附加自动继承状态；不放宽 Owner 或 ACE 列表。
        ensure!(
            owner_actual == owner_expected
                && acl_actual.starts_with('P')
                && acl_actual
                    .find('(')
                    .zip(acl_expected.find('('))
                    .is_some_and(|(a, b)| acl_actual[a..] == acl_expected[b..]),
            "state owner or DACL mismatch"
        );
        Ok(())
    }
}
