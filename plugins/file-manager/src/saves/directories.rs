//! 多源包保留实例相对路径，不经过世界识别、过滤或导入。
#[cfg(test)]
mod tests;
use super::*;
use crate::archive::{Format, encode, limits::Scratch, paths};
use gsm_file_access::DirectoryStage;
use std::collections::HashSet;

impl Request {
    pub(super) fn validate_directories(&self) -> Result<()> {
        ensure!(
            self.instance_id.is_some() && self.layout_hint == "directories",
            "目录备份缺少实例号或布局错误"
        );
        ensure!(
            self.export_op_id.is_none()
                && self.guard_save_id.is_none()
                && self.replace_guard_save_id.is_none()
                && self.input_rel_path.is_none()
                && self.expected_level_name.is_none(),
            "目录备份不能操作世界、导出或保护包"
        );
        if self.operation != "inspect" {
            self.library_id.context("目录备份缺少 libraryId")?;
        }
        match self.operation.as_str() {
            "pack" => {
                ensure!(
                    self.mode.as_deref() == Some("backup"),
                    "目录备份仅支持 backup 模式"
                );
                validate_sources(self.backup_directories.as_deref().unwrap_or_default())?;
            }
            "delete" => ensure!(
                self.save_id.is_some() && self.expected_sha256.is_some(),
                "删除目录备份须指定存档编号和原摘要"
            ),
            "inspect" | "cleanup" | "recover" => (),
            _ => bail!("目录备份不支持此存档操作"),
        }
        Ok(())
    }
}

fn validate_sources(paths: &[String]) -> Result<()> {
    ensure!(
        (1..=MAX_DIRECTORIES).contains(&paths.len()),
        "请指定 1 至 {MAX_DIRECTORIES} 个备份目录"
    );
    let mut names = paths::Paths::default();
    for path in paths {
        ensure!(
            ce(paths::normalize(path, true))? == *path
                && !path.split('/').any(paths::windows_alias),
            "备份目录须为无别名的实例相对路径：{path}"
        );
        ensure!(
            !path
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(ROOT) || part.eq_ignore_ascii_case(BACKUPS)),
            "备份来源与受管库冲突：{path}"
        );
        // 把所选根视作叶子：父子、重复和大小写别名均不能同时入包。
        ce(names.add_portable(path, false))?;
    }
    Ok(())
}

impl Fs<'_> {
    pub(super) fn stage_backup(&self, stage: &DirectoryStage) -> Result<(Value, Vec<Entry>)> {
        let r = self.req;
        let mut nodes = Vec::new();
        let mut names = paths::Paths::default();
        let mut dirs = HashSet::new();
        let mut total = 0;
        for path in r.backup_directories.as_ref().unwrap() {
            self.check()?;
            let tree = ce(tree::snapshot(self.access, self.generation(), path, true))
                .with_context(|| format!("读取备份源目录 {path} 失败，请核对路径及权限后重试"))?;
            ensure!(
                tree[0].entry.kind == EntryKind::Directory,
                "备份来源不是目录：{path}"
            );
            for mut node in tree {
                let dir = node.entry.kind == EntryKind::Directory;
                ensure!(
                    !node.path.split('/').any(paths::windows_alias),
                    "条目无法安全跨平台还原：{}",
                    node.path
                );
                ce(names.add_portable(&node.path, dir))?;
                if dir {
                    ensure!(
                        !node.entry.name.eq_ignore_ascii_case(ROOT),
                        "备份来源包含受管世界库 {}，请单独选择其他目录",
                        node.path
                    );
                    ensure!(
                        dirs.insert(node.entry.identity.clone()),
                        "多个备份来源指向同一目录或其子目录：{}",
                        node.path
                    );
                } else {
                    ensure!(
                        node.entry.size <= tree::MAX_BYTES - total,
                        "备份总大小超过 8 GiB"
                    );
                    total += node.entry.size;
                }
                node.relative.clone_from(&node.path);
                nodes.push(node);
            }
        }
        let mut scratch = Scratch::new()?;
        ce(encode::write(
            &mut scratch,
            Format::Zip,
            self.access,
            self.generation(),
            &nodes,
        ))
        .context("编码备份 ZIP 失败")?;
        ensure!(scratch.len() <= tree::MAX_BYTES, "备份 ZIP 超过 8 GiB");
        scratch.rewind()?;
        let mut writer = stage.begin_write("backup.zip")?;
        let mut hash = Sha256::new();
        let mut buf = [0; 65536];
        loop {
            self.check()?;
            let n = scratch.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            writer.write_all(&buf[..n])?;
        }
        let zip = writer.commit()?;
        ensure!(zip.size == scratch.len(), "暂存备份长度不符");
        let meta = json!({"schemaVersion":1,"saveId":r.save_id,"libraryId":r.library_id,"instanceId":r.instance_id,
            "opId":r.op_id,"requestId":r.request_id,"edition":r.edition,"layout":r.layout_hint,
            "backupDirectories":r.backup_directories,"sha256":hex::encode(hash.finalize()),"sizeBytes":zip.size,
            "unpackedBytes":total,"source":r.source,"name":r.name,"note":r.note,"createdAt":chrono::Utc::now().to_rfc3339()});
        let data = serde_json::to_vec(&meta)?;
        ensure!(
            data.len() <= 262144,
            "备份元数据超过 256 KiB，请缩短路径或备注后重试"
        );
        let mut writer = stage.begin_write("meta.json")?;
        writer.write_all(&data)?;
        let metadata = writer.commit()?;
        for node in &nodes {
            self.check()?;
            ce(tree::ensure_current(self.access, self.generation(), node))?;
        }
        Ok((meta, vec![zip, metadata]))
    }
}
