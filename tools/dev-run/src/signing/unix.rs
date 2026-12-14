use anyhow::{Result, ensure};
use std::{
    ffi::CString,
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
};
use tempfile::NamedTempFile;

fn uid() -> u32 {
    // 密钥由实际执行读取/创建的账户持有。
    unsafe { libc::geteuid() }
}

pub(super) fn base(path: &Path, create: bool) -> Result<bool> {
    for dir in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if create && !exists(dir)? {
            create_directory(dir)?;
        }
        let Some(meta) = metadata(dir)? else {
            return Ok(false);
        };
        // 阻止其他账户替换签名目录的祖先；受信所有者的粘滞公共目录允许正常临时目录。
        ensure!(
            meta.is_dir()
                && (meta.uid() == uid() || meta.uid() == 0)
                && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0),
            "签名位置的父目录含链接或可被其他用户替换"
        );
    }
    Ok(true)
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn exists(path: &Path) -> io::Result<bool> {
    Ok(metadata(path)?.is_some())
}

pub(super) fn create_directory(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

pub(super) fn directory(path: &Path) -> Result<Option<File>> {
    let dir = match File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == uid() && meta.mode() & 0o077 == 0,
        "签名目录必须仅当前用户可访问"
    );
    Ok(Some(dir))
}

pub(super) fn create_file(path: &Path) -> io::Result<File> {
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

pub(super) fn open_file(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

pub(super) fn check_file(file: &File) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == uid() && meta.mode() & 0o077 == 0,
        "签名文件的类型、所有者或权限不安全"
    );
    Ok(())
}

pub(super) fn publish(temp: NamedTempFile, path: &Path) -> io::Result<()> {
    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
    }
    let old = c_path(temp.path())?;
    let new = c_path(path)?;
    // 不回退到硬链接发布，否则首建竞态期间已发布文件会有两个链接。
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            old.as_ptr(),
            libc::AT_FDCWD,
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn sync_directory(dir: &File) -> io::Result<()> {
    dir.sync_all()
}
