use crate::{
    PLUGIN_ID,
    model::{Data, Fault},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAX_STATE: usize = 32 * 1024 * 1024;
const MANAGED: &[u8] = b"gsm-owner-v1\n";

pub struct Store {
    state: PathBuf,
    root: PathBuf,
    terminal: PathBuf,
}
pub struct Guard {
    _lock: File,
    root: PathBuf,
}

impl Store {
    pub fn new(state: &Path) -> Result<Self> {
        let root = state.join("process-docker-data");
        let terminal = root.join("terminal");
        directory(&root)?;
        directory(&terminal)?;
        Ok(Self {
            state: state.into(),
            root,
            terminal,
        })
    }
    pub fn terminal(&self) -> &Path {
        &self.terminal
    }
    pub(crate) fn node_state(&self) -> &Path {
        &self.state
    }
    pub fn snapshot(&self) -> Result<Data, Fault> {
        read_state(&self.root)
    }
    pub fn lock(&self) -> Result<Guard, Fault> {
        let lock =
            secure_open(&self.root.join("operations.lock"), true).map_err(Fault::internal)?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => Ok(Guard {
                _lock: lock,
                root: self.root.clone(),
            }),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                Err(Fault::unavailable("容器插件正在核对另一项操作，请稍后查询"))
            }
            Err(e) => Err(Fault::internal(e)),
        }
    }
    pub fn has_marker(&self) -> Result<bool> {
        let path = self.state.join("plugin-owners").join(PLUGIN_ID);
        let bytes = read_bytes(&path, MANAGED.len())?;
        ensure!(
            bytes.as_deref().is_none_or(|v| v == MANAGED),
            "Docker 所有者标记不兼容"
        );
        Ok(bytes.is_some())
    }
    pub fn ensure_marker(&self) -> Result<()> {
        if !self.has_marker()? {
            let dir = self.state.join("plugin-owners");
            directory(&dir)?;
            atomic(&dir, &dir.join(PLUGIN_ID), MANAGED)?;
            File::open(&self.state)?.sync_all()?;
        }
        Ok(())
    }
    pub fn node_id(&self) -> Result<Uuid> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Node {
            node_id: Uuid,
        }
        let node: Node = read_json(&self.state.join("node-identity.json"), 1024 * 1024)?
            .context("节点身份不存在")?;
        ensure!(!node.node_id.is_nil(), "节点身份无效");
        Ok(node.node_id)
    }
}
impl Guard {
    /// 短时阻塞文件操作即使遇到异步取消，也必须在原操作锁保护下收尾。
    pub(crate) fn hold_lock(&self) -> io::Result<File> {
        self._lock.try_clone()
    }

    pub fn read(&self) -> Result<Data, Fault> {
        read_state(&self.root)
    }
    pub fn has_result_room(&self, data: &Data) -> Result<bool, Fault> {
        // 最大 IPC 输入可接近 4 MiB，预留实例快照、操作阶段和退出元数据。
        const RESULT_RESERVE: usize = 5 * 1024 * 1024;
        Ok(serde_json::to_vec(data).map_err(Fault::internal)?.len() <= MAX_STATE - RESULT_RESERVE)
    }
    pub fn write(&self, data: &Data) -> Result<(), Fault> {
        let bytes = serde_json::to_vec(data).map_err(Fault::internal)?;
        if bytes.len() > MAX_STATE {
            return Err(Fault::internal("Docker 持久状态超过容量上限"));
        }
        atomic(&self.root, &self.root.join("state.json"), &bytes).map_err(Fault::internal)
    }
}

fn read_state(root: &Path) -> Result<Data, Fault> {
    let data: Data = read_json(&root.join("state.json"), MAX_STATE)
        .map_err(Fault::internal)?
        .unwrap_or_default();
    if data.version != 1 {
        return Err(Fault::unavailable("Docker 插件持久状态版本不兼容"));
    }
    Ok(data)
}

pub(crate) fn directory(path: &Path) -> Result<()> {
    if let Err(err) = fs::DirBuilder::new().mode(0o700).create(path) {
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err).with_context(|| format!("无法创建私有目录 {}", path.display()));
        }
    } else if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
        "Docker 私有目录类型或权限不正确：{}",
        path.display()
    );
    Ok(())
}
pub(crate) fn secure_open(path: &Path, write: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .create(write)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("Docker 私有持久文件类型或权限不正确"));
    }
    Ok(file)
}
fn read_bytes(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    let file = match secure_open(path, false) {
        Ok(value) => value,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("无法读取 {}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "Docker 持久状态文件超出上限");
    Ok(Some(bytes))
}
pub fn read_json<T: DeserializeOwned>(path: &Path, limit: usize) -> Result<Option<T>> {
    read_bytes(path, limit)?
        .map(|bytes| {
            serde_json::from_slice(&bytes).with_context(|| format!("无法解析 {}", path.display()))
        })
        .transpose()
}
pub(crate) fn atomic(dir: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    let partial = dir.join(format!(".tmp-{}", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial)?;
        out.write_all(bytes)?;
        out.sync_all()?;
        fs::rename(&partial, path)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result.with_context(|| format!("无法保存 Docker 持久状态 {}", path.display()))
}
