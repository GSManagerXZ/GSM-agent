use anyhow::{Result, ensure};
use std::{
    ffi::c_void,
    fs::{self, File},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::null_mut,
};
use tempfile::NamedTempFile;
use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetTokenInformation,
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle, MOVEFILE_WRITE_THROUGH, MoveFileExW, READ_CONTROL,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

fn win(success: i32) -> io::Result<()> {
    if success != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct UserSid(Vec<usize>);
impl UserSid {
    fn current() -> io::Result<Self> {
        let mut token = null_mut();
        win(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut size = 0;
        unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size) };
        if (size as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        win(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        })?;
        Ok(Self(buffer))
    }

    fn raw(&self) -> PSID {
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

fn account_text() -> io::Result<String> {
    let user = UserSid::current()?;
    let mut text = null_mut();
    win(unsafe { ConvertSidToStringSidW(user.raw(), &mut text) })?;
    let _text = Local(text.cast());
    let len = (0..)
        .find(|&index| unsafe { *text.add(index) } == 0)
        .unwrap();
    Ok(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(text, len)
    }))
}

fn private_attributes() -> io::Result<(Local, SECURITY_ATTRIBUTES)> {
    let sid = account_text()?;
    attributes(&format!("O:{sid}D:P(A;;FA;;;{sid})"))
}

fn attributes(sddl: &str) -> io::Result<(Local, SECURITY_ATTRIBUTES)> {
    let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut desc = Local(null_mut());
    win(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut desc.0,
            null_mut(),
        )
    })?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: desc.0,
        bInheritHandle: 0,
    };
    Ok((desc, attrs))
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    // 标准库返回支持长路径的绝对目录；目标名尚未创建，不能对其解析链接。
    let data: Vec<_> = parent
        .canonicalize()?
        .join(name)
        .as_os_str()
        .encode_wide()
        .collect();
    if data.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(data.into_iter().chain([0]).collect())
}

pub(super) fn base(path: &Path, create: bool) -> Result<bool> {
    for dir in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        match fs::symlink_metadata(dir) {
            Ok(meta) => ensure!(
                meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "签名位置的父目录不是普通目录或含重解析点"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    if create {
        // 仅在当前用户控制的 LOCALAPPDATA 中自动创建新身份。
        let dir = open_directory(path)?;
        check_acl(&dir, true)?;
    }
    Ok(true)
}

pub(super) fn create_directory(path: &Path) -> io::Result<()> {
    let (_descriptor, attrs) = private_attributes()?;
    match win(unsafe { CreateDirectoryW(wide(path)?.as_ptr(), &attrs) }) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    File::options()
        .access_mode(READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn directory(path: &Path) -> Result<Option<File>> {
    let file = match open_directory(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "签名目录不能是链接或重解析点"
    );
    check_acl(&file, false)?;
    Ok(Some(file))
}

pub(super) fn create_file(path: &Path) -> io::Result<File> {
    let (_descriptor, attrs) = private_attributes()?;
    create_file_with(path, &attrs)
}

fn create_file_with(path: &Path, attrs: &SECURITY_ATTRIBUTES) -> io::Result<File> {
    let raw = unsafe {
        CreateFileW(
            wide(path)?.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            attrs,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(raw) })
}

pub(super) fn open_file(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn check_file(file: &File) -> Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    win(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    ensure!(
        file.metadata()?.is_file()
            && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && info.nNumberOfLinks == 1,
        "签名文件的类型或链接状态不安全"
    );
    check_acl(file, false)
}

fn check_acl(file: &File, base_directory: bool) -> Result<()> {
    let user = UserSid::current()?;
    let mut descriptor = Local(null_mut());
    let (mut owner, mut acl) = (null_mut(), null_mut());
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor.0,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32).into());
    }
    ensure!(
        !owner.is_null() && !acl.is_null() && unsafe { EqualSid(owner, user.raw()) } != 0,
        "签名位置没有当前账户持有的私有 DACL"
    );
    let mut info = ACL_SIZE_INFORMATION::default();
    win(unsafe {
        GetAclInformation(
            acl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of_val(&info) as u32,
            AclSizeInformation,
        )
    })?;
    for index in 0..info.AceCount {
        let mut entry = null_mut();
        win(unsafe { GetAce(acl, index, &mut entry) })?;
        let header = unsafe { &*entry.cast::<ACE_HEADER>() };
        // 只识别标准允许项；不把对象或条件 ACE 误判为私有 ACL。
        let start = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        let size = usize::from(header.AceSize);
        ensure!(
            header.AceType == 0 && size >= start + 8,
            "签名位置含不支持的访问规则"
        );
        let sid = unsafe { entry.cast::<u8>().add(start) };
        let authorities = unsafe { *sid.add(1) } as usize;
        ensure!(
            size >= start + 8 + authorities * 4,
            "签名位置的访问规则格式损坏"
        );
        let ace = unsafe { &*entry.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = sid.cast();
        let trusted = unsafe {
            EqualSid(sid, user.raw()) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        };
        // LOCALAPPDATA 本身可允许读取，但不能允许其他用户修改或替换开发密钥目录。
        ensure!(
            trusted || (base_directory && ace.Mask & 0x500d_0156 == 0),
            "签名位置允许其他用户访问或修改"
        );
    }
    Ok(())
}

pub(super) fn publish(temp: NamedTempFile, path: &Path) -> io::Result<()> {
    win(unsafe {
        MoveFileExW(
            wide(temp.path())?.as_ptr(),
            wide(path)?.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    })
}

pub(super) fn sync_directory(_dir: &File) -> io::Result<()> {
    // MoveFileExW 已要求写穿；Windows 不支持像 Unix 一样同步目录句柄。
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_rejects_a_key_with_a_broad_windows_acl() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("insecure-test-only.pk8");
        let user = account_text()?;
        let (_descriptor, attrs) = attributes(&format!("O:{user}D:P(A;;FA;;;{user})(A;;FR;;;WD)"))?;
        drop(create_file_with(&path, &attrs)?);
        let error = check_file(&open_file(&path)?).unwrap_err();
        assert!(error.to_string().contains("允许其他用户"));
        Ok(())
    }
}
