use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom, Write};

#[cfg(target_os = "linux")]
mod linux;
// 在 Windows 也可用内存流回归同一份 Linux 帧编解码，不模拟宿主授权。
#[cfg(all(windows, test))]
#[path = "linux/wire.rs"]
mod wire;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;
mod clone;
mod publication;
pub use clone::{
    CloneKind, CloneNode, ClonePhase, CloneProgress, CloneReceipt, CloneRequest, CloneStep,
    MAX_CLONE_DEPTH,
};
pub use publication::{Change, Publication};
use publication::{Destination, Observer, Staged};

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

// 只为最终入页的名称取属性。若满页中有对象并发消失，在同一目录句柄上
// 按原先边遍历边核实的方式再扫一次，不能把缺项短页误报成末页。
fn list_page<T>(
    after: Option<&str>,
    limit: usize,
    defer_metadata: bool,
    scan: impl Fn(bool, &mut dyn FnMut(&str) -> io::Result<()>) -> io::Result<()>,
    inspect: impl Fn(&str) -> io::Result<Option<T>>,
) -> io::Result<Vec<T>> {
    let mut page = std::collections::BTreeMap::new();
    for again in [false, true] {
        let eager = again || !defer_metadata;
        page.clear();
        scan(again, &mut |name| {
            if after.is_some_and(|v| name <= v)
                || (page.len() == limit
                    && page
                        .last_key_value()
                        .is_some_and(|(last, _): (&String, _)| name >= last.as_str()))
            {
                return Ok(());
            }
            let entry = if eager {
                let Some(item) = inspect(name)? else {
                    return Ok(());
                };
                Some(item)
            } else {
                None
            };
            page.insert(name.to_owned(), entry);
            if page.len() > limit {
                page.pop_last();
            }
            Ok(())
        })?;
        if eager {
            break;
        }
        for (name, slot) in &mut page {
            *slot = inspect(name)?;
        }
        if page.len() < limit || page.values().all(Option::is_some) {
            break;
        }
    }
    Ok(page.into_values().flatten().collect())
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

/// 统计专用，不携带可用于读写的身份或版本。游标只在当前扫描上下文保留。
#[derive(Serialize, Deserialize)]
pub struct MetadataPage {
    pub entries: Vec<(String, EntryKind, u64)>,
    pub next: Option<i64>,
}

#[derive(Default)]
pub struct MetadataCursor {
    offset: i64,
    #[cfg(windows)]
    handle: Option<std::fs::File>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WriteMode {
    CreateNew,
    Replace,
    IfRevision(String),
}

#[derive(Clone)]
pub struct Access(platform::Client, Observer);

impl Access {
    pub fn from_env() -> io::Result<Self> {
        platform::Client::from_env().map(|client| Self(client, Observer::default()))
    }
    pub fn for_node(node_id: &str) -> io::Result<Self> {
        platform::Client::for_node(node_id).map(|client| Self(client, Observer::default()))
    }
    pub fn with_publication(mut self, callback: std::sync::Arc<dyn Publication>) -> Self {
        self.1.callback = Some(callback);
        self
    }
    pub fn check_publication(&self) -> io::Result<()> {
        self.1.check()
    }
    pub fn recursive(&self) -> Self {
        Self(self.0.recursive(), self.1.clone())
    }
    pub fn generation(&self) -> io::Result<String> {
        self.0.generation()
    }
    /// 只在本次能力查询内复用同一授权连接，不跨请求缓存能力或授权。
    pub fn instance_capabilities(&self) -> io::Result<(String, bool, bool)> {
        #[cfg(target_os = "linux")]
        {
            self.0.instance_capabilities()
        }
        #[cfg(windows)]
        {
            let generation = self.generation()?;
            let available = self.instance_available(&generation)?;
            let batch = available && self.instance_batch_available(&generation)?;
            Ok((generation, available, batch))
        }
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
    /// 直接改名且不覆盖目标，避免产生调用方日志外的中间目录。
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
        self.1.mutate(Change::Move(from, to), || {
            self.0.move_directory(from, to, generation, expected)
        })
    }
    pub fn instance_available(&self, generation: &str) -> io::Result<bool> {
        self.0.instance_available(generation)
    }
    pub fn instance_batch_available(&self, generation: &str) -> io::Result<bool> {
        self.0.instance_batch_available(generation)
    }
    pub fn metadata_available(&self, generation: &str) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        return self.0.metadata_available(generation);
        #[cfg(windows)]
        self.instance_available(generation)
    }
    pub fn metadata_page(
        &self,
        path: &str,
        generation: &str,
        cursor: &mut MetadataCursor,
    ) -> io::Result<MetadataPage> {
        if !self.is_instance() {
            return Err(denied("磁盘统计需要已绑定的实例目录"));
        }
        let page = self.0.metadata_page(path, generation, cursor)?;
        cursor.offset = page.next.unwrap_or_default();
        Ok(page)
    }
    pub fn instance(&self, scope: &DirectoryBinding) -> io::Result<Self> {
        if scope.proof.birth.as_deref().is_none_or(str::is_empty) {
            return Err(unsupported("缺少可核实的工作目录创建时间"));
        }
        Ok(Self(
            self.0.instance(scope)?,
            Observer {
                scope: Some(scope.clone().into()),
                callback: self.1.callback.clone(),
            },
        ))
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
        self.1.check()?;
        self.0.begin_write(path, generation, mode).map(|inner| {
            WriteHandle(
                Some(inner),
                self.1
                    .active()
                    .then(|| Destination::Direct(self.1.clone(), path.into())),
            )
        })
    }
    pub fn mkdir(&self, path: &str, generation: &str) -> io::Result<()> {
        self.1.mutate(Change::CreateDirectory(path), || {
            self.0.mkdir(path, generation)
        })
    }
    pub fn rename(&self, from: &str, to: &str, generation: &str) -> io::Result<()> {
        self.1.run(
            Change::Move(from, to),
            || self.0.rename(from, to, generation),
            |_| self.moved_size(to, generation),
        )
    }
    fn moved_size(&self, path: &str, generation: &str) -> Option<u64> {
        self.stat(path, generation)
            .ok()
            .filter(|item| item.kind == EntryKind::File)
            .map(|item| item.size)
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
        self.1.run(
            Change::Move(from, to),
            || self.0.instance_move(from, to, generation, source, target),
            |_| self.moved_size(to, generation),
        )
    }
    pub fn delete(&self, path: &str, generation: &str, directory: bool) -> io::Result<()> {
        self.1.mutate(Change::Delete(path), || {
            self.0.delete(path, generation, directory, None)
        })
    }
    /// 标识复核仅用于检测可见变化，不是与外部进程原子比较并删除。
    pub fn delete_if(
        &self,
        path: &str,
        generation: &str,
        directory: bool,
        expected_identity: &str,
    ) -> io::Result<()> {
        self.1.mutate(Change::Delete(path), || {
            self.0
                .delete(path, generation, directory, Some(expected_identity))
        })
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
        self.1.check()?;
        self.0.begin_directory(path, generation).map(|inner| {
            DirectoryStage(
                Some(inner),
                self.1
                    .active()
                    .then(|| (self.1.clone(), path.into(), Staged::default())),
            )
        })
    }
    pub fn import_available(&self, generation: &str) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        return self.0.import_available(generation);
        #[cfg(windows)]
        self.clone_version(generation)
    }
    /// 跨节点克隆只在提交时核实的父目录下创建新树，不允许合并。
    pub fn begin_import(
        &self,
        path: &str,
        generation: &str,
        parent: &DirectoryProof,
    ) -> io::Result<DirectoryStage> {
        if self.is_instance() || parent.birth.is_none() {
            return Err(denied("跨节点克隆需要可核实的目标父目录"));
        }
        self.0
            .begin_import(path, generation, parent)
            .map(|inner| DirectoryStage(Some(inner), None))
    }
    /// 现有执行器是否支持新版目录克隆；旧执行器优雅降级为 false。
    pub fn clone_version(&self, generation: &str) -> io::Result<bool> {
        if self.is_instance() {
            return Ok(false);
        }
        self.0.clone_version(generation)
    }
    /// 建立目录克隆事务：解析源/目标、做自递归防护并创建私有暂存目录。
    /// 之后通过 `advance` 分批扫描与复制，最后一步原子发布目标目录。
    pub fn begin_clone(&self, request: CloneRequest<'_>) -> io::Result<CloneStage> {
        if self.is_instance() {
            return Err(denied("目录克隆不支持实例作用域"));
        }
        clone::validated_excludes(request.exclude_top_level)?;
        platform::CloneStage::begin(&self.0, &request).map(|inner| CloneStage(Some(inner)))
    }
}

/// 一次有界推进：插件在两次推进之间回报进度并检查协作取消。
pub struct CloneStage(Option<platform::CloneStage>);
impl CloneStage {
    /// `pages` 约束扫描阶段的列目录页数，`bytes` 约束复制阶段的写入字节。
    pub fn advance(&mut self, pages: usize, bytes: u64) -> io::Result<CloneStep> {
        self.0
            .as_mut()
            .ok_or_else(|| invalid("克隆事务已结束"))?
            .advance(pages, bytes)
    }
    /// 清理未发布的暂存目录；发布成功后调用返回错误。
    pub fn abort(mut self) -> io::Result<()> {
        self.0
            .take()
            .ok_or_else(|| invalid("克隆事务已结束"))?
            .abort()
    }
}
impl Drop for CloneStage {
    fn drop(&mut self) {
        self.0.take();
    }
}

pub struct ReadHandle(platform::Reader);
impl ReadHandle {
    pub fn metadata(&self) -> &Entry {
        self.0.metadata()
    }
    /// 只读取当前已打开实例文件的执行位。Windows 没有对应的 POSIX 属性。
    pub fn execute_bits(&self) -> io::Result<u32> {
        #[cfg(target_os = "linux")]
        return self.0.execute_bits();
        #[cfg(windows)]
        Ok(0)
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
pub struct WriteHandle(Option<platform::Writer>, Option<Destination>);
impl WriteHandle {
    fn publish(
        mut self,
        run: impl FnOnce(platform::Writer) -> io::Result<Entry>,
    ) -> io::Result<Entry> {
        let writer = self.0.take().unwrap();
        match self.1 {
            Some(Destination::Direct(observer, path)) => {
                observer.run(Change::Write(&path), || run(writer), |e| Some(e.size))
            }
            Some(Destination::Staged(files, path)) => {
                let entry = run(writer)?;
                files
                    .lock()
                    .map_err(|_| io::Error::other("暂存清单不可用"))?
                    .push((path, entry.size));
                Ok(entry)
            }
            None => run(writer),
        }
    }
    pub fn commit(self) -> io::Result<Entry> {
        self.publish(|writer| writer.commit())
    }
    pub fn commit_before(self, unix_ms: u64) -> io::Result<Entry> {
        self.publish(|writer| writer.commit_before(unix_ms))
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

pub struct DirectoryStage(
    Option<platform::Directory>,
    Option<(Observer, String, Staged)>,
);
impl DirectoryStage {
    fn publish(
        &mut self,
        child: Option<&str>,
        run: impl FnOnce(&mut Option<platform::Directory>) -> io::Result<()>,
    ) -> io::Result<()> {
        let Some((observer, target, files)) = &self.1 else {
            return run(&mut self.0);
        };
        let files = files
            .lock()
            .map_err(|_| io::Error::other("暂存清单不可用"))?;
        observer.mutate(
            Change::Tree {
                target,
                child,
                files: &files,
            },
            || run(&mut self.0),
        )
    }
    fn staged(&self, path: &str) -> Option<Destination> {
        self.1
            .as_ref()
            .map(|(_, _, files)| Destination::Staged(files.clone(), path.into()))
    }
    pub fn mkdir(&self, relative: &str) -> io::Result<()> {
        self.0.as_ref().unwrap().mkdir(relative)
    }
    pub fn begin_write(&self, relative: &str) -> io::Result<WriteHandle> {
        self.0
            .as_ref()
            .unwrap()
            .begin_write(relative)
            .map(|inner| WriteHandle(Some(inner), self.staged(relative)))
    }
    pub fn begin_import_file(&self, relative: &str, mode: u32) -> io::Result<WriteHandle> {
        #[cfg(target_os = "linux")]
        if mode & 0o111 != 0 {
            let inner = self
                .0
                .as_ref()
                .unwrap()
                .begin_executable(relative, mode & 0o111)?;
            return Ok(WriteHandle(Some(inner), self.staged(relative)));
        }
        #[cfg(windows)]
        let _ = mode;
        self.begin_write(relative)
    }
    /// Publish a newly staged tree with the owner of an existing instance directory.
    /// An absent or empty reference selects the instance root. Windows inherits the usual ACL.
    pub fn commit_inheriting(self, reference: &str) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let mut stage = self;
            stage.publish(None, |tree| {
                tree.take().unwrap().commit_inheriting(reference)
            })
        }
        #[cfg(windows)]
        {
            let _ = reference;
            self.commit()
        }
    }
    pub fn publish_child(&mut self, relative_top: &str) -> io::Result<()> {
        self.publish(Some(relative_top), |tree| {
            tree.as_mut().unwrap().publish_child(relative_top)
        })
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
        self.publish(None, |tree| tree.take().unwrap().commit())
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
    fn page_inspects_only_final_names_and_refills_after_removal() -> std::io::Result<()> {
        use super::*;
        let names: Vec<_> = (0..10_000).rev().map(|i| format!("{i:04}")).collect();
        for remove in [false, true] {
            let calls = std::cell::Cell::new(0);
            let page = list_page(
                Some("0010"),
                100,
                true,
                |_, visit| {
                    for name in &names {
                        visit(name)?;
                    }
                    Ok(())
                },
                |name| {
                    calls.set(calls.get() + 1);
                    if remove && name == "0011" {
                        return Ok(None);
                    }
                    Ok(Some(Entry {
                        name: name.into(),
                        kind: EntryKind::File,
                        size: 0,
                        modified_ms: None,
                        identity: name.into(),
                        revision: name.into(),
                    }))
                },
            )?;
            assert_eq!(page.len(), 100);
            assert_eq!(page[0].name, if remove { "0012" } else { "0011" });
            assert_eq!(page[99].name, if remove { "0111" } else { "0110" });
            if !remove {
                assert_eq!(calls.get(), 100);
            }
        }
        Ok(())
    }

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
