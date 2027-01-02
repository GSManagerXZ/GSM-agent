#[path = "bound_remove.rs"]
mod bound;
#[path = "clone_root.rs"]
mod clone_root;
pub(crate) use bound::{clear_host_directory, host_directory_proof};
pub(super) use clone_root::PreparedCloneCommit;

use crate::{
    Entry, EntryKind, WriteMode, changed, denied, invalid, relative_components, unsupported,
};
use std::{
    ffi::{CStr, CString},
    fs::{File, Metadata},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
};

const RESOLVE_DATA: u64 = 0x01 | 0x02 | 0x04 | 0x08;
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}
fn c(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| invalid("invalid file name"))
}
fn os(rc: libc::c_int) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
pub(super) fn open(dir: &File, path: &str, flags: i32) -> io::Result<File> {
    let path = c(path)?;
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_DATA,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            path.as_ptr(),
            &how,
            size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::ELOOP | libc::EXDEV) => denied("links and child mounts are not accessible"),
            Some(libc::ENOSYS) => unsupported("openat2 is required"),
            _ => error,
        });
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}
const DIR: i32 = libc::O_DIRECTORY | libc::O_RDONLY | libc::O_NONBLOCK;
const READ: i32 = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
fn allowed(meta: &Metadata) -> io::Result<EntryKind> {
    if meta.is_dir() {
        Ok(EntryKind::Directory)
    } else if meta.is_file() && meta.nlink() == 1 {
        Ok(EntryKind::File)
    } else {
        Err(denied("special or multiply-linked file is not accessible"))
    }
}
fn entry(meta: &Metadata, name: String) -> io::Result<Entry> {
    entry_kind(meta, name, allowed(meta)?)
}
fn entry_kind(meta: &Metadata, name: String, kind: EntryKind) -> io::Result<Entry> {
    let identity = format!("{}:{}", meta.dev(), meta.ino());
    let revision = format!(
        "{identity}:{}:{}:{}:{}:{}",
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    );
    let modified_ms = meta
        .mtime()
        .checked_mul(1000)
        .and_then(|v| v.checked_add(meta.mtime_nsec() / 1_000_000));
    Ok(Entry {
        name,
        kind,
        size: meta.len(),
        modified_ms,
        revision,
        identity,
    })
}
fn raw_entry(dir: &File, name: &str) -> io::Result<Entry> {
    entry(
        &open(dir, name, libc::O_PATH)?.metadata()?,
        name.to_string(),
    )
}
fn raw_replace_entry(dir: &File, name: &str) -> io::Result<Entry> {
    let metadata = open(dir, name, libc::O_PATH)?.metadata()?;
    if !metadata.is_file() {
        return Err(invalid("replacement target is not a regular file"));
    }
    entry_kind(&metadata, name.to_string(), EntryKind::File)
}
fn file(dir: &File, path: &str) -> io::Result<(File, Entry)> {
    // nodev prevents device opens; O_NONBLOCK prevents a raced-in FIFO from waiting.
    let f = open(dir, path, READ)?;
    let e = entry(
        &f.metadata()?,
        path.rsplit('/').next().unwrap_or_default().into(),
    )?;
    if e.kind != EntryKind::File {
        return Err(invalid("not a regular file"));
    }
    Ok((f, e))
}
fn replacement_file(dir: &File, path: &str) -> io::Result<(File, Entry)> {
    let file = open(dir, path, READ)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(invalid("replacement target is not a regular file"));
    }
    let name = path.rsplit('/').next().unwrap_or_default().to_string();
    let entry = entry_kind(&metadata, name, EntryKind::File)?;
    Ok((file, entry))
}
fn remove(dir: &File, name: &str, is_dir: bool) -> io::Result<()> {
    let name = c(name)?;
    os(unsafe {
        libc::unlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            if is_dir { libc::AT_REMOVEDIR } else { 0 },
        )
    })
}
fn mkdir(dir: &File, name: &str, mode: u32) -> io::Result<()> {
    let name = c(name)?;
    os(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) })
}
fn move_at(src: &File, a: &str, dst: &File, b: &str, replace: bool) -> io::Result<()> {
    let a = c(a)?;
    let b = c(b)?;
    os(unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            src.as_raw_fd(),
            a.as_ptr(),
            dst.as_raw_fd(),
            b.as_ptr(),
            if replace { 0 } else { libc::RENAME_NOREPLACE },
        )
    } as i32)
}
/// 不跟随链接的对象属性；暂存清理与恢复据此识别符号链接本身。
pub(super) fn fstatat_nofollow(dir: &File, name: &str) -> io::Result<libc::stat> {
    let name = c(name)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    os(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    Ok(unsafe { stat.assume_init() })
}

fn sync(dir: &File) -> io::Result<()> {
    dir.sync_all()
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionAborted, e))
}
fn same(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}
fn list_names(dir: &File, mut visit: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
    names_chunk(dir, 0, usize::MAX, &mut visit).map(drop)
}
fn names_chunk(
    dir: &File,
    offset: i64,
    mut remaining: usize,
    mut visit: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<Option<i64>> {
    struct Directory(*mut libc::DIR);
    impl Drop for Directory {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let dup = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    let ptr = unsafe { libc::fdopendir(dup) };
    if ptr.is_null() {
        let e = io::Error::last_os_error();
        unsafe {
            libc::close(dup);
        }
        return Err(e);
    }
    let ptr = Directory(ptr);
    if offset != 0 && unsafe { libc::lseek(dup, offset, libc::SEEK_SET) } < 0 {
        return Err(io::Error::last_os_error());
    }
    loop {
        let item = unsafe {
            *libc::__errno_location() = 0;
            libc::readdir(ptr.0)
        };
        if item.is_null() {
            let e = unsafe { *libc::__errno_location() };
            return if e == 0 {
                Ok(None)
            } else {
                Err(io::Error::from_raw_os_error(e))
            };
        }
        let name = unsafe { CStr::from_ptr((*item).d_name.as_ptr()) }
            .to_str()
            .map_err(|_| invalid("directory entry is not valid Unicode"))?;
        if name != "." && name != ".." {
            visit(name)?;
            remaining -= 1;
            if remaining == 0 {
                let next = unsafe { (*item).d_off };
                if next == offset || next < 0 {
                    return Err(invalid("目录未返回有效的续读位置，请核对文件系统"));
                }
                return Ok(Some(next));
            }
        }
    }
}

fn recover(staging: &File, uid: u32) -> io::Result<()> {
    let scan = open(staging, ".", DIR)?;
    list_names(&scan, |name| {
        if uuid::Uuid::parse_str(name)
            .ok()
            .is_none_or(|id| id.get_version_num() != 4 || id.simple().to_string() != name)
        {
            return Ok(());
        }
        let mut budget = 100_000;
        if let Err(error) = recover_entry(staging, name, uid, 0, &mut budget, false) {
            eprintln!("保留无法确认的暂存项 {name}：{error}");
            return Ok(());
        }
        recover_entry(staging, name, uid, 0, &mut 100_000, true)
    })
}

fn recover_entry(
    dir: &File,
    name: &str,
    uid: u32,
    depth: usize,
    budget: &mut usize,
    clean: bool,
) -> io::Result<()> {
    if depth > 128 || *budget == 0 {
        return Err(invalid("staging recovery traversal limit exceeded"));
    }
    *budget -= 1;
    // 符号链接用 AT_SYMLINK_NOFOLLOW 识别：恢复只处理链接本身，绝不跟随。
    let stat = fstatat_nofollow(dir, name)?;
    if stat.st_uid != uid
        || (depth == 0
            && stat.st_mode & libc::S_IFMT == libc::S_IFDIR
            && stat.st_mode & 0o7777 != 0o700)
    {
        return Err(denied("staging entry ownership is not confirmed"));
    }
    let kind = match stat.st_mode & libc::S_IFMT {
        libc::S_IFDIR => {
            let scan = open(dir, name, DIR)?;
            if (scan.metadata()?.dev(), scan.metadata()?.ino()) != (stat.st_dev, stat.st_ino) {
                return Err(changed());
            }
            list_names(&scan, |child| {
                recover_entry(&scan, child, uid, depth + 1, budget, clean)
            })?;
            EntryKind::Directory
        }
        libc::S_IFREG if stat.st_nlink == 1 => EntryKind::File,
        libc::S_IFLNK => EntryKind::Other,
        _ => return Err(denied("special or multiply-linked staging entry")),
    };
    if clean {
        let again = fstatat_nofollow(dir, name)?;
        if (again.st_dev, again.st_ino) != (stat.st_dev, stat.st_ino) {
            return Err(changed());
        }
        remove(dir, name, kind == EntryKind::Directory)?;
    }
    Ok(())
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    #[test]
    fn replace_hard_link_changes_only_the_requested_directory_entry() -> io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, symlink};

        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir(&base)?;
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let target = base.join("target.zip");
        let linked = base.join("linked.zip");
        std::fs::write(&target, b"original")?;
        std::fs::hard_link(&target, &linked)?;
        std::fs::create_dir(base.join("directory"))?;
        symlink(&target, base.join("symbolic-link"))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(base.join(".staging"))?;
        let root = File::open(&base)?;
        let staging = File::open(base.join(".staging"))?;
        for path in ["directory", "symbolic-link"] {
            assert!(
                StagedFile::new(&staging, Target::new(&root, path)?, WriteMode::Replace,).is_err()
            );
        }
        let mut writer = StagedFile::new(
            &staging,
            Target::new(&root, "target.zip")?,
            WriteMode::Replace,
        )?;
        writer.write(b"replacement")?;
        writer.commit()?;
        assert_eq!(std::fs::read(&target)?, b"replacement");
        assert_eq!(std::fs::read(&linked)?, b"original");
        assert_eq!(raw_entry(&root, "linked.zip")?.kind, EntryKind::File);
        Ok(())
    }

    /// B5：两个 IfRevision 写入同一旧版本可以在锁外交错通过慢速复核，
    /// 但持锁发布必须只成功一份：第二份在锁内改名前被复核拒绝，首份
    /// 更新不丢失；父目录在复核与发布之间被改名时发布同样拒绝。
    #[test]
    fn concurrent_if_revision_publish_rechecks_revision_and_parent() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let base = tempfile::tempdir()?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(base.path().join(".staging"))?;
        std::fs::write(base.path().join("data"), b"old")?;
        let root = File::open(base.path())?;
        let staging = File::open(base.path().join(".staging"))?;
        let revision = raw_entry(&root, "data")?.revision;
        let mut first = StagedFile::new(
            &staging,
            Target::new(&root, "data")?,
            WriteMode::IfRevision(revision.clone()),
        )?;
        let mut second = StagedFile::new(
            &staging,
            Target::new(&root, "data")?,
            WriteMode::IfRevision(revision),
        )?;
        first.write(b"first")?;
        second.write(b"second")?;
        // 交错：两份都在“锁外”慢速阶段通过复核，再依次进入持锁临界区。
        let prepared_first = first.prepare_publish(None)?;
        let prepared_second = second.prepare_publish(None)?;
        prepared_first.finish_publish()?;
        assert!(matches!(
            prepared_second.finish_publish(),
            Err(e) if e.kind() == io::ErrorKind::InvalidData
        ));
        assert_eq!(std::fs::read(base.path().join("data"))?, b"first");
        // 父目录在慢速复核之后、持锁发布之前被改名：发布必须拒绝。
        std::fs::create_dir(base.path().join("sub"))?;
        std::fs::write(base.path().join("sub/nested"), b"old")?;
        let nested = raw_entry(&root, "sub/nested")?.revision;
        let mut writer = StagedFile::new(
            &staging,
            Target::new(&root, "sub/nested")?,
            WriteMode::IfRevision(nested),
        )?;
        writer.write(b"new")?;
        let prepared = writer.prepare_publish(None)?;
        std::fs::rename(base.path().join("sub"), base.path().join("sub-moved"))?;
        assert!(prepared.finish_publish().is_err());
        assert_eq!(std::fs::read(base.path().join("sub-moved/nested"))?, b"old");
        Ok(())
    }

    #[test]
    fn only_container_publication_shares_new_files_with_the_verified_group() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let base = tempfile::tempdir()?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(base.path().join(".stage"))?;
        let mut root = Root::new(File::open(base.path())?, ".stage".into(), unsafe {
            libc::geteuid()
        })?;
        let host = root.writer("host", WriteMode::CreateNew)?;
        let group = host.file.metadata()?.gid();
        host.commit()?;
        assert_eq!(base.path().join("host").metadata()?.mode() & 0o777, 0o600);
        root.shared_gid = Some(group ^ 1);
        assert!(
            root.writer("foreign", WriteMode::CreateNew)?
                .commit()
                .is_err()
        );
        assert!(!base.path().join("foreign").exists());
        root.shared_gid = Some(group);
        let staged = root.writer("shared", WriteMode::CreateNew)?;
        assert_eq!(staged.file.metadata()?.mode() & 0o777, 0o600);
        staged.commit()?;
        assert_eq!(base.path().join("shared").metadata()?.mode() & 0o777, 0o660);
        Ok(())
    }

    #[test]
    fn recovery_keeps_unconfirmed_trees() -> io::Result<()> {
        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir(&base)?;
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let dir = File::open(&base)?;
        let valid = uuid::Uuid::new_v4().simple().to_string();
        let with_link = uuid::Uuid::new_v4().simple().to_string();
        let escaping = uuid::Uuid::new_v4().simple().to_string();
        let invalid = uuid::Uuid::new_v4().simple().to_string();
        for name in [&valid, &with_link, &escaping, &invalid] {
            mkdir(&dir, name, 0o700)?;
        }
        std::fs::write(base.join(&valid).join("owned"), b"staged")?;
        std::fs::create_dir(base.join(&with_link).join("lib"))?;
        std::fs::write(base.join(&with_link).join("lib/so"), b"so")?;
        std::os::unix::fs::symlink("lib/so", base.join(&with_link).join("current"))?;
        std::os::unix::fs::symlink("../keep", base.join(&escaping).join("link"))?;
        std::fs::write(base.join("keep"), b"outside")?;
        // 非 uuid 名的未知项仍被保留。
        std::fs::write(base.join("keep2"), b"outside")?;
        recover(&dir, unsafe { libc::geteuid() })?;
        assert!(!base.join(&valid).exists());
        // B5：暂存树内的合法与越界符号链接都只删链接本身，整树清理干净。
        assert!(!base.join(&with_link).exists());
        assert!(!base.join(&escaping).exists());
        assert_eq!(std::fs::read(base.join("keep"))?, b"outside");
        assert_eq!(std::fs::read(base.join("keep2"))?, b"outside");
        Ok(())
    }
}

pub(super) struct Root {
    pub dir: File,
    pub staging: File,
    pub(super) shared_gid: Option<u32>,
    hidden: String,
    instance: Option<std::sync::Arc<Scope>>,
}

struct Scope {
    parent: File,
    path: String,
    proof: crate::DirectoryProof,
    owner: u32,
}
impl Scope {
    fn check(&self) -> io::Result<()> {
        let current = open(&self.parent, &self.path, DIR)?;
        if crate::linux::binding::proof(&current)? != self.proof {
            return Err(changed());
        }
        Ok(())
    }
}
impl Root {
    pub(super) fn new(dir: File, hidden: String, uid: u32) -> io::Result<Self> {
        if relative_components(&hidden)?.len() != 1 {
            return Err(invalid("invalid staging name"));
        }
        let staging = open(&dir, &hidden, DIR)?;
        let m = staging.metadata()?;
        if m.uid() != uid || m.mode() & 0o7777 != 0o700 {
            return Err(denied(
                "staging directory must be owned exclusively by executor",
            ));
        }
        os(unsafe { libc::flock(staging.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) })?;
        recover(&staging, uid)?;
        Ok(Self {
            dir,
            staging,
            shared_gid: None,
            hidden,
            instance: None,
        })
    }
    pub(super) fn instance(
        &self,
        path: &str,
        proof: crate::DirectoryProof,
        owner: u32,
    ) -> io::Result<Self> {
        let path = self.path(path)?;
        if path == "." || proof.birth.is_none() {
            return Err(denied("实例根须为可核实的独立工作目录，不能使用文件授权根"));
        }
        let dir = open(&self.dir, path, DIR)?;
        if crate::linux::binding::proof(&dir)? != proof {
            return Err(changed());
        }
        Ok(Self {
            dir,
            staging: self.staging.try_clone()?,
            shared_gid: self.shared_gid,
            hidden: self.hidden.clone(),
            instance: Some(std::sync::Arc::new(Scope {
                parent: self.dir.try_clone()?,
                path: path.into(),
                proof,
                owner,
            })),
        })
    }
    pub(super) fn check(&self) -> io::Result<()> {
        if let Some(instance) = &self.instance {
            instance.check()?;
        }
        Ok(())
    }
    fn path<'a>(&self, path: &'a str) -> io::Result<&'a str> {
        let path = if self.instance.is_some() {
            path
        } else {
            path.strip_prefix('/').unwrap_or(path)
        };
        if path.is_empty() {
            return Ok(".");
        }
        let parts = relative_components(path)?;
        if parts[0].starts_with(".gsm-file-staging-") || parts[0] == self.hidden {
            return Err(denied("reserved staging directory"));
        }
        Ok(path)
    }
    pub(super) fn stat(&self, path: &str) -> io::Result<Entry> {
        let path = self.path(path)?;
        entry(
            &open(&self.dir, path, libc::O_PATH)?.metadata()?,
            path.rsplit('/').next().unwrap().to_string(),
        )
    }
    pub(super) fn read(&self, path: &str) -> io::Result<(File, Entry)> {
        file(&self.dir, self.path(path)?)
    }
    pub(super) fn list(
        &self,
        path: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<Vec<Entry>> {
        if !(1..=crate::MAX_PAGE_SIZE).contains(&limit) {
            return Err(invalid("invalid page size"));
        }
        let path = self.path(path)?;
        let dir = open(&self.dir, path, DIR)?;
        crate::list_page(
            after,
            limit,
            self.instance.is_some(),
            |again, visit| {
                // fdopendir 使用 dup，共享目录偏移；补页要从已固定目录重新打开。
                let reset = again.then(|| open(&dir, ".", DIR)).transpose()?;
                list_names(reset.as_ref().unwrap_or(&dir), |name| {
                    if path == "."
                        && (name == self.hidden || name.starts_with(".gsm-file-staging-"))
                    {
                        return Ok(());
                    }
                    visit(name)
                })
            },
            |name| match raw_entry(&dir, name) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(Some(Entry {
                    name: name.into(),
                    kind: EntryKind::Other,
                    size: 0,
                    modified_ms: None,
                    revision: String::new(),
                    identity: String::new(),
                })),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                result => result.map(Some),
            },
        )
    }
    pub(super) fn metadata_page(&self, path: &str, offset: i64) -> io::Result<crate::MetadataPage> {
        let path = self.path(path)?;
        let dir = open(&self.dir, path, DIR)?;
        let mut entries = Vec::new();
        let next = names_chunk(&dir, offset, 128, |name| {
            if path == "." && (name == self.hidden || name.starts_with(".gsm-file-staging-")) {
                return Ok(());
            }
            // O_PATH 既不读取正文也不打开设备；openat2 保留原 NO_XDEV 和 NO_SYMLINKS。
            let file = match open(&dir, name, libc::O_PATH) {
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        || (e.kind() == io::ErrorKind::PermissionDenied
                            && e.raw_os_error().is_none()) =>
                {
                    return Ok(());
                }
                result => result?,
            };
            let meta = file.metadata()?;
            let kind = if meta.is_dir() {
                EntryKind::Directory
            } else if meta.is_file() {
                EntryKind::File
            } else {
                return Ok(());
            };
            entries.push((name.to_owned(), kind, meta.len()));
            Ok(())
        })?;
        Ok(crate::MetadataPage { entries, next })
    }
    fn target(&self, path: &str) -> io::Result<Target> {
        let mut target = Target::new(&self.dir, self.path(path)?)?;
        target.instance = self.instance.clone();
        target.shared_gid = self.shared_gid;
        Ok(target)
    }
    pub(super) fn mkdir(&self, path: &str) -> io::Result<()> {
        let t = self.target(path)?;
        t.check()?;
        if let Some(scope) = &self.instance {
            return self
                .create_bound_directory(
                    path,
                    &crate::linux::binding::proof(&t.parent)?,
                    scope.owner,
                )
                .map(drop);
        }
        mkdir(&t.parent, &t.name, 0o777)?;
        sync(&t.parent)
    }
    pub(super) fn move_directory(
        &self,
        from: &str,
        to: &str,
        expected: &crate::DirectoryProof,
    ) -> io::Result<()> {
        let a = self.target(from)?;
        let b = self.target(to)?;
        let check = |t: &Target| -> io::Result<()> {
            if expected.birth.is_none()
                || crate::linux::binding::proof(&open(&t.parent, &t.name, DIR)?)? != *expected
            {
                return Err(changed());
            }
            Ok(())
        };
        a.check()?;
        b.check()?;
        check(&a)?;
        move_at(&a.parent, &a.name, &b.parent, &b.name, false)?;
        sync(&a.parent)?;
        sync(&b.parent)?;
        check(&b)
    }
    pub(super) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let a = self.target(from)?;
        let b = self.target(to)?;
        if self.instance.is_some() {
            return bound::instance_move(&self.staging, &a, &b, None, None);
        }
        let original = raw_entry(&a.parent, &a.name)?;
        a.check()?;
        b.check()?;
        if original.identity != raw_entry(&a.parent, &a.name)?.identity {
            return Err(changed());
        }
        move_at(&a.parent, &a.name, &b.parent, &b.name, false)?;
        sync(&a.parent)?;
        sync(&b.parent)
    }
    pub(super) fn instance_move(
        &self,
        from: &str,
        to: &str,
        source: &str,
        target: Option<&str>,
    ) -> io::Result<()> {
        if self.instance.is_none()
            || from == to
            || source.len() > 256
            || target.is_some_and(|v| v.len() > 256)
        {
            return Err(invalid("实例条件移动的作用域、路径或版本无效"));
        }
        bound::instance_move(
            &self.staging,
            &self.target(from)?,
            &self.target(to)?,
            Some(source),
            target,
        )
    }
    pub(super) fn delete(
        &self,
        path: &str,
        directory: bool,
        expected: Option<&str>,
    ) -> io::Result<()> {
        let t = self.target(path)?;
        t.check()?;
        if self.instance.is_some() {
            return bound::instance_delete(&self.staging, &t, directory, expected);
        }
        let actual = raw_entry(&t.parent, &t.name)?;
        if expected.is_some_and(|id| id != actual.identity) {
            return Err(changed());
        }
        if (actual.kind == EntryKind::Directory) != directory {
            return Err(invalid("file/directory mismatch"));
        }
        remove(&t.parent, &t.name, directory)?;
        sync(&t.parent)
    }
    pub(super) fn writer(&self, path: &str, mode: WriteMode) -> io::Result<StagedFile> {
        StagedFile::new(&self.staging, self.target(path)?, mode)
    }
    pub(super) fn import_directory(
        &self,
        path: &str,
        proof: crate::DirectoryProof,
        owner: u32,
    ) -> io::Result<StagedDirectory> {
        let mut target = self.target(path)?;
        if proof.birth.is_none() || crate::linux::binding::proof(&target.parent)? != proof {
            return Err(changed());
        }
        // 仅新树使用已认证服务账号的属主，与创建实例一致；绝不采用包内 UID/GID。
        target.instance = Some(std::sync::Arc::new(Scope {
            parent: self.dir.try_clone()?,
            path: target.dirname.clone(),
            proof,
            owner,
        }));
        target.check()?;
        StagedDirectory::new_exclusive(&self.staging, target)
    }
    pub(super) fn directory(&self, path: &str) -> io::Result<StagedDirectory> {
        let target = if self.path(path)? == "." {
            Target {
                root: self.dir.try_clone()?,
                parent: self.dir.try_clone()?,
                dirname: ".".into(),
                name: ".".into(),
                instance: self.instance.clone(),
                shared_gid: self.shared_gid,
            }
        } else {
            self.target(path)?
        };
        StagedDirectory::new(&self.staging, target)
    }
}

struct Target {
    root: File,
    parent: File,
    dirname: String,
    name: String,
    instance: Option<std::sync::Arc<Scope>>,
    shared_gid: Option<u32>,
}
impl Target {
    fn new(root: &File, path: &str) -> io::Result<Self> {
        relative_components(path)?;
        let (dirname, name) = path.rsplit_once('/').unwrap_or((".", path));
        let parent = open(root, dirname, DIR)?;
        Ok(Self {
            root: root.try_clone()?,
            parent,
            dirname: dirname.into(),
            name: name.into(),
            instance: None,
            shared_gid: None,
        })
    }
    fn check(&self) -> io::Result<()> {
        if let Some(scope) = &self.instance {
            scope.check()?;
        }
        if !same(
            &open(&self.root, &self.dirname, DIR)?.metadata()?,
            &self.parent.metadata()?,
        ) {
            return Err(changed());
        }
        Ok(())
    }
}

pub(super) struct StagedFile {
    file: File,
    dir: File,
    name: String,
    target: Target,
    mode: WriteMode,
    original: Option<Entry>,
    /// 克隆写入完成后按源文件的权限位发布（严格剥离 setuid/setgid/sticky）。
    clone_mode: Option<u32>,
    live: bool,
}
impl StagedFile {
    fn new(staging: &File, target: Target, mode: WriteMode) -> io::Result<Self> {
        if target.instance.is_some() && mode == WriteMode::Replace {
            return Err(invalid("实例操作不支持无条件覆盖"));
        }
        target.check()?;
        let current = match if mode == WriteMode::Replace {
            raw_replace_entry(&target.parent, &target.name)
        } else {
            raw_entry(&target.parent, &target.name)
        } {
            Ok(e) => Some(e),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if matches!(mode, WriteMode::CreateNew) && current.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if let WriteMode::IfRevision(expected) = &mode {
            if current.as_ref().is_none_or(|e| &e.revision != expected) {
                return Err(changed());
            }
        }
        if current.as_ref().is_some_and(|e| e.kind != EntryKind::File) {
            return Err(invalid("replacement target is not a regular file"));
        }
        let dir = staging.try_clone()?;
        let name = uuid::Uuid::new_v4().simple().to_string();
        let cname = c(&name)?;
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                cname.as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_EXCL | libc::O_CREAT,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file: unsafe { File::from_raw_fd(fd) },
            dir,
            name,
            target,
            mode,
            original: current,
            clone_mode: None,
            live: true,
        })
    }
    pub(super) fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)
    }
    pub(super) fn commit(self) -> io::Result<Entry> {
        self.prepare_publish(None)?.finish_publish()
    }
    pub(super) fn commit_before(self, unix_ms: u64) -> io::Result<Entry> {
        self.prepare_commit_before(unix_ms)?.finish_publish()
    }
    /// B5：到期发布的入口守卫；守卫失败在锁外阶段即原样返回确定错误。
    pub(super) fn prepare_commit_before(self, unix_ms: u64) -> io::Result<PreparedFile> {
        if self.target.instance.is_none() || self.mode == WriteMode::Replace {
            return Err(invalid("到期发布仅允许实例上传新文件或按版本替换"));
        }
        self.prepare_publish(Some(unix_ms))
    }
    /// B5 第一阶段（不持全局锁）：目标与原件复核、属主/权限恢复与整文件刷盘。
    /// 单文件 fsync 绝不持有执行器全局操作锁。
    pub(super) fn prepare_publish(self, before: Option<u64>) -> io::Result<PreparedFile> {
        self.target.check()?;
        if let Some(original) = &self.original {
            let (source, current) = if self.mode == WriteMode::Replace {
                replacement_file(&self.target.parent, &self.target.name)?
            } else {
                file(&self.target.parent, &self.target.name)?
            };
            if current.revision != original.revision {
                return Err(changed());
            }
            preserve(&source, &self.file)?;
            self.target.check()?;
            let actual = if self.mode == WriteMode::Replace {
                raw_replace_entry(&self.target.parent, &self.target.name)?
            } else {
                raw_entry(&self.target.parent, &self.target.name)?
            };
            if actual.revision != original.revision {
                return Err(changed());
            }
        } else {
            if let Some(scope) = &self.target.instance {
                change_owner(&self.file, scope.owner)?;
            }
            if let Some(gid) = self.target.shared_gid {
                if self.file.metadata()?.gid() != gid {
                    return Err(denied(
                        "暂存文件组与容器数据组不符，未发布；请核对挂载后重试",
                    ));
                }
                // 只调整尚未发布的新文件，避免 chmod 同时激活暂存目录继承的具名 ACL。
                clear_acl(&self.file)?;
                os(unsafe { libc::fchmod(self.file.as_raw_fd(), 0o660) })?;
            }
        }
        if let Some(mode) = self.clone_mode {
            os(unsafe { libc::fchmod(self.file.as_raw_fd(), mode) })?;
        }
        self.file.sync_all()?;
        if let Some(unix_ms) = before {
            crate::check_publish_time(unix_ms)?;
        }
        Ok(PreparedFile {
            staged: self,
            before,
        })
    }
    pub(super) fn abort(mut self) -> io::Result<()> {
        remove(&self.dir, &self.name, false)?;
        self.live = false;
        Ok(())
    }
}
/// B5：已刷盘待发布的暂存文件状态；持锁后仅进入极短改名临界区。
pub(super) struct PreparedFile {
    staged: StagedFile,
    before: Option<u64>,
}
impl PreparedFile {
    /// B5 第二阶段（持锁极短临界区）：发布改名、目录同步与回执修订刷新。
    pub(super) fn finish_publish(self) -> io::Result<Entry> {
        let mut staged = self.staged;
        let before = self.before;
        let mut result = entry(&staged.file.metadata()?, staged.target.name.clone())?;
        if staged.target.instance.is_some() {
            let backup = bound::publish_scoped(
                &staged.dir,
                &staged.name,
                &staged.target,
                staged.original.as_ref().map(|e| e.revision.as_str()),
                || before.map(crate::check_publish_time).transpose().map(drop),
            )?;
            staged.live = false;
            bound::finish_publish(&staged.dir, &staged.target, backup, None)?;
        } else {
            // B5：慢速阶段在锁外完成复核后，锁内改名前必须再复核：目标
            // 父目录未被改名换身（dirname 重解析与句柄同身份），且目标
            // 条目仍处于开写时核对的版本（IfRevision/Replace）或仍不存在
            // （CreateNew）。两个 IfRevision 写入同一旧版本在锁外交错通过
            // 复核后，后发布者在此被拒，首份更新不再丢失。
            staged.target.check()?;
            // 用与慢速复核一致的 replacement 语义重读目标（允许既有硬链接），
            // 版本或存在性不符即拒绝，不透传特殊对象。
            match &staged.original {
                Some(original) => {
                    let current = raw_replace_entry(&staged.target.parent, &staged.target.name)?;
                    if current.revision != original.revision {
                        return Err(changed());
                    }
                }
                None => {
                    if raw_replace_entry(&staged.target.parent, &staged.target.name).is_ok() {
                        return Err(io::ErrorKind::AlreadyExists.into());
                    }
                }
            }
            move_at(
                &staged.dir,
                &staged.name,
                &staged.target.parent,
                &staged.target.name,
                staged.original.is_some() && staged.mode != WriteMode::CreateNew,
            )?;
            staged.live = false;
            sync(&staged.target.parent)?;
            sync(&staged.dir)?;
        }
        result.revision = entry(
            &staged
                .file
                .metadata()
                .map_err(|e| io::Error::new(io::ErrorKind::ConnectionAborted, e))?,
            result.name.clone(),
        )
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionAborted, e))?
        .revision;
        Ok(result)
    }
}
impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.live {
            let _ = remove(&self.dir, &self.name, false);
        }
    }
}

fn change_owner(file: &File, owner: u32) -> io::Result<()> {
    if file.metadata()?.uid() != owner {
        os(unsafe { libc::fchown(file.as_raw_fd(), owner, u32::MAX) })?;
    }
    Ok(())
}

fn clear_acl(file: &File) -> io::Result<()> {
    if unsafe { libc::fremovexattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr()) } != 0 {
        let error = io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) {
            return Err(error);
        }
    }
    Ok(())
}

fn preserve(source: &File, dest: &File) -> io::Result<()> {
    let m = source.metadata()?;
    if m.mode() & 0o7000 != 0 {
        return Err(unsupported("cannot preserve special mode bits"));
    }
    let capability = c"security.capability";
    let has_cap = unsafe {
        libc::fgetxattr(
            source.as_raw_fd(),
            capability.as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    if has_cap >= 0 {
        return Err(unsupported("cannot preserve file capabilities"));
    }
    let err = io::Error::last_os_error();
    if !matches!(err.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) {
        return Err(err);
    }
    os(unsafe { libc::fchown(dest.as_raw_fd(), m.uid(), m.gid()) })?;
    os(unsafe { libc::fchmod(dest.as_raw_fd(), m.mode() & 0o777) })?;
    let acl = c"system.posix_acl_access";
    let n = unsafe { libc::fgetxattr(source.as_raw_fd(), acl.as_ptr(), std::ptr::null_mut(), 0) };
    if n < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => clear_acl(dest),
            _ => Err(error),
        };
    }
    if n > 64 * 1024 {
        return Err(invalid("POSIX ACL is too large"));
    }
    let mut bytes = vec![0u8; n as usize];
    let actual = unsafe {
        libc::fgetxattr(
            source.as_raw_fd(),
            acl.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if actual < 0 {
        return Err(io::Error::last_os_error());
    }
    if actual != n {
        return Err(changed());
    }
    os(unsafe {
        libc::fsetxattr(
            dest.as_raw_fd(),
            acl.as_ptr(),
            bytes.as_ptr().cast(),
            bytes.len(),
            0,
        )
    })
}

pub(super) struct StagedDirectory {
    staging: File,
    dir: File,
    name: String,
    target: Target,
    merge: Option<File>,
    live: bool,
}
// Only operate on executor-private staged objects, never chmod a supplied live path.
fn align_tree(file: &File, owner: &Metadata, depth: usize, left: &mut usize) -> io::Result<()> {
    if depth > 64 || *left == 0 {
        return Err(invalid("发布树超出深度或条目上限"));
    }
    *left -= 1;
    let meta = file.metadata()?;
    let directory = allowed(&meta)? == EntryKind::Directory;
    if directory {
        list_names(file, |name| {
            let child = open(file, name, READ | libc::O_NOFOLLOW)?;
            align_tree(&child, owner, depth + 1, left)
        })?;
    }
    let mode = if directory { 0o755 } else { 0o644 };
    if (meta.uid(), meta.gid()) != (owner.uid(), owner.gid()) {
        os(unsafe { libc::fchown(file.as_raw_fd(), owner.uid(), owner.gid()) }).map_err(|e| {
            io::Error::new(e.kind(), format!("无法继承目录属主，检查 CAP_CHOWN：{e}"))
        })?;
    }
    os(unsafe { libc::fchmod(file.as_raw_fd(), mode) })?;
    let current = file.metadata()?;
    if (current.uid(), current.gid(), current.mode() & 0o7777) != (owner.uid(), owner.gid(), mode) {
        return Err(denied("发布树属主或写权限校验失败"));
    }
    file.sync_all()
}
impl StagedDirectory {
    pub(super) fn proof(&self) -> io::Result<crate::DirectoryProof> {
        crate::linux::binding::proof(&self.dir)
    }

    pub(super) fn commit_inheriting(mut self, root: &Root, reference: &str) -> io::Result<()> {
        if self.target.instance.is_none() || self.merge.is_some() {
            return Err(denied("权限继承仅适用于新实例目录"));
        }
        let path = root.path(reference)?;
        let owner = match open(&root.dir, path, DIR) {
            Ok(source) => source.metadata()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => root.dir.metadata()?,
            Err(e) => return Err(e),
        };
        if path != "." {
            let mut parent = root.dir.try_clone()?;
            let mut components = relative_components(path)?;
            components.pop();
            for next in std::iter::once(".").chain(components) {
                parent = open(&parent, next, DIR)?;
                let m = parent.metadata()?;
                let execute = if owner.uid() == m.uid() {
                    0o100
                } else if owner.gid() == m.gid() {
                    0o010
                } else {
                    0o001
                };
                if m.mode() & execute == 0 {
                    return Err(denied("目标世界属主无法进入父目录"));
                }
            }
        }
        if owner.mode() & 0o700 != 0o700 {
            return Err(denied("目标目录属主缺少读写或进入权限"));
        }
        align_tree(&self.dir, &owner, 0, &mut 16384)?;
        self.target.check()?;
        move_at(
            &self.staging,
            &self.name,
            &self.target.parent,
            &self.target.name,
            false,
        )?;
        self.live = false;
        sync(&self.target.parent)?;
        sync(&self.staging)
    }

    fn new(staging: &File, target: Target) -> io::Result<Self> {
        Self::create(staging, target, false)
    }
    fn new_exclusive(staging: &File, target: Target) -> io::Result<Self> {
        Self::create(staging, target, true)
    }
    fn create(staging: &File, target: Target, exclusive: bool) -> io::Result<Self> {
        let merge = match open(&target.parent, &target.name, DIR) {
            Ok(dir) => Some(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if exclusive && merge.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "目标目录已存在，无法克隆",
            ));
        }
        let staging = staging.try_clone()?;
        let name = uuid::Uuid::new_v4().simple().to_string();
        mkdir(&staging, &name, 0o700)?;
        let dir = match open(&staging, &name, DIR) {
            Ok(dir) => dir,
            Err(e) => {
                let _ = remove(&staging, &name, true);
                return Err(e);
            }
        };
        Ok(Self {
            staging,
            dir,
            name,
            target,
            merge,
            live: true,
        })
    }
    pub(super) fn mkdir(&self, path: &str) -> io::Result<()> {
        let t = Target::new(&self.dir, path)?;
        mkdir(&t.parent, &t.name, 0o777)?;
        if let Some(scope) = &self.target.instance {
            change_owner(&open(&t.parent, &t.name, DIR)?, scope.owner)?;
        }
        Ok(())
    }
    pub(super) fn writer(&self, path: &str) -> io::Result<StagedFile> {
        let mut target = Target::new(&self.dir, path)?;
        target.instance = self.target.instance.clone();
        target.shared_gid = self.target.shared_gid;
        StagedFile::new(&self.staging, target, WriteMode::CreateNew)
    }
    pub(super) fn publish_child(&self, path: &str) -> io::Result<()> {
        if relative_components(path)?.len() != 1 {
            return Err(invalid("expected a top-level entry"));
        }
        let merge = self
            .merge
            .as_ref()
            .ok_or_else(|| invalid("merge directory did not exist at staging"))?;
        self.target.check()?;
        if !same(
            &open(&self.target.parent, &self.target.name, DIR)?.metadata()?,
            &merge.metadata()?,
        ) {
            return Err(changed());
        }
        self.target.check()?;
        move_at(&self.dir, path, merge, path, false)?;
        sync(merge)?;
        sync(&self.dir)
    }
    pub(super) fn commit(mut self) -> io::Result<()> {
        let result = self.publish();
        if let Err(error) = result {
            if self.live {
                self.abort().map_err(|cleanup| {
                    io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("发布失败：{error}；无法确认目录暂存已清理：{cleanup}"),
                    )
                })?;
            }
            return Err(error);
        }
        Ok(())
    }
    fn publish(&mut self) -> io::Result<()> {
        if self.target.name == "." {
            return Err(invalid("cannot replace the authorization root"));
        }
        self.target.check()?;
        if let Some(scope) = &self.target.instance {
            change_owner(&self.dir, scope.owner)?;
        }
        self.dir.sync_all()?;
        self.target.check()?;
        move_at(
            &self.staging,
            &self.name,
            &self.target.parent,
            &self.target.name,
            false,
        )?;
        self.live = false;
        sync(&self.target.parent)?;
        sync(&self.staging)
    }
    pub(super) fn abort(mut self) -> io::Result<()> {
        self.clean()?;
        self.live = false;
        Ok(())
    }
    /// B5 第一阶段（不持全局锁）：只遍历清理私有暂存树内容；
    /// 共享暂存根上的目录项删除留给锁内的 `abort_after_clean`。
    pub(super) fn clean_tree_only(&self) -> io::Result<()> {
        clean_tree(&self.dir, 0)
    }
    /// B5 第二阶段（持锁极短临界区）：删除共享暂存根上的目录项并结束事务。
    pub(super) fn abort_after_clean(mut self) -> io::Result<()> {
        remove(&self.staging, &self.name, true)?;
        self.live = false;
        Ok(())
    }
    fn clean(&self) -> io::Result<()> {
        clean_tree(&self.dir, 0)?;
        remove(&self.staging, &self.name, true)
    }
}
impl Drop for StagedDirectory {
    fn drop(&mut self) {
        if self.live {
            let _ = self.clean();
        }
    }
}
fn clean_tree(dir: &File, depth: usize) -> io::Result<()> {
    if depth > 128 {
        return Err(invalid("staging directory depth exceeded"));
    }
    let scan = open(dir, ".", DIR)?;
    list_names(&scan, |name| {
        // 符号链接本身直接 unlinkat 删除，绝不跟随（B5：清理不被链接阻塞）。
        let stat = fstatat_nofollow(dir, name)?;
        let kind = stat.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            return remove(dir, name, false);
        }
        if kind == libc::S_IFDIR {
            let sub = open(dir, name, DIR)?;
            // StageChmod 可能已把暂存子目录收紧为 0o555；非 root 进程
            // unlinkat 其子项需要目录写权限，否则 EACCES 残留暂存树。
            // 清空前先按句柄恢复 0o700：只作用于私有暂存树内正在销毁的
            // 目录句柄，绝不触碰已发布或外部目录。
            let _ = unsafe { libc::fchmod(sub.as_raw_fd(), 0o700) };
            clean_tree(&sub, depth + 1)?;
        } else if kind != libc::S_IFREG {
            return Err(denied("special staging entry cannot be confirmed"));
        }
        remove(dir, name, kind == libc::S_IFDIR)
    })
}

#[cfg(test)]
#[test]
fn publish_aligns_private_tree_and_refuses_links() -> io::Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let d = tempfile::tempdir()?;
    let owner = File::open(d.path())?;
    let path = d.path().join("new");
    std::fs::create_dir(&path)?;
    let file = path.join("data");
    std::fs::write(&file, b"world")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o6755))?;
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        // A single-ID user namespace has no mapping for nobody. Still test
        // all mode bits and link rejection in that namespace.
        if let Err(e) = os(unsafe { libc::fchown(owner.as_raw_fd(), 65534, 65534) })
            && !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EPERM))
        {
            return Err(e);
        }
    }
    let m = owner.metadata()?;
    align_tree(&File::open(&path)?, &m, 0, &mut 10)?;
    for (p, mode) in [(&path, 0o755), (&file, 0o644)] {
        let meta = p.metadata()?;
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o7777),
            (m.uid(), m.gid(), mode)
        );
    }
    symlink(&file, path.join("link"))?;
    assert!(align_tree(&File::open(&path)?, &m, 0, &mut 10).is_err());
    Ok(())
}
