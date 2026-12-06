use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use tempfile::{Builder, NamedTempFile};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACE_HEADER, ACL,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT, SetSecurityInfo,
        },
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
        GetSecurityDescriptorDacl, IsValidAcl, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
        SECURITY_ATTRIBUTES, UNPROTECTED_DACL_SECURITY_INFORMATION,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        READ_CONTROL, WRITE_DAC,
    },
};

const PRIVATE: &str = "D:P(A;;FA;;;OW)(A;;FA;;;SY)";

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // GetSecurityInfo 和 SDDL 转换都使用 LocalAlloc 分配。
        unsafe { LocalFree(self.0) };
    }
}

impl Descriptor {
    fn from_sddl(value: &str) -> io::Result<Self> {
        let value: Vec<_> = value.encode_utf16().chain([0]).collect();
        let mut result = Self(null_mut());
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                value.as_ptr(),
                SDDL_REVISION_1,
                &mut result.0,
                null_mut(),
            )
        })?;
        Ok(result)
    }

    fn read(file: &File) -> io::Result<(Self, PSID)> {
        let mut result = Self(null_mut());
        let mut owner = null_mut();
        status(unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut result.0,
            )
        })?;
        if owner.is_null() {
            return Err(io::Error::other("文件安全描述符未返回所有者"));
        }
        Ok((result, owner))
    }

    fn dacl(&self) -> io::Result<(*mut ACL, bool)> {
        let mut control = 0;
        let mut revision = 0;
        let mut present = 0;
        let mut defaulted = 0;
        let mut acl = null_mut();
        unsafe {
            check(GetSecurityDescriptorControl(
                self.0,
                &mut control,
                &mut revision,
            ))?;
            check(GetSecurityDescriptorDacl(
                self.0,
                &mut present,
                &mut acl,
                &mut defaulted,
            ))?;
            if present == 0 || acl.is_null() || IsValidAcl(acl) == 0 {
                return Err(io::Error::other("不覆盖采用空指针、缺失或无效 DACL 的目标"));
            }
        }
        Ok((acl, control & SE_DACL_PROTECTED != 0))
    }

    fn apply(&self, file: &File) -> io::Result<()> {
        let (acl, protected) = self.dacl()?;
        let inheritance = if protected {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        status(unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | inheritance,
                null_mut(),
                null_mut(),
                acl,
                null(),
            )
        })
    }

    fn matches(&self, other: &Self) -> io::Result<bool> {
        let (expected, expected_protected) = self.dacl()?;
        let (actual, actual_protected) = other.dacl()?;
        if expected_protected != actual_protected {
            return Ok(false);
        }
        // 比较每个 ACE 的实际内容；ACL 分配的尾部空闲内存不影响权限。
        unsafe {
            if (*expected).AclRevision != (*actual).AclRevision
                || (*expected).AceCount != (*actual).AceCount
            {
                return Ok(false);
            }
            for index in 0..u32::from((*expected).AceCount) {
                let mut a = null_mut();
                let mut b = null_mut();
                check(GetAce(expected, index, &mut a))?;
                check(GetAce(actual, index, &mut b))?;
                let a_len = usize::from((*a.cast::<ACE_HEADER>()).AceSize);
                let b_len = usize::from((*b.cast::<ACE_HEADER>()).AceSize);
                if a_len != b_len
                    || std::slice::from_raw_parts(a.cast::<u8>(), a_len)
                        != std::slice::from_raw_parts(b.cast::<u8>(), b_len)
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

pub(super) fn stage(builder: &Builder, parent: &Path) -> io::Result<NamedTempFile> {
    let private = Descriptor::from_sddl(PRIVATE)?;
    let staged = builder.make_in(parent, |path| {
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: private.0,
            bInheritHandle: 0,
        };
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | WRITE_DAC | DELETE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attrs,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    })?;
    let (actual, _) = Descriptor::read(staged.as_file())?;
    if !private.matches(&actual)? {
        return Err(io::Error::other("文件系统未保留私有暂存 DACL"));
    }
    Ok(staged)
}

fn open_target(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn file_identity(file: &File) -> io::Result<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::Error::other("不覆盖目录、链接或其他重解析点"));
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

pub(super) fn publish(
    staged: NamedTempFile,
    destination: &Path,
    overwrite: bool,
) -> io::Result<()> {
    if !overwrite {
        return no_clobber(staged, destination);
    }
    let previous = match open_target(destination) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return no_clobber(staged, destination);
        }
        Err(error) => return Err(error),
    };
    let identity = file_identity(&previous)?;
    let (expected, owner) = Descriptor::read(&previous)?;
    let (_staged_descriptor, staged_owner) = Descriptor::read(staged.as_file())?;
    // OWNER RIGHTS ACE 和所有者的隐式权限不能脱离所有者解释。
    if unsafe { EqualSid(owner, staged_owner) } == 0 {
        return Err(io::Error::other(
            "旧目标与暂存文件的所有者不同，无法安全复制 DACL",
        ));
    }
    let private = Descriptor::from_sddl(PRIVATE)?;
    let prepared = (|| {
        expected.apply(staged.as_file())?;
        let (actual, _) = Descriptor::read(staged.as_file())?;
        if !expected.matches(&actual)? {
            return Err(io::Error::other("文件系统未保留旧 DACL 或其继承保护状态"));
        }
        let current = open_target(destination)?;
        let (now, now_owner) = Descriptor::read(&current)?;
        if file_identity(&current)? != identity
            || unsafe { EqualSid(owner, now_owner) } == 0
            || !expected.matches(&now)?
        {
            return Err(io::Error::other("提交前发现旧目标或权限已变化"));
        }
        Ok(())
    })();
    if let Err(error) = prepared {
        let _ = private.apply(staged.as_file());
        return Err(error);
    }
    // MoveFileEx 不能替换仍打开的旧目标，即使检查句柄允许共享删除。
    drop(previous);
    match staged.persist(destination) {
        Ok(_) => Ok(()),
        Err(error) => {
            let _ = private.apply(error.file.as_file());
            Err(error.error)
        }
    }
}

fn no_clobber(staged: NamedTempFile, destination: &Path) -> io::Result<()> {
    staged
        .persist_noclobber(destination)
        .map(drop)
        .map_err(|e| e.error)
}

fn check(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn status(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn retains_protected_custom_dacl_on_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let mut old = stage(&Builder::new(), dir.path()).unwrap();
        old.write_all(b"old").unwrap();
        let custom = Descriptor::from_sddl("D:P(A;;FA;;;OW)").unwrap();
        custom.apply(old.as_file()).unwrap();
        old.persist(&path).unwrap();
        let mut pending = stage(&Builder::new(), dir.path()).unwrap();
        pending.write_all(b"new").unwrap();
        publish(pending, &path, true).unwrap();
        let (actual, _) = Descriptor::read(&open_target(&path).unwrap()).unwrap();
        assert!(custom.matches(&actual).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn sharing_failure_keeps_old_bytes_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, b"old").unwrap();
        let (before, _) = Descriptor::read(&open_target(&path).unwrap()).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        let mut pending = stage(&Builder::new(), dir.path()).unwrap();
        pending.write_all(b"new").unwrap();
        assert!(publish(pending, &path, true).is_err());
        drop(lock);
        let (after, _) = Descriptor::read(&open_target(&path).unwrap()).unwrap();
        assert!(before.matches(&after).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
