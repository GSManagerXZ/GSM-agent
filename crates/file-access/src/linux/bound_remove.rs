//! 对实例原目录的条件清理。先预检整树，再把每个待删对象移入私有暂存并复核，
//! 不把 fstat 后的同名 unlink 当作原子比较并删除。
use super::*;
use crate::{DirectoryProof, linux::binding::proof};
use std::time::{Duration, Instant};

const MAX_ITEMS: usize = 16_384;
const MAX_DEPTH: usize = 64;

impl Root {
    pub(in crate::linux) fn directory_proof(&self, path: &str) -> io::Result<DirectoryProof> {
        proof(&open(&self.dir, self.path(path)?, DIR)?.metadata()?)
    }

    pub(in crate::linux) fn create_bound_directory(
        &self,
        path: &str,
        parent: &DirectoryProof,
        owner: u32,
    ) -> io::Result<DirectoryProof> {
        let target = self.target(path)?;
        if proof(&target.parent.metadata()?)? != *parent {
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
            let made = proof(&dir.metadata()?)?;
            target.check()?;
            dir.sync_all()?;
            move_at(&self.staging, &name, &target.parent, &target.name, false)?;
            sync(&self.staging)?;
            sync(&target.parent)?;
            if open(&target.parent, &target.name, DIR)
                .and_then(|dir| dir.metadata())
                .and_then(|meta| proof(&meta))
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
        if proof(&original.metadata()?)? != *expected {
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

fn restore(
    stage: &File,
    label: &str,
    parent: &File,
    name: &str,
    error: io::Error,
) -> io::Result<()> {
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
