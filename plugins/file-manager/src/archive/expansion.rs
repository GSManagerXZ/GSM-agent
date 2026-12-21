//! 预检不暂存展开正文；仅执行阶段可发布，偏移由实际解码字节决定。
use super::{Format, decode_source, limits::Scratch, paths};
use crate::{management::fs_error, tree};
use gsm_file_access::{Access, WriteHandle, WriteMode};
use gsm_plugin_sdk::CallError;
use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom},
    ops::Range,
};

pub(crate) struct Expansion {
    data: Option<Scratch>,
    // 包括隐式目录和目标根。按前缀排序使父项总先于后代。
    entries: BTreeMap<String, Option<Range<u64>>>,
}

impl Expansion {
    pub fn decode(
        access: &Access,
        generation: &str,
        source: &str,
        revision: &str,
        format: Format,
        preview: bool,
        (total, remaining): (&mut u64, &mut usize),
    ) -> Result<Self, CallError> {
        let zip_manifest = preview && format == Format::Zip;
        let (mut decoder, gz_name) = decode_source(
            access,
            generation,
            source,
            format,
            Some(revision),
            zip_manifest,
        )?;
        let mut names = paths::Paths::default();
        let mut data = (!preview)
            .then(Scratch::new)
            .transpose()
            .map_err(fs_error)?;
        let base = *total;
        let mut entries = BTreeMap::from([(String::new(), None)]);
        while let Some(record) = decoder.record()? {
            let path =
                paths::normalize(gz_name.as_deref().unwrap_or(&record.path), record.directory)?;
            let dirs = names.add(&path, record.directory)?;
            *remaining = remaining
                .checked_sub(dirs.len() + usize::from(!record.directory))
                .ok_or_else(|| tree::budget("本批解压条目超过预算，请分批操作"))?;
            for dir in dirs {
                entries.insert(dir, None);
            }
            if !record.directory {
                let start = *total - base;
                if zip_manifest {
                    let len = record
                        .len
                        .ok_or_else(|| CallError::invalid("ZIP 清单缺少条目长度"))?;
                    if len > tree::MAX_BYTES - *total {
                        return Err(tree::budget("解压输出超过 8 GiB"));
                    }
                    *total += len;
                } else if let Some(file) = &mut data {
                    decoder.body(file, total, record.len)?;
                } else {
                    decoder.body(&mut std::io::sink(), total, record.len)?;
                }
                entries.insert(path, Some(start..*total - base));
            }
        }
        decoder.finish()?;
        Ok(Self { data, entries })
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, bool)> {
        self.entries
            .iter()
            .map(|(name, range)| (name.as_str(), range.is_none()))
    }

    // 已存在的目录只合并需要写的子项；缺失的子树仍整树暂存、不可覆盖发布。
    pub fn publish(
        &mut self,
        access: &Access,
        generation: &str,
        target: &str,
        name: &str,
        mode: WriteMode,
    ) -> Result<(), CallError> {
        let data = self
            .data
            .as_mut()
            .ok_or_else(|| CallError::invalid("不能发布预检清单，请提交解压执行任务"))?;
        if let Some(range) = &self.entries[name] {
            let writer = access
                .begin_write(target, generation, mode)
                .map_err(fs_error)?;
            return write(data, range, writer);
        }
        let stage = access
            .begin_directory(target, generation)
            .map_err(fs_error)?;
        let prefix = if name.is_empty() {
            String::new()
        } else {
            format!("{name}/")
        };
        let result = (|| {
            for (child, range) in self.entries.range(prefix.clone()..) {
                let Some(path) = child.strip_prefix(&prefix) else {
                    break;
                };
                if path.is_empty() {
                    continue;
                }
                if let Some(range) = range {
                    write(data, range, stage.begin_write(path).map_err(fs_error)?)?;
                } else {
                    stage.mkdir(path).map_err(fs_error)?;
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            tree::abort_stage(stage.abort(), &error)?;
            return Err(error);
        }
        stage.commit().map_err(fs_error)
    }
}

fn write(data: &mut Scratch, range: &Range<u64>, mut writer: WriteHandle) -> Result<(), CallError> {
    let len = range.end - range.start;
    if let Err(error) = data
        .seek(SeekFrom::Start(range.start))
        .map_err(fs_error)
        .and_then(|_| tree::copy_exact(data.take(len), &mut writer, len))
    {
        tree::abort_stage(writer.abort(), &error)?;
        return Err(error);
    }
    writer.commit().map(drop).map_err(fs_error)
}
