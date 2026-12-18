//! 对实例原目录的条件清理。先预检整树，再把每个待删对象移入私有暂存并复核，
//! 不把 fstat 后的同名 unlink 当作原子比较并删除。
use super::*;
use crate::{DirectoryProof, linux::binding::proof};
use std::{
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant},
};

const MAX_ITEMS: usize = 16_384;
const MAX_DEPTH: usize = 64;

impl Root {
    pub(in crate::linux) fn directory_proof(&self, path: &str) -> io::Result<DirectoryProof> {
        proof(&open(&self.dir, self.path(path)?, DIR)?)
    }

    pub(in crate::linux) fn create_bound_directory(
        &self,
        path: &str,
        parent: &DirectoryProof,
        owner: u32,
    ) -> io::Result<DirectoryProof> {
        let target = self.target(path)?;
        if proof(&target.parent)? != *parent {
            return Err(changed());
        }
        // 私下创建、读取同一新对象的身份，再用不可覆盖重命名发布。
        let name = uuid::Uuid::new_v4().simple().to_string();
        mkdir(&self.staging, &name, 0o777)?;
        let result = (|| {
            let dir = open(&self.staging, &name, DIR)?;
            // 新实例的宿主工作目录要能由已鉴权的节点运行身份写入。
            if dir.metadata()?.uid() != owner {
                os(unsafe { libc::fchown(dir.as_raw_fd(), owner, u32::MAX) })?;
            }
            let made = proof(&dir)?;
            target.check()?;
            dir.sync_all()?;
            move_at(&self.staging, &name, &target.parent, &target.name, false)?;
            sync(&self.staging)?;
            sync(&target.parent)?;
            if open(&target.parent, &target.name, DIR)
                .and_then(|dir| proof(&dir))
                .map_err(after_change)?
                != made
                || target.check().is_err()
            {
                return Err(after_change(changed()));
            }
            Ok(made)
        })();
        if result.is_err() {
            let _ = remove(&self.staging, &name, true);
        }
        result
    }

    pub(in crate::linux) fn remove_bound_directory(
        &self,
        path: &str,
        expected: &DirectoryProof,
    ) -> io::Result<usize> {
        if expected.birth.is_none() {
            return Err(unsupported("目录没有可用于长期清理的创建时间"));
        }
        let target = self.target(path)?;
        let original = open(&target.parent, &target.name, DIR)?;
        if proof(&original)? != *expected {
            return Err(changed());
        }
        let mut work = Work {
            deadline: Instant::now() + Duration::from_secs(60),
            remaining: MAX_ITEMS,
            removed: 0,
        };
        let plan = work.scan(&target.parent, &target.name, 0)?;
        if !same(&original.metadata()?, &plan.meta) {
            return Err(changed());
        }
        target.check()?;
        let label = isolate(&self.staging, &target.parent, &plan)?;
        let result = (|| {
            target.check()?;
            // 在隔离目录内用原句柄处理后代，不以原路径再次打开待删树。
            work.remove_children(&self.staging, &original, &plan)?;
            remove(&self.staging, &label, true)?;
            work.removed += 1;
            sync(&target.parent)?;
            sync(&self.staging)?;
            Ok(work.removed)
        })();
        result.map_err(|error: io::Error| {
            let restored = work.removed < MAX_ITEMS
                && target.check().is_ok()
                && move_at(&self.staging, &label, &target.parent, &target.name, false).is_ok();
            if restored {
                let _ = sync(&target.parent);
                let _ = sync(&self.staging);
            }
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!(
                    "已确认删除 {} 项；{}：{error}",
                    work.removed,
                    if restored {
                        "保留的原目录已放回原位置".into()
                    } else {
                        format!("未确认原目录恢复；从文件授权暂存区核对 {label}，不要重放")
                    },
                ),
            )
        })
    }
}

pub(crate) fn host_directory_proof(path: &Path) -> io::Result<DirectoryProof> {
    proof(&host_directory(path)?)
}

fn host_directory(path: &Path) -> io::Result<File> {
    if !path.is_absolute() || path.parent().is_none() {
        return Err(invalid("不能使用文件系统根或相对目录作为游戏数据目录"));
    }
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | DIR)
        .open(path)
}

pub(crate) fn clear_host_directory(path: &Path, expected: &DirectoryProof) -> io::Result<usize> {
    if expected.birth.is_none() {
        return Err(unsupported("目录没有可用于长期清理的创建时间"));
    }
    let original = host_directory(path)?;
    if proof(&original)? != *expected {
        return Err(changed());
    }
    let mut work = Work {
        deadline: Instant::now() + Duration::from_secs(60),
        remaining: MAX_ITEMS,
        removed: 0,
    };
    let plan = work.scan(&original, ".", 0)?;
    if proof(&host_directory(path)?)? != *expected || !same(&original.metadata()?, &plan.meta) {
        return Err(changed());
    }
    let label = format!(".gsm-steam-clear-{}", uuid::Uuid::new_v4().simple());
    mkdir(&original, &label, 0o700)?;
    let result = (|| {
        let staging = open(&original, &label, DIR)?;
        let mode = staging.metadata()?;
        if mode.uid() != unsafe { libc::geteuid() } || mode.mode() & 0o077 != 0 {
            return Err(denied("Steam 清理隔离目录的所有者或权限已变更"));
        }
        if proof(&host_directory(path)?)? != *expected {
            return Err(changed());
        }
        work.remove_children(&staging, &original, &plan)?;
        remove(&original, &label, true)?;
        sync(&original)?;
        if proof(&host_directory(path)?)? != *expected {
            return Err(changed());
        }
        list_names(&open(&original, ".", DIR)?, |_| Err(changed()))?;
        Ok(work.removed)
    })();
    result.map_err(|error| {
        after_change(io::Error::other(format!(
            "清理确认删除 {} 项；核对原目录及可能保留的隔离项 {label}：{error}",
            work.removed
        )))
    })
}

// 隔离改名会改变 ctime。原句柄保持打开，隔离后比较其余可复核的身份、内容及权限元数据。
fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    same(a, b)
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.nlink() == b.nlink()
        && a.mode() == b.mode()
        && a.uid() == b.uid()
        && a.gid() == b.gid()
}

pub(super) struct Backup {
    label: String,
    metadata: Metadata,
}

// 同一个发布边界用于实例移动和暂存文件。返回成功即已发布，后续错误不能再恢复源。
pub(super) fn publish_scoped(
    stage: &File,
    label: &str,
    dest: &Target,
    replacement: Option<&str>,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<Option<Backup>> {
    dest.check()?;
    let Some(expected) = replacement else {
        check()?;
        move_at(stage, label, &dest.parent, &dest.name, false)?;
        return Ok(None);
    };
    let handle = open(&dest.parent, &dest.name, libc::O_PATH)?;
    let node = Node {
        name: dest.name.clone(),
        meta: handle.metadata()?,
        children: vec![],
    };
    let original = entry(&node.meta, dest.name.clone())?;
    if original.kind != EntryKind::File || original.revision != expected {
        return Err(changed());
    }
    // cleanup- 前缀不属于启动时自动清理的 UUID 暂存，恢复不明时保留核对。
    let backup = isolate(stage, &dest.parent, &node)?;
    let result = (|| {
        dest.check()?;
        let metadata = handle.metadata()?;
        if !unchanged(&node.meta, &metadata) {
            return Err(changed());
        }
        check()?;
        move_at(stage, label, &dest.parent, &dest.name, false)?;
        Ok(metadata)
    })();
    match result {
        Ok(metadata) => Ok(Some(Backup {
            label: backup,
            metadata,
        })),
        Err(error) => {
            if let Err(lost) = dest.check() {
                return Err(after_change(io::Error::other(format!(
                    "目标父目录已变化，保留隔离原件 {backup}：{error}；{lost}"
                ))));
            }
            restore(stage, &backup, &dest.parent, &dest.name, error)
        }
    }
}

pub(super) fn finish_publish(
    stage: &File,
    dest: &Target,
    backup: Option<Backup>,
    source_parent: Option<&File>,
) -> io::Result<()> {
    let finalize = || {
        if let Some(dir) = source_parent {
            sync(dir)?;
        }
        sync(&dest.parent)?;
        sync(stage)?;
        dest.check()?;
        if let Some(old) = &backup {
            let current = open(stage, &old.label, libc::O_PATH)?.metadata()?;
            if !unchanged(&current, &old.metadata)
                || current.ctime() != old.metadata.ctime()
                || current.ctime_nsec() != old.metadata.ctime_nsec()
            {
                return Err(changed());
            }
            remove(stage, &old.label, false)?;
            sync(stage)?;
        }
        Ok(())
    };
    finalize().map_err(|e| {
        after_change(io::Error::other(format!(
            "已发布，未确认同步或清理，请核对目标及暂存项 {:?}，不要重放：{e}",
            backup.map(|old| old.label)
        )))
    })
}

pub(super) fn instance_move(
    stage: &File,
    source: &Target,
    dest: &Target,
    expected: Option<&str>,
    replacement: Option<&str>,
) -> io::Result<()> {
    source.check()?;
    let check_dest = || {
        dest.check()?;
        match (replacement, raw_entry(&dest.parent, &dest.name)) {
            (None, Ok(_)) => Err(io::ErrorKind::AlreadyExists.into()),
            (None, Err(e)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            (Some(rev), Ok(e)) if e.kind == EntryKind::File && e.revision == rev => Ok(()),
            (Some(_), Ok(_)) => Err(changed()),
            (_, Err(e)) => Err(e),
        }
    };
    check_dest()?;
    let source_handle = open(&source.parent, &source.name, libc::O_PATH)?;
    let node = Node {
        name: source.name.clone(),
        meta: source_handle.metadata()?,
        children: vec![],
    };
    let actual = entry(&node.meta, source.name.clone())?;
    if expected.is_some_and(|v| v != actual.revision)
        || (replacement.is_some() && actual.kind != EntryKind::File)
    {
        return Err(changed());
    }
    source.check()?;
    let label = isolate(stage, &source.parent, &node)?;
    let result = publish_scoped(stage, &label, dest, replacement, || {
        if expected.is_some() && !unchanged(&node.meta, &source_handle.metadata()?) {
            return Err(changed());
        }
        source.check()
    });
    match result {
        Ok(backup) => finish_publish(stage, dest, backup, Some(&source.parent)),
        Err(error) => {
            if let Err(lost) = source.check() {
                return Err(after_change(io::Error::other(format!(
                    "原父目录已变化，保留隔离对象 {label}：{error}；{lost}"
                ))));
            }
            restore(stage, &label, &source.parent, &source.name, error)
        }
    }
}

pub(super) fn instance_delete(
    stage: &File,
    target: &Target,
    directory: bool,
    expected: Option<&str>,
) -> io::Result<()> {
    let file = open(&target.parent, &target.name, libc::O_PATH)?;
    let node = Node {
        name: target.name.clone(),
        meta: file.metadata()?,
        children: vec![],
    };
    let current = entry(&node.meta, target.name.clone())?;
    if directory != (current.kind == EntryKind::Directory)
        || expected.is_some_and(|v| v != current.identity)
    {
        return Err(changed());
    }
    target.check()?;
    let label = isolate(stage, &target.parent, &node)?;
    if let Err(error) = target
        .check()
        .and_then(|()| remove(stage, &label, directory))
    {
        if let Err(lost) = target.check() {
            return Err(after_change(io::Error::other(format!(
                "原父目录已变化，保留隔离对象 {label}：{error}；{lost}"
            ))));
        }
        return restore(stage, &label, &target.parent, &target.name, error);
    }
    sync(&target.parent)?;
    sync(stage)
}

fn after_change(error: io::Error) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, error)
}

struct Node {
    name: String,
    meta: Metadata,
    children: Vec<Node>,
}
struct Work {
    deadline: Instant,
    remaining: usize,
    removed: usize,
}
impl Work {
    fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "目录清理达到执行时限",
            ));
        }
        Ok(())
    }

    fn scan(&mut self, parent: &File, name: &str, depth: usize) -> io::Result<Node> {
        self.check()?;
        if self.remaining == 0 || depth > MAX_DEPTH {
            return Err(invalid("目录清理条目数或深度超出预算"));
        }
        self.remaining -= 1;
        let meta = open(parent, name, libc::O_PATH)?.metadata()?;
        let mut children = Vec::new();
        if allowed(&meta)? == EntryKind::Directory {
            let scan = open(parent, name, DIR)?;
            if !same(&meta, &scan.metadata()?) {
                return Err(changed());
            }
            list_names(&scan, |name| {
                children.push(self.scan(&scan, name, depth + 1)?);
                Ok(())
            })?;
        }
        Ok(Node {
            name: name.into(),
            meta,
            children,
        })
    }

    fn remove_children(&mut self, stage: &File, dir: &File, plan: &Node) -> io::Result<()> {
        for child in &plan.children {
            self.check()?;
            let label = isolate(stage, dir, child)?;
            let is_dir = child.meta.is_dir();
            let result = (|| {
                if is_dir {
                    let nested = open(stage, &label, DIR)?;
                    self.remove_children(stage, &nested, child)?;
                    sync(&nested)?;
                }
                remove(stage, &label, is_dir)?;
                self.removed += 1;
                Ok(())
            })();
            if let Err(error) = result {
                return restore(stage, &label, dir, &child.name, error);
            }
        }
        sync(dir)
    }
}

fn isolate(stage: &File, parent: &File, node: &Node) -> io::Result<String> {
    let label = format!("cleanup-{}", uuid::Uuid::new_v4().simple());
    let current = open(parent, &node.name, libc::O_PATH)?;
    let meta = current.metadata()?;
    if !same(&node.meta, &meta)
        || meta.created().ok() != node.meta.created().ok()
        || allowed(&node.meta)? != allowed(&meta)?
    {
        return Err(changed());
    }
    move_at(parent, &node.name, stage, &label, false)?;
    let result = (|| {
        let moved = open(stage, &label, libc::O_PATH)?.metadata()?;
        if !same(&meta, &moved) || allowed(&meta)? != allowed(&moved)? {
            return Err(changed());
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(label),
        Err(error) => restore(stage, &label, parent, &node.name, error).map(|()| unreachable!()),
    }
}

fn restore<T>(
    stage: &File,
    label: &str,
    parent: &File,
    name: &str,
    error: io::Error,
) -> io::Result<T> {
    match move_at(stage, label, parent, name, false) {
        Ok(()) => Err(error),
        Err(restore) => Err(after_change(io::Error::other(format!(
            "保留隔离对象 {label}，原位不能安全恢复：{error}；{restore}"
        )))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    #[ignore = "仅在隔离且已具备 root 身份的 Linux 权限夹具中运行，不提权"]
    fn scoped_replace_keeps_preexisting_container_ownership() -> io::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};
        assert_eq!(unsafe { libc::geteuid() }, 0);
        let tmp = tempfile::tempdir()?;
        let game = tmp.path().join("game");
        fs::create_dir(&game)?;
        fs::set_permissions(&game, fs::Permissions::from_mode(0o755))?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(tmp.path().join(".stage"))?;
        let root = Root::new(File::open(tmp.path())?, ".stage".into(), 0)?;
        let peer = 65534;
        let scoped = root.instance("/game", root.directory_proof("/game")?, peer)?;
        let file = game.join("save");
        fs::write(&file, b"old")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        let revision = scoped.stat("save")?.revision;
        let mut writer = scoped.writer("save", WriteMode::IfRevision(revision))?;
        writer.write(b"updated")?;
        writer.commit_before(u64::MAX)?;
        assert_eq!(fs::read(&file)?, b"updated");
        for (path, mode) in [(&game, 0o755), (&file, 0o600)] {
            let meta = fs::metadata(path)?;
            assert_eq!((meta.uid(), meta.gid(), meta.mode() & 0o777), (0, 0, mode));
        }
        scoped.writer("new", WriteMode::CreateNew)?.commit()?;
        assert_eq!(fs::metadata(game.join("new"))?.uid(), peer);
        Ok(())
    }

    #[test]
    fn external_create_after_isolation_cannot_be_overwritten() -> io::Result<()> {
        use std::fs;
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("target");
        let private = tmp.path().join("stage");
        fs::create_dir(&private)?;
        fs::write(&target, b"old")?;
        fs::write(private.join("pending"), b"pending")?;
        let dest = Target::new(&File::open(tmp.path())?, "target")?;
        let stage = File::open(&private)?;
        let old = raw_entry(&dest.parent, "target")?;
        let failure = publish_scoped(&stage, "pending", &dest, Some(&old.revision), || {
            // 不经过执行器锁的宿主写入，精确落在目标隔离之后、提交之前。
            std::thread::scope(|scope| {
                scope
                    .spawn(|| File::create_new(&target)?.write_all(b"external"))
                    .join()
                    .unwrap()
            })
        })
        .err()
        .expect("外部占用必须拒绝发布");
        assert_eq!(failure.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(fs::read(&target)?, b"external");
        assert_eq!(fs::read(private.join("pending"))?, b"pending");
        let retained = fs::read_dir(&private)?
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with("cleanup-"))
            .unwrap();
        assert_eq!(fs::read(retained.path())?, b"old");
        Ok(())
    }

    #[test]
    fn scoped_io_rejects_links_and_checks_original_root_at_publication() -> io::Result<()> {
        use std::fs;
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir()?;
        let game = tmp.path().join("game");
        let outside = tmp.path().join("private");
        fs::write(&outside, b"outside")?;
        fs::create_dir(&game)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(tmp.path().join(".stage"))?;
        let uid = unsafe { libc::geteuid() };
        let root = Root::new(File::open(tmp.path())?, ".stage".into(), uid)?;
        let expected = root.directory_proof("/game")?;
        assert!(root.instance("/", root.directory_proof("/")?, uid).is_err());
        let bound = root.instance("/game", expected.clone(), uid)?;
        fs::write(game.join("good.txt"), b"abc")?;
        fs::hard_link(&outside, game.join("hard"))?;
        symlink(&outside, game.join("link"))?;
        symlink(tmp.path(), game.join("junction"))?;
        for path in ["../private", "/private", "hard", "link", "junction/private"] {
            assert!(bound.read(path).is_err(), "{path}");
        }
        assert_eq!(
            bound
                .list("", None, 10)?
                .iter()
                .filter(|e| e.kind == EntryKind::Other)
                .count(),
            3
        );
        if std::path::Path::new("/proc/self").exists() {
            assert!(open(&File::open("/")?, "proc", DIR).is_err());
        }
        bound.mkdir("directory")?;
        fs::write(game.join("keep"), b"keep")?;
        assert!(bound.rename("good.txt", "keep").is_err());
        bound.rename("good.txt", "directory/moved.txt")?;
        let revision = bound.stat("directory/moved.txt")?.revision;
        let stale = bound.writer(
            "directory/moved.txt",
            WriteMode::IfRevision(revision.clone()),
        )?;
        let mut editor = bound.writer("directory/moved.txt", WriteMode::IfRevision(revision))?;
        editor.write(b"def")?;
        let saved = editor.commit()?;
        assert!(stale.commit().is_err());
        assert_eq!(saved.revision, bound.stat("directory/moved.txt")?.revision);
        assert_eq!(fs::read(game.join("directory/moved.txt"))?, b"def");
        assert_eq!(fs::read(game.join("keep"))?, b"keep");
        let old = bound.stat("keep")?.revision;
        assert!(
            bound
                .instance_move("keep", "directory/moved.txt", &old, Some("stale"))
                .is_err()
        );
        fs::write(game.join("keep"), b"changed")?;
        assert!(
            bound
                .instance_move("keep", "directory/moved.txt", &old, Some(&saved.revision))
                .is_err()
        );
        assert_eq!(fs::read(game.join("keep"))?, b"changed");
        assert_eq!(fs::read(game.join("directory/moved.txt"))?, b"def");
        bound.instance_move(
            "keep",
            "directory/moved.txt",
            &bound.stat("keep")?.revision,
            Some(&saved.revision),
        )?;
        assert_eq!(fs::read(game.join("directory/moved.txt"))?, b"changed");
        assert!(!game.join("keep").exists());
        let mut expired = bound.writer("expired", WriteMode::CreateNew)?;
        expired.write(b"expired")?;
        assert!(expired.commit_before(0).is_err());
        assert!(!game.join("expired").exists());
        let mut upload = bound.writer("pending", WriteMode::CreateNew)?;
        upload.write(b"upload")?;
        let old = tmp.path().join("old");
        fs::rename(&game, &old)?;
        fs::create_dir(&game)?;
        assert!(root.instance("/game", expected, uid).is_err());
        assert!(upload.commit().is_err());
        assert!(!game.join("pending").exists() && !old.join("pending").exists());
        assert_eq!(fs::read(outside)?, b"outside");
        Ok(())
    }

    #[test]
    fn steam_clear_keeps_original_directory_and_does_not_follow_a_link() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("game");
        std::fs::create_dir(&path)?;
        let expected = host_directory_proof(&path)?;
        if expected.birth.is_none() {
            return Ok(());
        }
        std::fs::write(tmp.path().join("unrelated"), b"keep")?;
        std::fs::write(path.join("safe"), b"game")?;
        std::os::unix::fs::symlink("../unrelated", path.join("link"))?;
        assert!(clear_host_directory(&path, &expected).is_err());
        assert!(path.join("safe").is_file());
        std::fs::remove_file(path.join("link"))?;
        assert_eq!(clear_host_directory(&path, &expected)?, 1);
        assert_eq!(host_directory_proof(&path)?, expected);
        assert_eq!(std::fs::read(tmp.path().join("unrelated"))?, b"keep");
        Ok(())
    }

    #[test]
    fn refuses_replaced_root_and_links_but_removes_original_tree() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("game");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(tmp.path().join(".stage"))?;
        let root = Root::new(File::open(tmp.path())?, ".stage".into(), unsafe {
            libc::geteuid()
        })?;
        let parent = root.directory_proof("/")?;
        let expected = root.create_bound_directory("/game", &parent, unsafe { libc::geteuid() })?;
        if expected.birth.is_none() {
            assert_eq!(
                root.remove_bound_directory("/game", &expected)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
            return Ok(());
        }
        assert!(
            root.create_bound_directory("/game", &parent, unsafe { libc::geteuid() })
                .is_err()
        );
        std::fs::rename(&path, tmp.path().join("old"))?;
        std::fs::create_dir(&path)?;
        std::fs::write(path.join("untouched"), b"new")?;
        assert!(root.remove_bound_directory("/game", &expected).is_err());
        assert_eq!(std::fs::read(path.join("untouched"))?, b"new");
        let old = tmp.path().join("old");
        std::os::unix::fs::symlink("../game/untouched", old.join("link"))?;
        assert!(root.remove_bound_directory("/old", &expected).is_err());
        std::fs::remove_file(old.join("link"))?;
        std::fs::create_dir(old.join("nested"))?;
        std::fs::write(old.join("nested").join("file"), b"owned")?;
        assert_eq!(root.remove_bound_directory("/old", &expected)?, 3);
        assert!(!old.exists() && path.join("untouched").exists());
        Ok(())
    }
}
