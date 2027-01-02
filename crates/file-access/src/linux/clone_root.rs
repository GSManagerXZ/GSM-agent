//! 执行器侧的目录克隆原语：源端扫描、暂存写入与属主继承发布。
//! 全部操作经 `openat2` 限定在授权根内，不跟随链接、不跨挂载点。
//! 克隆源端读取一律相对 CloneBegin 固定的源目录句柄解析。

use super::{
    DIR, READ, StagedDirectory, Target, WriteMode, c, entry_kind, fstatat_nofollow, list_names,
    mkdir, move_at, open, os, sync,
};
use crate::clone::{CloneKind, CloneNode};
use crate::{Entry, EntryKind, changed, invalid, relative_components, unsupported};
use std::{fs::File, io, os::fd::AsRawFd, os::unix::fs::MetadataExt};

impl super::Root {
    /// 单层扫描：相对固定的源目录句柄按名字顺序返回一页条目及真实身份。
    pub(crate) fn clone_list(
        &self,
        source: &File,
        rel: &str,
        after: Option<&str>,
        limit: usize,
        exclude_top_level: &[String],
    ) -> io::Result<Vec<CloneNode>> {
        if !(1..=crate::MAX_PAGE_SIZE).contains(&limit) {
            return Err(invalid("invalid page size"));
        }
        let dir = open(source, rel, DIR)?;
        let root_dev = source.metadata()?.dev();
        crate::list_page(
            after,
            limit,
            false,
            |_, visit| list_names(&dir, visit),
            |name| {
                if rel == "." && exclude_top_level.iter().any(|item| item == name) {
                    return Ok(None);
                }
                clone_inspect(&dir, name, root_dev).map(Some)
            },
        )
    }

    /// 相对固定源目录句柄读取任意硬链接计数的普通文件；仍拒绝链接路径与特殊对象。
    pub(crate) fn read_clone(&self, source: &File, rel: &str) -> io::Result<(File, Entry)> {
        let file = open(source, rel, READ)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(invalid("not a regular file"));
        }
        let entry = entry_kind(
            &meta,
            rel.rsplit('/').next().unwrap_or_default().into(),
            EntryKind::File,
        )?;
        Ok((file, entry))
    }

    /// 克隆复核用的身份读取：相对固定句柄，允许任意硬链接计数的普通文件与目录。
    pub(crate) fn stat_clone(&self, source: &File, rel: &str) -> io::Result<Entry> {
        let object = open(source, rel, libc::O_PATH)?;
        let meta = object.metadata()?;
        let kind = if meta.is_dir() {
            EntryKind::Directory
        } else if meta.is_file() {
            EntryKind::File
        } else {
            return Err(invalid("not a regular file or directory"));
        };
        Ok(entry_kind(
            &meta,
            rel.rsplit('/').next().unwrap_or_default().into(),
            kind,
        )?)
    }

    /// 建立克隆事务：核对源/目标、防护自递归、创建独占暂存目录，并返回
    /// 固定的源目录句柄供整个会话复用（B3：源端绝不按路径重开）。
    pub(crate) fn clone_stage(
        &self,
        source: &str,
        target: &str,
        expected: Option<&crate::DirectoryProof>,
    ) -> io::Result<CloneSession> {
        let source_path = self.path(source)?;
        if source_path == "." {
            return Err(invalid("源目录不能是文件授权根"));
        }
        let target_path = self.path(target)?;
        if target_path == "." {
            return Err(invalid("目标目录不能是文件授权根"));
        }
        // 打开并校验源目录后把句柄固定进会话；之后所有克隆读取相对它解析。
        let source_dir = open(&self.dir, source_path, DIR)?;
        let meta = source_dir.metadata()?;
        let proof = crate::linux::binding::proof(&source_dir)?;
        if expected.is_some_and(|expected| *expected != proof) {
            return Err(changed());
        }
        let target = self.target(target_path)?;
        match super::raw_entry(&target.parent, &target.name) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "目标目录已存在，无法克隆",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let source_id = (meta.dev(), meta.ino());
        if target.dirname != "." {
            let mut current = self.dir.try_clone()?;
            for part in relative_components(&target.dirname)? {
                current = open(&current, part, DIR)?;
                let meta = current.metadata()?;
                if (meta.dev(), meta.ino()) == source_id {
                    return Err(invalid("目标目录位于源目录内部，无法克隆"));
                }
            }
        }
        let staged = StagedDirectory::new_exclusive(&self.staging, target)?;
        Ok(CloneSession {
            staged,
            proof,
            owner: (meta.uid(), meta.gid()),
            source: source_dir,
            source_path: source_path.to_string(),
        })
    }
}

/// CloneBegin 的完整会话产物；由 server 装配进 CloneContext。
pub(crate) struct CloneSession {
    pub(crate) staged: StagedDirectory,
    pub(crate) proof: crate::DirectoryProof,
    pub(crate) owner: (u32, u32),
    /// 固定的源目录句柄：会话内克隆读取全部相对它解析。
    pub(crate) source: File,
    /// 授权根内的规范化源路径，发布前据此复核路径未被移换。
    pub(crate) source_path: String,
}

impl StagedDirectory {
    /// 暂存树内的目录创建：先按可写权限建立，精确权限在发布前恢复。
    pub(crate) fn mkdir_mode(&self, path: &str, mode: u32) -> io::Result<()> {
        let t = Target::new(&self.dir, path)?;
        mkdir(&t.parent, &t.name, (mode & 0o777) | 0o700)
    }

    /// 克隆使用的暂存文件写入：发布时按源权限位收紧（剥离特殊位）。
    pub(crate) fn writer_mode(&self, path: &str, mode: u32) -> io::Result<super::StagedFile> {
        if self.target.instance.is_some() {
            // 导入不照搬源属主、读写权限或特殊位；仅叠加源执行位到本机新文件策略。
            let mut file = self.writer(path)?;
            super::clear_acl(&file.file)?;
            let base = if self.target.shared_gid.is_some() {
                0o660
            } else {
                0o600
            };
            file.clone_mode = Some(base | (mode & 0o111));
            return Ok(file);
        }
        let mut target = Target::new(&self.dir, path)?;
        target.instance = self.target.instance.clone();
        let mut file = super::StagedFile::new(&self.staging, target, WriteMode::CreateNew)?;
        file.clone_mode = Some(mode & 0o777);
        Ok(file)
    }

    /// 暂存树内的相对符号链接重建；链接文本已在插件侧做过边界校验。
    pub(crate) fn symlink(&self, path: &str, link: &str) -> io::Result<()> {
        if link.is_empty() || link.len() > crate::clone::MAX_CLONE_PATH || link.contains('\0') {
            return Err(invalid("符号链接目标无效"));
        }
        let t = Target::new(&self.dir, path)?;
        let target = c(link)?;
        let cname = c(&t.name)?;
        os(unsafe { libc::symlinkat(target.as_ptr(), t.parent.as_raw_fd(), cname.as_ptr()) })
    }

    /// 发布前的精确权限恢复；目录按自底向上顺序调用，避免只读目录阻塞。
    pub(crate) fn chmod(&self, path: &str, mode: u32) -> io::Result<()> {
        let t = Target::new(&self.dir, path)?;
        let stat = fstatat_nofollow(&t.parent, &t.name)?;
        let kind = stat.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            return Err(invalid("符号链接不需要权限位"));
        }
        let flags = if kind == libc::S_IFDIR { DIR } else { READ };
        let object = open(&t.parent, &t.name, flags)?;
        os(unsafe { libc::fchmod(object.as_raw_fd(), mode & 0o777) })
    }

    /// B5 第一阶段（不持全局锁）：整树属主继承、根权限恢复与整树刷盘。
    /// 大树遍历与刷盘绝不持有执行器全局操作锁，避免拖垮并行普通请求
    /// 与发布后绑定回读。
    pub(crate) fn prepare_clone_commit(
        self,
        context: &super::super::server::CloneContext,
    ) -> io::Result<PreparedCloneCommit> {
        if self.target.instance.is_some() {
            return Err(unsupported("克隆发布不适用于实例作用域"));
        }
        // B4：发布前对暂存树内全部符号链接做整体链式展开复核。
        crate::clone::verify_link_chains(&context.staged_links, false)?;
        // B3：属主与根权限参照取自已固定的源目录句柄，不信任可替换的路径。
        let pinned = context.source.metadata()?;
        let owner = (pinned.uid(), pinned.gid());
        // B8：源根目录权限位严格剥离 setuid/setgid/sticky 后留待发布前恢复。
        let root_mode = pinned.mode() & 0o777;
        chown_tree(&self.dir, owner, 0)?;
        // B8：全部子项写入、属主继承与子目录权限恢复完成后，先只恢复到
        // root_mode | 0o700：非 root 进程跨父目录 move_at 发布目录时内核要
        // 改写被移动目录内部的 `..` 项，要求其自身保持所有者可写，否则
        // renameat2 返回 EACCES（ubuntu 非 root CI 与非 root 执行器必现）。
        // 最终权限位（如 0o555）在原子发布成功后按固定句柄恢复。
        os(unsafe { libc::fchmod(self.dir.as_raw_fd(), root_mode | 0o700) })?;
        self.dir.sync_all()?;
        Ok(PreparedCloneCommit {
            staged: self,
            source_path: context.source_path.clone(),
            proof: context.proof.clone(),
            root_mode,
        })
    }
}

/// B5：锁外准备完成的克隆发布状态；持锁后仅进入极短发布临界区。
pub(crate) struct PreparedCloneCommit {
    staged: StagedDirectory,
    source_path: String,
    proof: crate::DirectoryProof,
    /// 源根目录的最终权限位（已剥离特殊位）；原子发布成功后按固定句柄恢复。
    root_mode: u32,
}

impl PreparedCloneCommit {
    /// B5 第二阶段（持锁极短临界区）：原源路径复核 + 目标父校验 + move_at
    /// 原子发布。B4：源路径与目标父目录的复核紧邻发布执行，整树 chown、
    /// 根权限恢复与刷盘期间的源目录移换在此处被如实拒绝。
    pub(crate) fn finish(mut self, root: &super::Root) -> io::Result<()> {
        let source_path = root.path(&self.source_path)?;
        let current = match open(&root.dir, source_path, DIR) {
            Ok(dir) => crate::linux::binding::proof(&dir)?,
            // 源路径已不存在说明源目录在克隆期间被移走，按身份变化拒绝发布。
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(changed()),
            Err(e) => return Err(e),
        };
        if current != self.proof {
            return Err(changed());
        }
        let staged = &mut self.staged;
        staged.target.check()?;
        move_at(
            &staged.staging,
            &staged.name,
            &staged.target.parent,
            &staged.target.name,
            false,
        )?;
        staged.live = false;
        // 原子发布成功后立即按已打开的目录句柄恢复源根目录最终权限位：
        // staged.dir 直指目标 inode，无路径 TOCTOU；root 进程 chown 后仍可
        // fchmod，非 root 进程属主即自身。live 已置 false，此处失败绝不误删
        // 已发布目录；先恢复权限再刷盘，保证崩溃后权限位不回退。
        // 目标已发布后的任何失败都必须按断链上报：恢复权限的 fchmod 若
        // 因 EPERM/EROFS 失败，直接透传会按确定失败映射，Panel 将释放
        // 预留资源而目标其实已存在。与 `sync` 一致包装为 ConnectionAborted，
        // 让插件把结果升级为 OutcomeUnknown 而非确定失败。
        restore_root_mode(&staged.dir, self.root_mode)?;
        sync(&staged.dir)?;
        sync(&staged.target.parent)?;
        sync(&staged.staging)
    }
}

/// 原子发布成功后的源根权限位恢复；此时目标必然已存在，任何失败都与
/// `sync` 的发布后错误一样按断链（结果未知）包装上报。
fn restore_root_mode(dir: &File, mode: u32) -> io::Result<()> {
    os(unsafe { libc::fchmod(dir.as_raw_fd(), mode) })
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionAborted, e))
}

#[cfg(test)]
mod restore_root_mode_tests {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    /// 故障注入：目标已发布后恢复权限的 fchmod 失败（真实场景为 EPERM
    /// 或 EROFS）必须包装为 ConnectionAborted 向上映射为未知结果，绝不
    /// 透传 PermissionDenied/ReadOnlyFilesystem 被插件判成确定失败。
    #[test]
    fn post_publish_fchmod_failure_is_reported_as_connection_aborted() {
        // 注入手段：以 O_PATH 打开真实的临时目录。O_PATH 描述符上的
        // fchmod 稳定返回 EBADF，与 EPERM/EROFS 走同一条包装路径；句柄
        // 是真实打开的文件描述符，可以正常析构，不违反 FromRawFd 的
        // IO 安全前提，析构时的 close 也不会因 EBADF 中止测试进程。
        let dir = tempfile::tempdir().expect("tempdir");
        let broken = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(dir.path())
            .expect("open O_PATH handle");
        let injected = restore_root_mode(&broken, 0o755);
        assert_eq!(
            injected.expect_err("O_PATH fd must fail").kind(),
            io::ErrorKind::ConnectionAborted
        );
        drop(broken);
        // 正常权限位在发布后照常恢复成功。
        let handle = File::open(dir.path()).expect("open");
        restore_root_mode(&handle, 0o700).expect("restore");
        assert_eq!(
            handle.metadata().expect("meta").permissions().mode() & 0o777,
            0o700
        );
    }
}

fn read_link_text(dir: &File, name: &str) -> io::Result<String> {
    let name = c(name)?;
    let mut buffer = [0u8; 4097];
    let len = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize >= buffer.len() {
        return Err(invalid("符号链接目标过长"));
    }
    String::from_utf8(buffer[..len as usize].to_vec())
        .map_err(|_| invalid("符号链接目标不是有效 UTF-8"))
}

fn special(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("源目录包含不支持克隆的特殊文件（FIFO、套接字或设备）：{name}"),
    )
}

fn clone_inspect(dir: &File, name: &str, root_dev: u64) -> io::Result<CloneNode> {
    let stat = fstatat_nofollow(dir, name)?;
    let identity = format!("{}:{}", stat.st_dev, stat.st_ino);
    if stat.st_dev != root_dev {
        return Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            format!("源目录包含跨挂载点子项，无法克隆：{name}"),
        ));
    }
    match stat.st_mode & libc::S_IFMT {
        libc::S_IFDIR => Ok(CloneNode {
            name: name.into(),
            kind: CloneKind::Directory,
            size: 0,
            mode: stat.st_mode & 0o7777,
            link: None,
            identity,
        }),
        libc::S_IFREG => Ok(CloneNode {
            name: name.into(),
            kind: CloneKind::File,
            size: stat.st_size.max(0) as u64,
            mode: stat.st_mode & 0o7777,
            link: None,
            identity,
        }),
        libc::S_IFLNK => Ok(CloneNode {
            name: name.into(),
            kind: CloneKind::Link,
            size: 0,
            mode: 0,
            link: Some(read_link_text(dir, name)?),
            identity,
        }),
        _ => Err(special(name)),
    }
}

/// 属主继承：递归把暂存树全部条目改为源目录属主并复核。
/// 普通文件、目录与符号链接（`AT_SYMLINK_NOFOLLOW`）都参与继承。
fn chown_tree(dir: &File, owner: (u32, u32), depth: usize) -> io::Result<()> {
    if depth > crate::MAX_CLONE_DEPTH {
        return Err(invalid("克隆暂存树深度超出限制"));
    }
    list_names(dir, |name| {
        let stat = fstatat_nofollow(dir, name)?;
        let kind = stat.st_mode & libc::S_IFMT;
        if kind == libc::S_IFDIR {
            let child = open(dir, name, DIR)?;
            chown_tree(&child, owner, depth + 1)?;
        } else if kind != libc::S_IFREG && kind != libc::S_IFLNK {
            return Err(special(name));
        }
        chown_at(dir, name, owner)
    })?;
    os(unsafe { libc::fchown(dir.as_raw_fd(), owner.0, owner.1) })?;
    let meta = dir.metadata()?;
    if (meta.uid(), meta.gid()) != owner {
        return Err(crate::denied("克隆目录属主继承失败，检查 CAP_CHOWN"));
    }
    Ok(())
}

fn chown_at(dir: &File, name: &str, owner: (u32, u32)) -> io::Result<()> {
    let cname = c(name)?;
    os(unsafe {
        libc::fchownat(
            dir.as_raw_fd(),
            cname.as_ptr(),
            owner.0,
            owner.1,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    let stat = fstatat_nofollow(dir, name)?;
    if (stat.st_uid, stat.st_gid) != owner {
        return Err(crate::denied("克隆条目属主继承失败，检查 CAP_CHOWN"));
    }
    Ok(())
}
