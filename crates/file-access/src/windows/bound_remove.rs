//! 实例目录清理基于同一已核对、拒绝共享删除的句柄，不按名字二次删除。
use super::*;
use crate::windows::binding::{final_path, proof};

const MAX_ITEMS: usize = 16_384;
const MAX_DEPTH: usize = 64;

pub(in crate::windows) fn bind_directory(
    path: &Path,
    generation: &str,
    create: bool,
) -> io::Result<DirectoryBinding> {
    let (root, mut parts) = split(path)?;
    let is_root = parts.is_empty();
    let dir = if create {
        let name = parts
            .pop()
            .ok_or_else(|| invalid("不能创建盘符或共享根目录"))?;
        child(&descend(root, &parts)?, &name, 0x21, true, 2, false)?
    } else {
        descend(root, &parts)?
    };
    (|| {
        let proof = proof(&dir)?;
        let host_path = final_path(&dir)?;
        Ok(DirectoryBinding {
            file_path: host_path.clone(),
            host_path,
            generation: generation.into(),
            can_remove: !is_root && proof.birth.is_some(),
            proof,
        })
    })()
    .map_err(|error| {
        if create {
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("目录已创建但回读失败：{error}"),
            )
        } else {
            error
        }
    })
}

struct Node {
    entry: Entry,
    birth: u64,
    children: Vec<Node>,
}

fn snapshot(dir: &File, depth: usize, remaining: &mut usize) -> io::Result<Vec<Node>> {
    let mut list = Vec::new();
    let mut after = None;
    loop {
        let page = list_dir(dir, after.as_deref(), 128)?;
        if page.is_empty() {
            break;
        }
        after = page.last().map(|e| e.name.clone());
        for item in page {
            if depth > MAX_DEPTH || *remaining == 0 {
                return Err(invalid("目录清理条目数或深度超出预算"));
            }
            *remaining -= 1;
            if item.kind == EntryKind::Other {
                return Err(denied("实例目录清理不遍历链接、重解析点或特殊文件"));
            }
            let is_dir = item.kind == EntryKind::Directory;
            let file = child(
                dir,
                OsStr::new(&item.name),
                if is_dir { 0x21 } else { 0 },
                is_dir,
                1,
                false,
            )?;
            let now = entry(Path::new(&item.name), &file)?;
            if now.identity != item.identity || now.kind != item.kind {
                return Err(changed());
            }
            list.push(Node {
                birth: file.metadata()?.creation_time(),
                children: if is_dir {
                    snapshot(&file, depth + 1, remaining)?
                } else {
                    vec![]
                },
                entry: item,
            });
        }
    }
    Ok(list)
}

fn remove_children(dir: &File, plan: &[Node], removed: &mut usize) -> io::Result<()> {
    for item in plan {
        let is_dir = item.entry.kind == EntryKind::Directory;
        // 独占叶对象；有其他打开句柄时不把延迟删除报成清理完成。
        let file = child_shared(
            dir,
            OsStr::new(&item.entry.name),
            DELETE | if is_dir { 0x21 } else { 0 },
            is_dir,
            1,
            false,
            0,
        )?;
        let now = entry(Path::new(&item.entry.name), &file)?;
        if now.kind != item.entry.kind
            || now.identity != item.entry.identity
            || file.metadata()?.creation_time() != item.birth
        {
            return Err(changed());
        }
        if is_dir {
            remove_children(&file, &item.children, removed)?;
        }
        disposition(&file)?;
        drop(file);
        *removed += 1;
    }
    Ok(())
}

pub(in crate::windows) fn remove_bound_directory(
    path: &Path,
    expected: &DirectoryProof,
) -> io::Result<usize> {
    let (parent, name) = target(path)?;
    let root = child_shared(&parent, &name, DELETE | 0x21, true, 1, false, 0)?;
    if proof(&root)? != *expected || expected.birth.is_none() {
        return Err(changed());
    }
    let mut remaining = MAX_ITEMS - 1;
    let plan = snapshot(&root, 1, &mut remaining)?;
    let mut removed = 0;
    remove_children(&root, &plan, &mut removed)
        .and_then(|()| disposition(&root))
        .map_err(|error| {
            if removed == 0 {
                error
            } else {
                io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!("已确认删除 {removed} 项，原目录仍待核查：{error}"),
                )
            }
        })?;
    drop(root);
    Ok(removed + 1)
}

pub(crate) fn host_directory_proof(path: &Path) -> io::Result<DirectoryProof> {
    Ok(bind_directory(path, "", false)?.proof)
}

pub(crate) fn clear_host_directory(path: &Path, expected: &DirectoryProof) -> io::Result<usize> {
    let (parent, name) = target(path)?;
    // 不申请删除根目录；不共享根目录句柄，避免清理期间被替换。
    let root = child_shared(&parent, &name, 0x21, true, 1, false, 0)?;
    if proof(&root)? != *expected || expected.birth.is_none() {
        return Err(changed());
    }
    let plan = snapshot(&root, 1, &mut (MAX_ITEMS - 1))?;
    let mut removed = 0;
    remove_children(&root, &plan, &mut removed)
        .and_then(|()| {
            if list_dir(&root, None, 1)?.is_empty() {
                Ok(())
            } else {
                Err(changed())
            }
        })
        .map_err(|error| {
            if removed == 0 {
                error
            } else {
                io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!("已确认删除 {removed} 项，原 Steam 目录仍待核查：{error}"),
                )
            }
        })?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn steam_clear_preserves_root_and_refuses_an_unrelated_replacement() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("game");
        fs::create_dir(&path)?;
        let original = host_directory_proof(&path)?;
        let moved = tmp.path().join("old-game");
        fs::rename(&path, &moved)?;
        fs::create_dir(&path)?;
        fs::write(path.join("untouched"), b"unrelated")?;
        assert!(clear_host_directory(&path, &original).is_err());
        fs::create_dir(moved.join("sub"))?;
        fs::write(moved.join("sub/data"), b"game")?;
        assert_eq!(clear_host_directory(&moved, &original)?, 2);
        assert_eq!(host_directory_proof(&moved)?, original);
        assert_eq!(fs::read(path.join("untouched"))?, b"unrelated");
        Ok(())
    }

    #[test]
    fn returns_exact_directory_and_never_deletes_replacement() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("实例 data");
        let binding = bind_directory(&path, "test", true)?;
        assert_eq!(
            bind_directory(Path::new(&binding.host_path), "test", false)?.proof,
            binding.proof
        );
        let old = tmp.path().join("renamed");
        fs::rename(&path, &old)?;
        fs::create_dir(&path)?;
        fs::write(path.join("keep.txt"), b"new")?;
        assert!(remove_bound_directory(&path, &binding.proof).is_err());
        fs::create_dir(old.join("nested"))?;
        fs::write(old.join("nested").join("game.dat"), b"owned")?;
        assert_eq!(remove_bound_directory(&old, &binding.proof)?, 3);
        assert_eq!(fs::read(path.join("keep.txt"))?, b"new");
        Ok(())
    }
}
