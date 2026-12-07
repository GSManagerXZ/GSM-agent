use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::MAX_CONFIG_BYTES;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub(super) fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

pub(super) struct Document {
    pub text: String,
    file: File,
    meta: Metadata,
}

fn check_kind(meta: &Metadata, directory: bool) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "配置不能通过重解析点访问"
        );
    }
    ensure!(
        if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        },
        "配置只支持普通文件及目录，不跟随链接"
    );
    Ok(())
}

fn directory(path: &Path) -> Result<&Path> {
    let dir = path.parent().context("配置目录缺失")?;
    check_kind(
        &fs::symlink_metadata(dir).context("无法检查配置目录")?,
        true,
    )?;
    Ok(dir)
}

fn open(path: &Path) -> Result<File> {
    directory(path)?;
    check_kind(
        &fs::symlink_metadata(path).context("无法检查配置文件")?,
        false,
    )?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).context("无法打开配置文件")?;
    check_kind(&file.metadata().context("不能核对打开的配置文件")?, false)?;
    Ok(file)
}

pub(super) fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("无法确认配置是否存在"),
    }
}

pub(super) fn read(path: &Path) -> Result<Document> {
    let file = open(path)?;
    let meta = file.metadata().context("无法读取配置文件属性")?;
    let mut bytes = Vec::new();
    (&file)
        .take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .context("读取配置内容失败")?;
    ensure!(
        bytes.len() <= MAX_CONFIG_BYTES,
        "配置超过 256 KiB，未截断读取；请在节点本机修复"
    );
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("配置不是 UTF-8；请在节点本机修复"))?;
    Ok(Document { text, file, meta })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    original: String,
    candidate: String,
}

fn pending(path: &Path) -> PathBuf {
    path.with_extension("pending-config")
}

pub(super) fn has_pending(path: &Path) -> Result<bool> {
    exists(&pending(path))
}

pub(super) fn prepare(path: &Path, old: &str, new: &str) -> Result<Pending> {
    let journal = Pending {
        original: old.to_owned(),
        candidate: digest(new),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(directory(path)?).context("无法暂存旧配置")?;
    serde_json::to_writer(tmp.as_file_mut(), &journal).context("无法写入配置恢复记录")?;
    tmp.as_file().sync_all().context("无法刷新配置恢复记录")?;
    #[cfg(not(windows))]
    {
        tmp.persist_noclobber(pending(path))
            .context("无法发布配置恢复记录")?;
        sync_dir(path)?;
    }
    #[cfg(windows)]
    {
        let (file, temp) = tmp.into_parts();
        drop(file);
        windows_move(&temp, &pending(path)).context("无法发布配置恢复记录")?;
    }
    Ok(journal)
}

pub(super) fn replace(path: &Path, expected: &str, new: &str) -> Result<()> {
    let parent = directory(path)?;
    let old = read(path)?;
    ensure!(
        old.text == expected,
        "配置文件已被本机修改，未覆盖；请重新读取"
    );
    let mut tmp = tempfile::NamedTempFile::new_in(parent).context("无法创建配置暂存文件")?;
    tmp.write_all(new.as_bytes()).context("无法写入暂存配置")?;
    #[cfg(unix)]
    preserve_unix(&old, tmp.as_file()).context("无法保留配置文件权限，未替换")?;
    tmp.as_file().sync_all().context("无法刷新暂存配置")?;
    let current = read(path)?;
    ensure!(
        current.text == expected && same_file(&old, &current),
        "配置文件或权限已改变，未覆盖；请重新读取"
    );
    drop((old, current));
    #[cfg(not(windows))]
    {
        tmp.persist(path).context("无法原子替换配置文件")?;
        sync_dir(path)?;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
        let (file, stage) = tmp.into_parts();
        drop(file);
        let target = wide(path)?;
        let source = wide(&stage)?;
        // 不忽略目标的 ACL / 属性合并失败。
        if unsafe {
            ReplaceFileW(
                target.as_ptr(),
                source.as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("无法原子替换配置文件并保留权限");
        }
    }
    Ok(())
}

impl Pending {
    pub(super) fn restore(&self, path: &Path) -> Result<()> {
        let current = read(path)?;
        if current.text == self.original {
            return finish(path);
        }
        ensure!(
            digest(&current.text) == self.candidate,
            "配置文件有其他改动，保留当前文件及原配置备份，请在节点本机核对"
        );
        replace(path, &current.text, &self.original)?;
        finish(path)
    }

    pub(super) fn commit(&self, path: &Path) -> Result<()> {
        ensure!(
            digest(&read(path)?.text) == self.candidate,
            "配置已被本机修改，保留恢复记录，请先核对"
        );
        finish(path)
    }
}

fn finish(path: &Path) -> Result<()> {
    #[cfg(not(windows))]
    {
        fs::remove_file(pending(path)).context("无法清除配置恢复记录")?;
        sync_dir(path)?;
    }
    #[cfg(windows)]
    {
        let tombstone = tempfile::Builder::new()
            .prefix(".config-committed-")
            .make_in(directory(path)?, |tombstone| {
                windows_move(&pending(path), tombstone)
            })
            .context("无法提交配置恢复记录")?;
        // 删除失败不影响已提交状态，残留仍在节点私有目录。
        drop(tombstone);
    }
    Ok(())
}

pub(super) fn recover(path: &Path) -> Result<()> {
    let backup = pending(path);
    if !exists(&backup)? {
        return Ok(());
    }
    let file = open(&backup)?;
    let limit = (MAX_CONFIG_BYTES * 6 + 1024) as u64;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .context("无法读取配置恢复记录")?;
    ensure!(bytes.len() as u64 <= limit, "配置恢复记录超限");
    let journal: Pending = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("配置恢复记录无效；请保留并在节点本机检查"))?;
    ensure!(
        journal.original.len() <= MAX_CONFIG_BYTES && journal.candidate.len() == 64,
        "配置恢复记录超限或摘要无效"
    );
    journal.restore(path)
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> Result<()> {
    File::open(directory(path)?)?
        .sync_all()
        .context("无法刷新配置目录")
}

#[cfg(unix)]
fn same_file(a: &Document, b: &Document) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.meta.dev() == b.meta.dev()
        && a.meta.ino() == b.meta.ino()
        && a.meta.ctime() == b.meta.ctime()
        && a.meta.ctime_nsec() == b.meta.ctime_nsec()
}

#[cfg(windows)]
fn same_file(a: &Document, b: &Document) -> bool {
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    fn info(file: &File) -> Option<BY_HANDLE_FILE_INFORMATION> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0)
            .then_some(info)
    }
    match (info(&a.file), info(&b.file)) {
        (Some(x), Some(y)) => {
            a.meta.last_write_time() == b.meta.last_write_time()
                && x.dwVolumeSerialNumber == y.dwVolumeSerialNumber
                && x.nFileIndexHigh == y.nFileIndexHigh
                && x.nFileIndexLow == y.nFileIndexLow
        }
        _ => false,
    }
}

#[cfg(unix)]
fn preserve_unix(old: &Document, stage: &File) -> io::Result<()> {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
    let meta = stage.metadata()?;
    if (meta.uid(), meta.gid()) != (old.meta.uid(), old.meta.gid())
        && unsafe { libc::fchown(stage.as_raw_fd(), old.meta.uid(), old.meta.gid()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    stage.set_permissions(old.meta.permissions())?;
    #[cfg(target_os = "linux")]
    {
        let name = c"system.posix_acl_access".as_ptr();
        let fd = old.file.as_raw_fd();
        let size = unsafe { libc::fgetxattr(fd, name, std::ptr::null_mut(), 0) };
        if size < 0 {
            let error = io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) {
                return Err(error);
            }
            // 暂存文件可能继承目录默认 ACL；原文件没有 ACL 时不能把它带过去。
            if unsafe { libc::fremovexattr(stage.as_raw_fd(), name) } != 0 {
                let error = io::Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) {
                    return Err(error);
                }
            }
        } else if size > 0 {
            let mut acl = vec![0u8; size as usize];
            let count = unsafe { libc::fgetxattr(fd, name, acl.as_mut_ptr().cast(), acl.len()) };
            if count != size {
                return Err(io::Error::other("读取配置访问 ACL 时发生变化"));
            }
            if unsafe {
                libc::fsetxattr(stage.as_raw_fd(), name, acl.as_ptr().cast(), acl.len(), 0)
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("配置目录缺失"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("配置文件名缺失"))?;
    Ok(fs::canonicalize(parent)?
        .join(name)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect())
}

#[cfg(windows)]
fn windows_move(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let from = wide(from)?;
    let to = wide(to)?;
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
