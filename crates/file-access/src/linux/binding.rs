use crate::{DirectoryProof, changed, denied, invalid, relative_components};
use std::{
    ffi::CString,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
};

pub(super) fn proof(dir: &File) -> io::Result<DirectoryProof> {
    let metadata = dir.metadata()?;
    if !metadata.is_dir() {
        return Err(invalid("目标不是目录"));
    }
    // 静态 musl 执行器与 GNU Worker 必须从同一内核接口获取创建时间。
    let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
    let result = unsafe {
        libc::syscall(
            libc::SYS_statx,
            dir.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_BTIME,
            stat.as_mut_ptr(),
        )
    };
    let birth = if result == 0 {
        let stat = unsafe { stat.assume_init() };
        (stat.stx_mask & libc::STATX_BTIME != 0 && stat.stx_btime.tv_sec >= 0)
            .then(|| format!("{}.{:09}", stat.stx_btime.tv_sec, stat.stx_btime.tv_nsec))
    } else {
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EOPNOTSUPP) => None,
            _ => return Err(error),
        }
    };
    Ok(DirectoryProof {
        identity: format!("{}:{}", metadata.dev(), metadata.ino()),
        birth,
    })
}

pub(super) fn host_root(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(invalid("文件授权登记缺少宿主绝对目录"));
    }
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let path =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid("授权根路径不合法"))?;
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: 0x02 | 0x04, // 宿主路径可跨文件系统到达授权根，但不得通过链接。
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            &how,
            size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

pub(super) fn view_path(path: &str) -> io::Result<&str> {
    let view = path
        .strip_prefix('/')
        .ok_or_else(|| invalid("文件视图路径须从 / 开始"))?;
    if !view.is_empty() {
        let components = relative_components(view)?;
        if components[0].starts_with(".gsm-file-staging-") {
            return Err(denied("授权暂存目录不是实例目录"));
        }
    }
    Ok(view)
}

pub(super) fn verify_root(root: &Path, expected: &DirectoryProof) -> io::Result<File> {
    let root = host_root(root)?;
    if proof(&root)? != *expected {
        return Err(changed());
    }
    Ok(root)
}

pub(super) fn verify_target(
    root: &Path,
    root_handle: &File,
    view: &str,
    expected: &DirectoryProof,
) -> io::Result<PathBuf> {
    let actual = if view.is_empty() {
        proof(root_handle)?
    } else {
        proof(&super::root::open(
            root_handle,
            view,
            libc::O_PATH | libc::O_DIRECTORY,
        )?)?
    };
    if actual != *expected {
        return Err(changed());
    }
    Ok(root.join(view))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_root_refuses_links_and_identity_changes() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("game");
        std::fs::create_dir(&path)?;
        let original = proof(&host_root(&path)?)?;
        assert_eq!(proof(&File::open(&path)?)?, original);
        let different_birth = DirectoryProof {
            identity: original.identity.clone(),
            birth: Some(if original.birth.as_deref() == Some("0.000000000") {
                "1.000000000".into()
            } else {
                "0.000000000".into()
            }),
        };
        assert!(verify_root(&path, &different_birth).is_err());
        std::fs::rename(&path, tmp.path().join("previous"))?;
        std::os::unix::fs::symlink(tmp.path().join("previous"), &path)?;
        assert!(verify_root(&path, &original).is_err());
        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        assert!(verify_root(&path, &original).is_err());
        Ok(())
    }
}
