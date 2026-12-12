//! Steam 部署与实例提供方共用的节点目录占用，不访问宿主任务库。
pub mod protocol;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

const MAX_RECORDS_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Scope {
    path: PathBuf,
    leaf: Option<String>,
    ancestry: Vec<String>,
}

impl Scope {
    pub fn capture(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "Steam 目录必须是绝对路径");
        let path = std::path::absolute(path)?;
        // 已存在的对象由系统解析；缺失的末级路径只能附在已核实的现有父级下。
        let mut tail = Vec::new();
        let mut cursor = path.as_path();
        let existing = loop {
            match fs::canonicalize(cursor) {
                Ok(value) => break value,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let Some(Component::Normal(name)) = cursor.components().next_back() else {
                        return Err(error.into());
                    };
                    tail.push(name);
                    cursor = cursor.parent().context("找不到可核实的上级目录")?;
                }
                Err(error) => return Err(error).context("解析目标目录失败"),
            }
        };
        let ancestry = existing
            .ancestors()
            .map(directory_id)
            .collect::<Result<Vec<_>>>()?;
        let leaf = tail.is_empty().then(|| ancestry[0].clone());
        let mut resolved = existing;
        for name in tail.into_iter().rev() {
            resolved.push(name);
        }
        Ok(Self {
            path: resolved,
            leaf,
            ancestry,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn matches_directory(&self, other: &Self) -> bool {
        self.leaf.is_some() && self.leaf == other.leaf
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        (self
            .leaf
            .as_ref()
            .is_some_and(|leaf| other.ancestry.contains(leaf)))
            || (other
                .leaf
                .as_ref()
                .is_some_and(|leaf| self.ancestry.contains(leaf)))
            || prefix(&self.path, &other.path)
            || prefix(&other.path, &self.path)
    }
}

fn prefix(parent: &Path, path: &Path) -> bool {
    #[cfg(not(windows))]
    return path.starts_with(parent);
    #[cfg(windows)]
    {
        let mut inner = path.components();
        parent.components().all(|part| {
            inner.next().is_some_and(|next| {
                part.as_os_str().to_string_lossy().to_lowercase()
                    == next.as_os_str().to_string_lossy().to_lowercase()
            })
        })
    }
}

#[cfg(unix)]
fn directory_id(path: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path)?;
    let birth = metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
    Ok(format!("{}:{}:{birth:?}", metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn directory_id(path: &Path) -> Result<String> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    };
    let directory = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // 句柄由 File 持有，GetFileInformationByHandle 只在此调用期间使用它。
    if unsafe { GetFileInformationByHandle(directory.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(format!(
        "{}:{}:{}:{}:{}",
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
        info.ftCreationTime.dwHighDateTime,
        info.ftCreationTime.dwLowDateTime
    ))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Lease {
    pub task: Uuid,
    pub instance: Option<Uuid>,
    pub scope: Scope,
}

pub struct Store {
    state: PathBuf,
}

pub struct Guard {
    root: PathBuf,
    _lock: File,
    records: BTreeMap<Uuid, Lease>,
}

impl Store {
    pub fn new(state: &Path) -> Self {
        Self {
            state: state.to_owned(),
        }
    }

    pub fn lock(&self) -> Result<Guard> {
        let root = self.state.join("steam-maintenance");
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&root) {
            Ok(()) => sync_directory(&self.state)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error).context("创建 Steam 维护占用目录失败"),
        }
        let meta = fs::symlink_metadata(&root)?;
        ensure!(
            meta.is_dir() && !redirected(&meta),
            "Steam 维护占用目录不是普通目录"
        );
        let lock_path = root.join("operations.lock");
        check_regular(&lock_path)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    // Runner 派生进程到 exec 间可能短暂继承描述符，避免把瞬时持锁误报成业务拒绝。
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => {
                    return Err(error)
                        .context("不能取得 Steam 维护占用锁；未执行该操作，可稍后重试");
                }
            }
        }
        let path = root.join("leases.json");
        let records: BTreeMap<Uuid, Lease> = if check_regular(&path)? {
            let mut bytes = Vec::new();
            File::open(&path)?
                .take(MAX_RECORDS_BYTES + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= MAX_RECORDS_BYTES,
                "Steam 维护占用文件超过大小上限"
            );
            serde_json::from_slice(&bytes).context("Steam 维护占用状态无法解析")?
        } else {
            BTreeMap::new()
        };
        ensure!(
            records
                .iter()
                .all(|(key, lease)| !key.is_nil() && key == &lease.task),
            "Steam 维护占用文件任务归属不一致"
        );
        Ok(Guard {
            root,
            _lock: lock,
            records,
        })
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Unix 文件锁属于打开文件描述；显式释放也覆盖 fork 后短暂存在的继承句柄。
        let _ = self._lock.unlock();
    }
}

impl Guard {
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, task: Uuid) -> Option<&Lease> {
        self.records.get(&task)
    }

    pub fn check<'a>(
        &self,
        instance: Option<Uuid>,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<()> {
        if self.records.is_empty() {
            return Ok(());
        }
        self.check_conflicts(instance, &[])?;
        for path in paths {
            if path.is_absolute() {
                self.check_conflicts(None, &[Scope::capture(path)?])?;
            }
        }
        Ok(())
    }

    fn check_conflicts(&self, instance: Option<Uuid>, scopes: &[Scope]) -> Result<()> {
        if let Some(lease) = self.records.values().find(|lease| {
            (instance.is_some() && lease.instance == instance)
                || scopes.iter().any(|scope| lease.scope.overlaps(scope))
        }) {
            anyhow::bail!(
                "实例或目录与 Steam 维护任务 {} 重叠；请先核对原任务",
                lease.task
            );
        }
        Ok(())
    }

    pub fn claim(&mut self, lease: Lease) -> Result<()> {
        ensure!(
            !lease.task.is_nil() && !self.records.contains_key(&lease.task),
            "Steam 任务 ID 无效或已有未决占用，不能重放"
        );
        self.check_conflicts(lease.instance, std::slice::from_ref(&lease.scope))?;
        self.edit(|records| {
            records.insert(lease.task, lease);
        })
    }

    /// 首次创建结束后，替换本次占用中的目录身份，不改变归一化后的目标路径。
    pub fn bind_created(&mut self, task: Uuid, expected: &Scope, created: Scope) -> Result<()> {
        ensure!(
            expected.leaf.is_none() && created.leaf.is_some() && expected.path == created.path,
            "Steam 部署目录在创建后指向了不同的目标"
        );
        let current = self
            .records
            .get(&task)
            .context("找不到原 Steam 任务的目录占用")?;
        ensure!(&current.scope == expected, "Steam 任务的原目录占用已改变");
        let updated = Lease {
            scope: created,
            ..current.clone()
        };
        self.edit(|records| {
            records.insert(task, updated);
        })
    }

    /// 只在调用方核实已无写入方且操作结果确定后释放。Worker 退出不会自动释放。
    pub fn release(&mut self, task: Uuid, expected: &Scope) -> Result<()> {
        ensure!(
            self.records
                .get(&task)
                .is_some_and(|lease| &lease.scope == expected),
            "Steam 维护任务或目录占用已改变；不会释放"
        );
        self.edit(|records| {
            records.remove(&task);
        })
    }

    fn edit(&mut self, update: impl FnOnce(&mut BTreeMap<Uuid, Lease>)) -> Result<()> {
        let mut next = self.records.clone();
        update(&mut next);
        let bytes = serde_json::to_vec(&next)?;
        ensure!(
            bytes.len() as u64 <= MAX_RECORDS_BYTES,
            "Steam 维护占用文件超过大小上限"
        );
        let mut staged = tempfile::NamedTempFile::new_in(&self.root)?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(self.root.join("leases.json"))?;
        sync_directory(&self.root)?;
        self.records = next;
        Ok(())
    }
}

fn check_regular(path: &Path) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && !redirected(&meta),
        "Steam 维护状态文件不是普通文件"
    );
    Ok(true)
}

fn redirected(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return File::open(path)?.sync_all();
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_provider_cannot_pass_the_check_during_a_competing_claim() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        let sibling = root.path().join("sibling");
        fs::create_dir(&game).unwrap();
        fs::create_dir(&sibling).unwrap();
        let task = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let scope = Scope::capture(&game).unwrap();
        let mut first = Store::new(root.path()).lock().unwrap();
        std::thread::scope(|threads| {
            let different = root.path();
            let attempt = threads.spawn(move || Store::new(different).lock().is_err());
            assert!(attempt.join().unwrap());
            first
                .claim(Lease {
                    task,
                    instance: Some(instance),
                    scope: scope.clone(),
                })
                .unwrap();
        });
        drop(first);
        let mut next = Store::new(root.path()).lock().unwrap();
        assert!(next.check(Some(instance), [sibling.as_path()]).is_err());
        assert!(next.check(None, [game.join("child").as_path()]).is_err());
        assert!(next.check(None, [sibling.as_path()]).is_ok());
        assert!(
            next.release(task, &Scope::capture(&sibling).unwrap())
                .is_err()
        );
        next.release(task, &scope).unwrap();
        assert!(next.check(Some(instance), [game.as_path()]).is_ok());
    }
}
