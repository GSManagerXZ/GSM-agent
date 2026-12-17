use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom, Write};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use linux::executor_main;

pub const CHUNK_SIZE: usize = 64 * 1024;
pub const MAX_PAGE_SIZE: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EntryKind {
    File,
    Directory,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified_ms: Option<i64>,
    pub revision: String,
    pub identity: String,
}

/// 目录对象的文件系统身份；缺少创建时间时不能签发长期删除凭据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectoryProof {
    pub identity: String,
    pub birth: Option<String>,
}

/// 读取当前进程按宿主权限可见的目录身份；不使用文件管理插件的授权目录或执行器。
#[cfg(any(target_os = "linux", windows))]
pub fn host_directory_proof(path: &std::path::Path) -> io::Result<DirectoryProof> {
    platform::host_directory_proof(path)
}

/// 仅清空已绑定目录的内容，不跟随链接或子挂载，不删除根目录。
#[cfg(any(target_os = "linux", windows))]
pub fn clear_host_directory(
    path: &std::path::Path,
    expected: &DirectoryProof,
) -> io::Result<usize> {
    platform::clear_host_directory(path, expected)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectoryBinding {
    pub file_path: String,
    pub host_path: String,
    pub generation: String,
    pub proof: DirectoryProof,
    pub can_remove: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WriteMode {
    CreateNew,
    Replace,
    IfRevision(String),
}

#[derive(Clone)]
pub struct Access(platform::Client);

impl Access {
    pub fn from_env() -> io::Result<Self> {
        platform::Client::from_env().map(Self)
    }
    pub fn for_node(node_id: &str) -> io::Result<Self> {
        platform::Client::for_node(node_id).map(Self)
    }
    pub fn recursive(&self) -> Self {
        Self(self.0.recursive())
    }
    pub fn generation(&self) -> io::Result<String> {
        self.0.generation()
    }
    pub fn identity_publish_available(&self, generation: &str) -> io::Result<bool> {
        self.0.identity_publish_available(generation)
    }
    pub fn instance_proof(&self, path: &str, generation: &str) -> io::Result<DirectoryProof> {
        if !self.is_instance() {
            return Err(denied("需要实例目录绑定"));
        }
        let proof = self.0.instance_proof(path, generation)?;
        if proof.birth.is_none() {
            return Err(unsupported("缺少目录创建时间，无法安全恢复"));
        }
        Ok(proof)
    }
    /// Direct no-replace rename. No intermediate name outside the caller's journal.
    pub fn move_directory(
        &self,
        from: &str,
        to: &str,
        generation: &str,
        expected: &DirectoryProof,
    ) -> io::Result<()> {
        if !self.is_instance() || expected.birth.is_none() {
            return Err(denied("需要实例目录和有效的源目录证明"));
        }
        self.0.move_directory(from, to, generation, expected)
    }
    pub fn instance_available(&self, generation: &str) -> io::Result<bool> {
        self.0.instance_available(generation)
    }
    pub fn instance_batch_available(&self, generation: &str) -> io::Result<bool> {
        self.0.instance_batch_available(generation)
    }
    pub fn instance(&self, scope: &DirectoryBinding) -> io::Result<Self> {
        if scope.proof.birth.as_deref().is_none_or(str::is_empty) {
            return Err(unsupported("缺少可核实的工作目录创建时间"));
        }
        self.0.instance(scope).map(Self)
    }
    pub fn is_instance(&self) -> bool {
        self.0.is_instance()
    }
    pub fn stat(&self, path: &str, generation: &str) -> io::Result<Entry> {
        self.0.stat(path, generation)
    }
    pub fn list(
        &self,
        path: &str,
        generation: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<Vec<Entry>> {
        if !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(invalid("invalid page size"));
        }
        self.0.list(path, generation, after, limit)
    }
    pub fn open_read(&self, path: &str, generation: &str) -> io::Result<ReadHandle> {
        self.0.open_read(path, generation).map(ReadHandle)
    }
    pub fn begin_write(
        &self,
        path: &str,
        generation: &str,
        mode: WriteMode,
    ) -> io::Result<WriteHandle> {
        self.0
            .begin_write(path, generation, mode)
            .map(|inner| WriteHandle(Some(inner)))
    }
    pub fn mkdir(&self, path: &str, generation: &str) -> io::Result<()> {
        self.0.mkdir(path, generation)
    }
    pub fn rename(&self, from: &str, to: &str, generation: &str) -> io::Result<()> {
        self.0.rename(from, to, generation)
    }
    /// 仅实例视图；目标版本为空时只允许创建，不向旧执行器降级。
    pub fn instance_move(
        &self,
        from: &str,
        to: &str,
        generation: &str,
        source: &str,
        target: Option<&str>,
    ) -> io::Result<()> {
        if !self.is_instance() || from == to || source.is_empty() || target == Some("") {
            return Err(invalid("实例移动缺少有效的绑定、路径或版本"));
        }
        self.0.instance_move(from, to, generation, source, target)
    }
    pub fn delete(&self, path: &str, generation: &str, directory: bool) -> io::Result<()> {
        self.0.delete(path, generation, directory, None)
    }
    /// 标识复核仅用于检测可见变化，不是与外部进程原子比较并删除。
    pub fn delete_if(
        &self,
        path: &str,
        generation: &str,
        directory: bool,
        expected_identity: &str,
    ) -> io::Result<()> {
        self.0
            .delete(path, generation, directory, Some(expected_identity))
    }
    pub fn bind_directory(
        &self,
        path: &str,
        generation: &str,
        create: bool,
        host_view: bool,
    ) -> io::Result<DirectoryBinding> {
        self.0.bind_directory(path, generation, create, host_view)
    }
    pub fn bound_cleanup_available(&self, generation: &str) -> io::Result<bool> {
        self.0.bound_cleanup_available(generation)
    }
    pub fn remove_bound_directory(
        &self,
        path: &str,
        generation: &str,
        proof: &DirectoryProof,
    ) -> io::Result<usize> {
        if proof.birth.is_none() {
            return Err(unsupported("缺少可用于长期清理的目录创建时间"));
        }
        self.0.remove_bound_directory(path, generation, proof)
    }
    pub fn begin_directory(&self, path: &str, generation: &str) -> io::Result<DirectoryStage> {
        self.0
            .begin_directory(path, generation)
            .map(|inner| DirectoryStage(Some(inner)))
    }
}

pub struct ReadHandle(platform::Reader);
impl ReadHandle {
    pub fn metadata(&self) -> &Entry {
        self.0.metadata()
    }
}
impl Read for ReadHandle {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl Seek for ReadHandle {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

/// Drop 不是确认取消；需要确定结果时显式调用 abort。
pub struct WriteHandle(Option<platform::Writer>);
impl WriteHandle {
    pub fn commit(mut self) -> io::Result<Entry> {
        self.0.take().unwrap().commit()
    }
    pub fn commit_before(mut self, unix_ms: u64) -> io::Result<Entry> {
        self.0.take().unwrap().commit_before(unix_ms)
    }
    pub fn abort(mut self) -> io::Result<()> {
        self.0.take().unwrap().abort()
    }
}
impl Write for WriteHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.as_mut().unwrap().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.as_mut().unwrap().flush()
    }
}

pub struct DirectoryStage(Option<platform::Directory>);
impl DirectoryStage {
    pub fn mkdir(&self, relative: &str) -> io::Result<()> {
        self.0.as_ref().unwrap().mkdir(relative)
    }
    pub fn begin_write(&self, relative: &str) -> io::Result<WriteHandle> {
        self.0
            .as_ref()
            .unwrap()
            .begin_write(relative)
            .map(|inner| WriteHandle(Some(inner)))
    }
    /// Publish a newly staged tree with the owner of an existing instance directory.
    /// An absent or empty reference selects the instance root. Windows inherits the usual ACL.
    pub fn commit_inheriting(mut self, reference: &str) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        return self.0.take().unwrap().commit_inheriting(reference);
        #[cfg(windows)]
        {
            let _ = reference;
            self.0.take().unwrap().commit()
        }
    }
    pub fn publish_child(&mut self, relative_top: &str) -> io::Result<()> {
        self.0.as_mut().unwrap().publish_child(relative_top)
    }
    /// Identity of the still-unpublished staged directory, captured from its handle.
    pub fn proof(&self) -> io::Result<DirectoryProof> {
        let proof = self.0.as_ref().unwrap().proof()?;
        if proof.birth.is_none() {
            return Err(unsupported("缺少目录创建时间，无法安全恢复"));
        }
        Ok(proof)
    }
    pub fn commit(mut self) -> io::Result<()> {
        self.0.take().unwrap().commit()
    }
    pub fn abort(mut self) -> io::Result<()> {
        self.0.take().unwrap().abort()
    }
}

fn check_publish_time(unix_ms: u64) -> io::Result<()> {
    use std::time::{SystemTime, UNIX_EPOCH};
    if SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|now| now.as_millis() < u128::from(unix_ms))
    {
        Ok(())
    } else {
        Err(denied("实例上传的发布许可已到期，未发布"))
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}
fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "file identity or revision changed",
    )
}
fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}
fn relative_components(path: &str) -> io::Result<Vec<&str>> {
    if path.is_empty() || path.len() > 4096 || path.as_bytes().contains(&0) {
        return Err(invalid("invalid relative path"));
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts
        .iter()
        .any(|v| v.is_empty() || *v == "." || *v == "..")
    {
        return Err(invalid("invalid relative path component"));
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    #[test]
    fn relative_paths_preserve_names_and_reject_escapes() {
        assert_eq!(
            super::relative_components("中文 文件/Regular").unwrap(),
            ["中文 文件", "Regular"]
        );
        for path in ["", "/a", "a//b", "a/../b", "a/./b", "a/", "a\0b"] {
            assert!(super::relative_components(path).is_err(), "{path:?}");
        }
    }
}
