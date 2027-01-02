//! 不解压到宿主路径。源按实例绑定读取，目标只把普通文件和目录写入独占的目录事务。
use super::*;
use crate::{instance, tree};
use gsm_file_access::{DirectoryStage, EntryKind, MAX_CLONE_DEPTH};
use std::{
    collections::VecDeque,
    io::{Seek, Write},
};

struct TarFile {
    file: File,
    digest: Sha256,
    size: u64,
}

impl TarFile {
    fn new() -> Result<Self, CallError> {
        // 与归档模块相同，仅用自动销毁的匿名工作文件；不使用包内命名，也没有可复用路径。
        Ok(Self {
            file: tempfile::tempfile().map_err(fs_error)?,
            digest: Sha256::new(),
            size: 0,
        })
    }
    fn finish(mut self) -> Result<(File, u64, String), CallError> {
        self.file.flush().map_err(fs_error)?;
        self.file.rewind().map_err(fs_error)?;
        Ok((self.file, self.size, hex::encode(self.digest.finalize())))
    }
}
impl Write for TarFile {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.file.write(data)?;
        self.digest.update(&data[..n]);
        self.size += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) fn bind_source(access: &Access, req: &Export) -> Result<DirectoryBinding, CallError> {
    check_generation(access, &req.generation)?;
    let binding = access
        .bind_directory(
            &req.source,
            &req.generation,
            false,
            req.source_view == View::Host,
        )
        .map_err(fs_error)?;
    if binding.proof != req.expected_source_proof {
        return Err(CallError::invalid(
            "源实例目录证明不一致或不可核实，请重新核对绑定",
        ));
    }
    instance::check_binding(&binding)?;
    Ok(binding)
}

fn relative(path: &str, windows: bool) -> Result<(), CallError> {
    if path.len() > 4096
        || path.split('/').count() > MAX_CLONE_DEPTH
        || path.split('/').any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || part.contains(['\0', '\\'])
                || instance::backup_name(part)
                || (windows && crate::archive::paths::windows_alias(part))
                || (part.as_bytes().get(1) == Some(&b':')
                    && part.as_bytes()[0].is_ascii_alphabetic())
        })
    {
        return Err(CallError::invalid(format!(
            "克隆条目不安全或无法按原名写入：{path:?}，请核对名称后重试"
        )));
    }
    Ok(())
}

// TAR 读取器每块检查取消，避免等待一个大文件完整读完。
struct Checked<'a>(gsm_file_access::ReadHandle, &'a TaskContext);
impl Read for Checked<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        if self.1.is_cancellation_requested() {
            return Err(io::Error::other("目录导出已取消"));
        }
        self.0.read(data)
    }
}

fn header(size: u64, dir: bool) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(if dir { 0o755 } else { 0o644 });
    header.set_entry_type(if dir {
        tar::EntryType::Directory
    } else {
        tar::EntryType::Regular
    });
    header
}

pub(super) fn export(
    access: &Access,
    req: Export,
    ctx: &TaskContext,
) -> Result<(Artifact, Object), CallError> {
    cancelled(ctx)?;
    let source = bind_source(access, &req)?;
    let scoped = instance::open(access, &source).map_err(fs_error)?;
    let g = &req.generation;
    let mut tar = tar::Builder::new(TarFile::new()?);
    // 唯一顶层目录即源节点 UUID；与面板在管理通道核实的 SHA-256 一起绑定来源。
    let root = req.node_id.to_string();
    tar.append_data(&mut header(0, true), &root, io::empty())
        .map_err(fs_error)?;
    let mut queue = VecDeque::from([tree::Node {
        path: String::new(),
        relative: String::new(),
        entry: scoped.stat("", g).map_err(fs_error)?,
    }]);
    let (mut entries, mut bytes) = (0u64, 0u64);
    while let Some(dir) = queue.pop_front() {
        let mut after = None;
        loop {
            cancelled(ctx)?;
            let page = scoped
                .list(&dir.path, g, after.as_deref(), 128)
                .map_err(fs_error)?;
            let more = page.len() == 128;
            for entry in page {
                cancelled(ctx)?;
                let name = &entry.name;
                after = Some(name.clone());
                if instance::backup_name(name)
                    || (dir.path.is_empty()
                        && req.exclude_top_level.iter().any(|n| {
                            if cfg!(windows) {
                                n.eq_ignore_ascii_case(name)
                            } else {
                                n == name
                            }
                        }))
                {
                    continue;
                }
                if name.contains('/') {
                    return Err(CallError::invalid("执行器返回多段文件名，已停止目录导出"));
                }
                let path = tree::join(&scoped, &dir.path, name);
                relative(&path, cfg!(windows))?;
                let key = format!("{root}/{path}");
                let node = tree::Node {
                    relative: path.clone(),
                    path,
                    entry,
                };
                match node.entry.kind {
                    EntryKind::Directory => {
                        tar.append_data(&mut header(0, true), &key, io::empty())
                            .map_err(fs_error)?;
                        queue.push_back(node);
                    }
                    EntryKind::File => {
                        let size = node.entry.size;
                        let file = tree::open(&scoped, g, &node)?;
                        let mut item = header(size, false);
                        item.set_mode(0o644 | file.execute_bits().map_err(fs_error)?);
                        let mut reader = Checked(file, ctx).take(size);
                        let result = tar.append_data(&mut item, &key, &mut reader);
                        cancelled(ctx)?;
                        result.map_err(fs_error)?;
                        if reader.limit() != 0
                            || reader.get_mut().0.read(&mut [0]).map_err(fs_error)? != 0
                        {
                            return Err(CallError::invalid(
                                "源文件长度已变化，请停止写入后重新克隆",
                            ));
                        }
                        tree::ensure_current(&scoped, g, &node)?;
                        bytes += size;
                    }
                    EntryKind::Other => {
                        return Err(CallError::invalid(format!(
                            "无法跨节点克隆链接或特殊文件：{}，未导出",
                            node.path
                        )));
                    }
                }
                entries += 1;
            }
            if !more {
                break;
            }
        }
        tree::ensure_current(&scoped, g, &dir)?;
    }
    let (file, size, sha) = tar.into_inner().map_err(fs_error)?.finish()?;
    if bind_source(access, &req)? != source {
        return Err(CallError::invalid("导出期间源目录已更换，未生成可下载档案"));
    }
    let path = format!("{ARCHIVE_PREFIX}{}", Uuid::new_v4().simple());
    let receipt = response(
        json!({"nodeId":req.node_id,"source":source,"transferPath":path,"size":size,"sha256":sha,"entries":entries,"bytes":bytes,"excludedTopLevel":req.exclude_top_level}),
    );
    Ok((
        Artifact {
            source,
            file,
            size,
            expires: Instant::now() + Duration::from_secs(600),
        },
        receipt,
    ))
}

fn invalid_tar() -> CallError {
    CallError::invalid("源 TAR 结构、条目类型或源节点身份无效，已停止导入，请核对后重新克隆")
}

fn extract(
    file: File,
    source: Uuid,
    stage: &DirectoryStage,
    ctx: &TaskContext,
) -> Result<(u64, u64), CallError> {
    let mut archive = tar::Archive::new(file);
    let root = source.to_string();
    let mut first = true;
    let (mut entries, mut bytes) = (0u64, 0u64);
    let mut long = None;
    // raw 模式只认本插件产生的 GNU 长名称，并先限制其长度，避免恶意扩展头申请巨量内存。
    for entry in archive.entries().map_err(fs_error)?.raw(true) {
        cancelled(ctx)?;
        let mut entry = entry.map_err(|_| invalid_tar())?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        if kind.is_gnu_longname() {
            if long.is_some() || size > 4096 + 38 || size < 2 {
                return Err(invalid_tar());
            }
            let mut buf = vec![0; size as usize];
            entry.read_exact(&mut buf).map_err(fs_error)?;
            if buf.pop() != Some(0) {
                return Err(invalid_tar());
            }
            long = Some(buf);
            continue;
        }
        if !(kind.is_dir() && size == 0 || kind.is_file()) || entry.link_name_bytes().is_some() {
            return Err(invalid_tar());
        }
        let name = String::from_utf8(
            long.take()
                .unwrap_or_else(|| entry.path_bytes().into_owned()),
        )
        .map_err(|_| invalid_tar())?;
        if first {
            if name != root || !kind.is_dir() {
                return Err(invalid_tar());
            }
            first = false;
            continue;
        }
        let path = name
            .strip_prefix(&root)
            .and_then(|v| v.strip_prefix('/'))
            .ok_or_else(invalid_tar)?;
        relative(path, cfg!(windows))?;
        // 所有目录均由源显式列出；不用 create_dir_all，也不合并、覆盖或隐式改名。
        let error = |e: io::Error| {
            let mut err = fs_error(e);
            err.message = format!(
                "解包条目 {path:?} 失败，请核对名称或大小写冲突：{}",
                err.message
            );
            err
        };
        if kind.is_dir() {
            stage.mkdir(path).map_err(error)?;
        } else {
            let mode = entry.header().mode().map_err(|_| invalid_tar())?;
            let mut writer = stage.begin_import_file(path, mode).map_err(error)?;
            if let Err(cause) =
                tree::copy_exact_with_check(&mut entry, &mut writer, size, &|| cancelled(ctx))
            {
                tree::abort_stage(writer.abort(), &cause)?;
                return Err(cause);
            }
            writer.commit().map_err(error)?;
            bytes += size;
        }
        entries += 1;
    }
    // 迭代器已读第一个全零块；只允许再有一个结束块，不能静默丢弃第二棵树。
    let mut tail = Vec::with_capacity(513);
    archive
        .into_inner()
        .take(513)
        .read_to_end(&mut tail)
        .map_err(fs_error)?;
    if first || long.is_some() || tail != [0; 512] {
        return Err(invalid_tar());
    }
    Ok((entries, bytes))
}

pub(super) fn import(
    access: &Access,
    req: Import,
    expected: DirectoryProof,
    endpoint: http::Endpoint,
    ctx: &TaskContext,
) -> Result<Object, CallError> {
    cancelled(ctx)?;
    let (path, parent) = destination(access, &req)?;
    if parent != expected {
        return Err(CallError::invalid("目标父目录已变更，请重新核对后克隆"));
    }
    // 网络阶段不持有执行器事务；失败、超时、取消均在回执前销毁唯一匿名文件句柄。
    let mut scratch = TarFile::new()?;
    tokio::runtime::Handle::current().block_on(async {
        tokio::select! {
            biased;
            _=ctx.cancelled()=>Err(ctx.complete_cancelled()),
            result=endpoint.get(req.size,&mut scratch)=>result,
        }
    })?;
    let (file, size, sha) = scratch.finish()?;
    if req.size != size || !req.sha256.eq_ignore_ascii_case(&sha) {
        return Err(CallError::invalid(
            "源 TAR 长度或摘要校验失败，未解包，请重新克隆",
        ));
    }
    cancelled(ctx)?;
    let stage = access
        .begin_import(&path, &req.generation, &expected)
        .map_err(fs_error)?;
    let prepared = (|| {
        let proof = stage.proof().map_err(fs_error)?;
        let counts = extract(file, req.source_node_id, &stage, ctx)?;
        cancelled(ctx)?;
        Ok((proof, counts))
    })();
    let (proof, (entries, bytes)) = match prepared {
        Ok(done) => done,
        Err(cause) => {
            tree::abort_stage(stage.abort(), &cause)?;
            return Err(cause);
        }
    };
    stage.commit().map_err(super::super::clone_failure)?;
    let target = access
        .bind_directory(&path, &req.generation, false, false)
        .map_err(|e| CallError {
            code: gsm_plugin_sdk::CallCode::OutcomeUnknown,
            message: format!("克隆已发布但回读目录失败，请按原编号核对：{e}"),
        })?;
    confirm_target_binding(&target, &proof)?;
    Ok(response(
        json!({"nodeId":req.node_id,"sourceNodeId":req.source_node_id,"target":target,"canonicalHostPath":target.host_path,"entries":entries,"bytes":bytes}),
    ))
}
