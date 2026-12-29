pub(crate) mod decode;
pub(crate) mod encode;
mod expansion;
pub(crate) mod limits;
pub(crate) mod paths;
pub(crate) use expansion::Expansion;

use crate::{
    management::{fs_error, response},
    tree::{self, MAX_BYTES},
};
use gsm_file_access::{Access, EntryKind, WriteMode};
use gsm_plugin_sdk::{CallError, Object};
use serde_json::{Value, json};
use std::io::{self, Seek, Write};

pub use decode::run_decoder;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Zip,
    Seven,
    Tar,
    TarGz,
    TarXz,
    TarBz2,
    Gz,
    Rar,
}
impl Format {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "zip" => Self::Zip,
            "7z" => Self::Seven,
            "tar" => Self::Tar,
            "tar.gz" | "tgz" => Self::TarGz,
            "tar.xz" => Self::TarXz,
            "tar.bz2" => Self::TarBz2,
            "gz" => Self::Gz,
            "rar" => Self::Rar,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Seven => "7z",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::TarXz => "tar.xz",
            Self::TarBz2 => "tar.bz2",
            Self::Gz => "gz",
            Self::Rar => "rar",
        }
    }
    pub fn select(
        value: Option<&Value>,
        extraction_source: Option<&str>,
    ) -> Result<Self, CallError> {
        let value = match value {
            Some(value) => value.as_str().and_then(Self::parse),
            None => match extraction_source {
                None => Some(Self::Zip),
                Some(source) => {
                    let source = source.to_ascii_lowercase();
                    [
                        "tar.gz", "tar.xz", "tar.bz2", "tgz", "zip", "7z", "tar", "gz", "rar",
                    ]
                    .into_iter()
                    .find(|suffix| source.ends_with(&format!(".{suffix}")))
                    .and_then(Self::parse)
                }
            },
        }
        .ok_or_else(|| CallError::invalid("归档格式无效，或无法从文件名推断格式"))?;
        if extraction_source.is_none()
            && !matches!(value, Self::Zip | Self::Seven | Self::Tar | Self::TarGz)
        {
            return Err(CallError::invalid("该归档格式仅支持解压"));
        }
        Ok(value)
    }
}

pub fn create(
    access: &Access,
    generation: &str,
    source: &str,
    target: &str,
    format: Format,
) -> Result<Object, CallError> {
    // 先冻结源清单，再创建归档及其暂存。即使输出位于源目录，也不会被纳入。
    let mut nodes = tree::snapshot(access, generation, source, true)?;
    if nodes[0].entry.kind == EntryKind::Directory {
        nodes.remove(0);
    } else {
        nodes[0].relative = nodes[0].entry.name.clone();
    }
    let mut names = paths::Paths::default();
    for node in &nodes {
        names.add(&node.relative, node.entry.kind == EntryKind::Directory)?;
    }
    let mut scratch = limits::Scratch::new().map_err(fs_error)?;
    encode::write(&mut scratch, format, access, generation, &nodes)?;
    for node in &nodes {
        tree::ensure_current(access, generation, node)?;
    }
    scratch.rewind().map_err(fs_error)?;
    let len = scratch.len();
    let mut writer = access
        .begin_write(target, generation, WriteMode::CreateNew)
        .map_err(fs_error)?;
    if let Err(error) = tree::copy_exact(&mut scratch, &mut writer, len) {
        let _ = writer.abort();
        return Err(error);
    }
    writer.commit().map_err(fs_error)?;
    Ok(response(
        json!({"target":target,"format":format.name(),"entries":nodes.len(),"size":len.to_string()}),
    ))
}

fn decode_source(
    access: &Access,
    generation: &str,
    source: &str,
    format: Format,
    expected: Option<&str>,
    zip_manifest: bool,
) -> Result<(decode::Decoder, Option<String>), CallError> {
    let mut input = access.open_read(source, generation).map_err(fs_error)?;
    let source_meta = input.metadata().clone();
    if expected.is_some_and(|v| v != source_meta.revision) {
        return Err(CallError::invalid("源对象已变化，请重新预检归档"));
    }
    if source_meta.size > MAX_BYTES {
        return Err(tree::budget("压缩正文超过 8 GiB"));
    }
    let mut scratch = limits::Scratch::new().map_err(fs_error)?;
    tree::copy_exact(&mut input, &mut scratch, source_meta.size)?;
    drop(input);
    let current = access.stat(source, generation).map_err(fs_error)?;
    if current.revision != source_meta.revision || current.identity != source_meta.identity {
        return Err(CallError::invalid("归档源在读取期间已变化"));
    }
    let gz_name = if format == Format::Gz {
        let name = &source_meta.name;
        let stem = name
            .get(..name.len().saturating_sub(3))
            .filter(|_| name.to_ascii_lowercase().ends_with(".gz"));
        Some(stem.filter(|s| !s.is_empty()).unwrap_or("data").to_owned())
    } else {
        None
    };

    scratch.flush().map_err(fs_error)?;
    scratch.rewind().map_err(fs_error)?;
    Ok((
        decode::Decoder::start(scratch.into_file(), format, zip_manifest)?,
        gz_name,
    ))
}

pub fn extract(
    access: &Access,
    generation: &str,
    source: &str,
    target: &str,
    format: Format,
) -> Result<Object, CallError> {
    let (mut decoder, gz_name) = decode_source(access, generation, source, format, None, false)?;
    let existing = match access.stat(target, generation) {
        Ok(entry) if entry.kind == EntryKind::Directory => true,
        Ok(_) => return Err(CallError::invalid("解压目标已存在但不是目录")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(fs_error(error)),
    };
    let mut stage = access
        .begin_directory(target, generation)
        .map_err(fs_error)?;
    let result = (|| {
        let mut names = paths::Paths::default();
        let mut bytes = 0u64;
        while let Some(record) = decoder.record()? {
            let name = gz_name.as_deref().unwrap_or(&record.path);
            let validated = paths::normalize(name, record.directory)?;
            if access.is_instance() && validated.split('/').any(crate::instance::backup_name) {
                return Err(CallError::invalid("解压路径包含受管备份库，未发布此归档"));
            }
            let dirs = names.add(&validated, record.directory)?;
            for dir in dirs {
                stage.mkdir(&dir).map_err(fs_error)?;
            }
            if !record.directory {
                let mut writer = stage.begin_write(&validated).map_err(fs_error)?;
                if let Err(error) = decoder.body(&mut writer, &mut bytes, record.len) {
                    let _ = writer.abort();
                    return Err(error);
                }
                writer.commit().map_err(fs_error)?;
            }
        }
        decoder.finish()?;
        let top = names.top_level();
        if existing {
            // 先核对全部冲突，保持可复现的拒绝发生在首个发布之前。
            for name in &top {
                match access.stat(&tree::join(access, target, name), generation) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(fs_error(error)),
                    Ok(_) => {
                        return Err(CallError::invalid(format!(
                            "解压目标已有同名条目 {name:?}；未发布任何内容"
                        )));
                    }
                }
            }
        }
        Ok((names.len(), bytes, top))
    })();
    let (count, bytes, top) = match result {
        Ok(out) => out,
        Err(error) => {
            let _ = stage.abort();
            return Err(error);
        }
    };
    if existing {
        // 既有目录只逐个顶层发布，报告成功范围；不可假定全部原子。
        for (published, name) in top.iter().enumerate() {
            if let Err(error) = stage.publish_child(name) {
                let _ = stage.abort();
                let mut error = fs_error(error);
                error.message = format!(
                    "已确认发布前 {published} 个顶层条目，最后一项 {:?}，停止于 {name:?}：{}",
                    published.checked_sub(1).map(|i| &top[i]),
                    error.message
                );
                return Err(error);
            }
        }
        stage.abort().map_err(fs_error)?;
    } else {
        stage.commit().map_err(fs_error)?;
    }
    Ok(response(
        json!({"target":target,"format":format.name(),"entries":count,"size":bytes.to_string()}),
    ))
}

fn archive_error(error: impl std::fmt::Display) -> CallError {
    CallError::invalid(format!("归档解码或格式校验失败：{error}"))
}
