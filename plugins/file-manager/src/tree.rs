use crate::management::{fs_error, response};
use gsm_file_access::{Access, Entry, EntryKind, ReadHandle, WriteMode};
use gsm_plugin_sdk::{CallCode, CallError, Object};
use serde_json::json;
use std::{
    io::{self, Read, Write},
    path::Path,
};

pub const MAX_BYTES: u64 = 8 << 30;
pub const MAX_ITEMS: usize = 16_384;
pub const MAX_DEPTH: usize = 64;
const BATCH: usize = 128;

pub struct Node {
    pub path: String,
    pub relative: String,
    pub entry: Entry,
}

pub fn join(access: &Access, path: &str, name: &str) -> String {
    if access.is_instance() {
        return if path.is_empty() {
            name.into()
        } else {
            format!("{path}/{name}")
        };
    }
    Path::new(path)
        .join(name)
        .into_os_string()
        .into_string()
        .expect("paths originated as UTF-8")
}

fn phase(reason: &str) -> impl FnOnce(io::Error) -> CallError + '_ {
    move |error| {
        let mut failure = fs_error(error);
        failure.message = format!("{reason}：{}", failure.message);
        failure
    }
}

pub fn budget(message: &str) -> CallError {
    CallError {
        code: CallCode::ResourceExhausted,
        message: message.into(),
    }
}

pub fn snapshot(
    access: &Access,
    generation: &str,
    path: &str,
    count_bytes: bool,
) -> Result<Vec<Node>, CallError> {
    snapshot_with_check(access, generation, path, count_bytes, &|| Ok(()))
}

fn snapshot_with_check(
    access: &Access,
    generation: &str,
    path: &str,
    count_bytes: bool,
    check: &impl Fn() -> Result<(), CallError>,
) -> Result<Vec<Node>, CallError> {
    #[allow(clippy::too_many_arguments)]
    fn visit(
        access: &Access,
        generation: &str,
        node: Node,
        depth: usize,
        out: &mut Vec<Node>,
        bytes: &mut Option<u64>,
        check: &impl Fn() -> Result<(), CallError>,
    ) -> Result<(), CallError> {
        check()?;
        if out.len() >= MAX_ITEMS
            || depth > MAX_DEPTH
            || node.path.len() > 4096
            || node.relative.len() > 4096
        {
            return Err(budget("递归处理的条目数、深度或路径超出预算"));
        }
        if node.entry.kind == EntryKind::Other {
            return Err(CallError::invalid("递归操作不跟随链接、重解析点或特殊文件"));
        }
        if access.is_instance()
            && node.entry.kind == EntryKind::Directory
            && crate::instance::backup_name(&node.entry.name)
        {
            return Err(CallError::invalid(format!(
                "来源包含受管备份库 {}，未执行递归操作，请单独选择其他目录",
                node.path
            )));
        }
        if node.entry.kind == EntryKind::File
            && let Some(bytes) = bytes
        {
            *bytes = bytes
                .checked_add(node.entry.size)
                .filter(|b| *b <= MAX_BYTES)
                .ok_or_else(|| budget("文件总大小超过 8 GiB"))?;
        }
        let index = out.len();
        let is_dir = node.entry.kind == EntryKind::Directory;
        let path = node.path.clone();
        let relative = node.relative.clone();
        out.push(node);
        if !is_dir {
            return Ok(());
        }
        let mut after = None;
        loop {
            let children = access
                .list(&path, generation, after.as_deref(), BATCH)
                .map_err(phase("读取源目录"))?;
            if children.is_empty() {
                break;
            }
            let more = children.len() == BATCH;
            for entry in children {
                let name = entry.name.clone();
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.contains('/')
                    || (cfg!(windows) && name.contains('\\'))
                {
                    return Err(CallError::invalid("底层返回了不能无损表示的文件名"));
                }
                let child = Node {
                    path: join(access, &path, &name),
                    relative: if relative.is_empty() {
                        name.clone()
                    } else {
                        format!("{relative}/{name}")
                    },
                    entry,
                };
                visit(access, generation, child, depth + 1, out, bytes, check)?;
                after = Some(name);
            }
            if !more {
                break;
            }
        }
        ensure_current(access, generation, &out[index])?;
        Ok(())
    }
    let mut list = Vec::new();
    let entry = access.stat(path, generation).map_err(fs_error)?;
    visit(
        access,
        generation,
        Node {
            path: path.into(),
            relative: String::new(),
            entry,
        },
        0,
        &mut list,
        &mut count_bytes.then_some(0),
        check,
    )?;
    Ok(list)
}

pub fn ensure_current(access: &Access, generation: &str, node: &Node) -> Result<(), CallError> {
    let current = access.stat(&node.path, generation).map_err(fs_error)?;
    if current.identity != node.entry.identity || current.revision != node.entry.revision {
        return Err(CallError::invalid(
            "文件树在处理期间发生变化，未提交暂存输出",
        ));
    }
    Ok(())
}

pub fn open(access: &Access, generation: &str, node: &Node) -> Result<ReadHandle, CallError> {
    let source = access.open_read(&node.path, generation).map_err(fs_error)?;
    if source.metadata().identity != node.entry.identity
        || source.metadata().revision != node.entry.revision
    {
        return Err(CallError::invalid("处理期间源文件已被修改或替换"));
    }
    Ok(source)
}

pub fn copy_exact(source: impl Read, destination: impl Write, len: u64) -> Result<(), CallError> {
    copy_exact_with_check(source, destination, len, &|| Ok(()))
}

pub(crate) fn copy_exact_with_check(
    mut source: impl Read,
    mut destination: impl Write,
    len: u64,
    check: &impl Fn() -> Result<(), CallError>,
) -> Result<(), CallError> {
    let mut buffer = vec![0; gsm_file_access::CHUNK_SIZE];
    let mut bytes = 0;
    let mut source = (&mut source).take(len.saturating_add(1));
    loop {
        check()?;
        let count = source.read(&mut buffer).map_err(fs_error)?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        if bytes > len {
            break;
        }
        destination.write_all(&buffer[..count]).map_err(fs_error)?;
    }
    if bytes != len {
        return Err(CallError::invalid("文件内容长度在处理期间发生变化"));
    }
    Ok(())
}

pub(crate) fn abort_stage(cleanup: io::Result<()>, cause: &CallError) -> Result<(), CallError> {
    cleanup.map_err(|error| CallError {
        code: CallCode::OutcomeUnknown,
        message: format!("{}；无法确认暂存已清理：{error}", cause.message),
    })
}

pub fn copy(
    access: &Access,
    generation: &str,
    source: &str,
    target: &str,
) -> Result<Object, CallError> {
    copy_with_check(access, generation, source, target, &|| Ok(()))
}

pub(crate) fn copy_file(
    access: &Access,
    generation: &str,
    root: &Node,
    target: &str,
    mode: WriteMode,
    check: &impl Fn() -> Result<(), CallError>,
) -> Result<(), CallError> {
    if root.entry.size > MAX_BYTES {
        return Err(budget("文件总大小超过 8 GiB"));
    }
    let input = open(access, generation, root)?;
    let mut writer = access
        .begin_write(target, generation, mode)
        .map_err(fs_error)?;
    if let Err(error) = copy_exact_with_check(input, &mut writer, root.entry.size, check)
        .and_then(|_| ensure_current(access, generation, root))
        .and_then(|_| check())
    {
        abort_stage(writer.abort(), &error)?;
        return Err(error);
    }
    writer.commit().map(drop).map_err(fs_error)
}

pub(crate) fn copy_with_check(
    access: &Access,
    generation: &str,
    source: &str,
    target: &str,
    check: &impl Fn() -> Result<(), CallError>,
) -> Result<Object, CallError> {
    let nodes = snapshot_with_check(access, generation, source, true, check)?;
    let root = &nodes[0];
    check()?;
    match root.entry.kind {
        EntryKind::File => {
            copy_file(
                access,
                generation,
                root,
                target,
                WriteMode::CreateNew,
                check,
            )?;
        }
        EntryKind::Directory => {
            let parent = Path::new(target)
                .parent()
                .and_then(Path::to_str)
                .ok_or_else(|| CallError::invalid("目标目录没有父路径"))?;
            for ancestor in Path::new(parent).ancestors().filter_map(Path::to_str) {
                if ancestor.is_empty() {
                    break;
                }
                if access
                    .stat(ancestor, generation)
                    .map_err(phase("核对目标目录祖先"))?
                    .identity
                    == root.entry.identity
                {
                    return Err(CallError::invalid("不能将目录复制到自身或其子目录"));
                }
            }
            let stage = access
                .begin_directory(target, generation)
                .map_err(phase("创建目录暂存"))?;
            let result = (|| {
                for node in &nodes[1..] {
                    check()?;
                    if node.entry.kind == EntryKind::Directory {
                        stage.mkdir(&node.relative).map_err(fs_error)?;
                    } else {
                        let input = open(access, generation, node)?;
                        let mut writer = stage.begin_write(&node.relative).map_err(fs_error)?;
                        if let Err(error) =
                            copy_exact_with_check(input, &mut writer, node.entry.size, check)
                        {
                            abort_stage(writer.abort(), &error)?;
                            return Err(error);
                        }
                        writer.commit().map_err(fs_error)?;
                    }
                }
                for node in &nodes {
                    check()?;
                    ensure_current(access, generation, node)?;
                }
                check()
            })();
            if let Err(error) = result {
                abort_stage(stage.abort(), &error)?;
                return Err(error);
            }
            stage.commit().map_err(phase("发布复制结果"))?;
        }
        EntryKind::Other => unreachable!(),
    }
    Ok(response(json!({"target":target,"entries":nodes.len()})))
}

pub fn remove(
    access: &Access,
    generation: &str,
    path: &str,
    identity: &str,
) -> Result<Object, CallError> {
    remove_with_check(access, generation, path, identity, &|| Ok(()))
}

pub(crate) fn remove_with_check(
    access: &Access,
    generation: &str,
    path: &str,
    identity: &str,
    check: &impl Fn() -> Result<(), CallError>,
) -> Result<Object, CallError> {
    let nodes = snapshot_with_check(access, generation, path, false, check)?;
    if nodes[0].entry.identity != identity || nodes[0].entry.kind != EntryKind::Directory {
        return Err(CallError::invalid("等待执行期间删除目标已被替换"));
    }
    if Path::new(path).parent().is_none() {
        return Err(CallError::invalid("不能删除根目录"));
    }
    for (count, node) in nodes.iter().rev().enumerate() {
        if let Err(mut error) = check() {
            if count != 0 {
                error.code = CallCode::Internal;
                error.message = format!("删除已中止；确认删除 {count} 项，未回滚已删除内容");
            }
            return Err(error);
        }
        access
            .delete_if(
                &node.path,
                generation,
                node.entry.kind == EntryKind::Directory,
                &node.entry.identity,
            )
            .map_err(|error| {
                let mut failure = fs_error(error);
                failure.message = format!(
                    "已确认删除 {count} 项；停止于 {:?}：{}",
                    node.path, failure.message
                );
                failure
            })?;
    }
    Ok(response(json!({"removed":nodes.len()})))
}
