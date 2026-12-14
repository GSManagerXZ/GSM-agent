use anyhow::{Context, Result, bail, ensure};
use gsm_release_package::policy::{OfflineSelection, SETUP_SNAPSHOT};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata},
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub const AGENT: &str = "gsm-agent";
pub const CLIENT: &str = "gsm-dev-client";
const RECORD: &str = "install.json";
const TRANSACTION: &str = "transaction.json";
const MAX_JSON: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub version: String,
    pub digest: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub format: u32,
    pub revision: u64,
    pub agent: Build,
    pub client: Option<Build>,
}

impl Record {
    fn validate(self) -> Result<Self> {
        ensure!(
            self.format == 1 && self.revision != 0,
            "未识别的安装记录格式"
        );
        for item in std::iter::once(&self.agent).chain(&self.client) {
            ensure!(valid_digest(&item.digest), "安装记录中的构建摘要无效");
            ensure!(
                !item.version.is_empty()
                    && item.version.len() <= 100
                    && !item.version.chars().any(char::is_control),
                "安装记录中的组件版本无效"
            );
        }
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutorSwitch {
    pub node: String,
    pub generation: String,
    pub original: String,
    pub candidate: String,
    pub listening: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Transaction {
    pub old: Option<Record>,
    pub next: Record,
    pub agent_change: bool,
    pub client_change: bool,
    pub plugin_change: bool,
    pub new_plugins: Vec<String>,
    pub applying: bool,
    pub was_running: bool,
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_selection: Option<OfflineSelection>,
    #[serde(default)]
    pub stop_for_offline_plugins: bool,
    #[serde(default)]
    pub activate_standard: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guarded_switch_started: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_switch: Option<ExecutorSwitch>,
}

impl Transaction {
    fn validate(self) -> Result<Self> {
        self.next.clone().validate()?;
        ensure!(
            self.new_plugins.len() <= 64 && (self.plugin_change || self.new_plugins.is_empty()),
            "事务中的新增插件列表无效"
        );
        for id in &self.new_plugins {
            ensure!(
                id.len() <= 120
                    && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)),
                "事务中的插件 ID 无效"
            );
        }
        if let Some(old) = &self.old {
            old.clone().validate()?;
            ensure!(
                old.revision.checked_add(1) == Some(self.next.revision),
                "事务中的版本序号不连续"
            );
            ensure!(
                self.agent_change == (old.agent != self.next.agent),
                "事务中的 Agent 变更不一致"
            );
            ensure!(
                self.client_change == (old.client != self.next.client),
                "事务中的客户端变更不一致"
            );
        } else {
            ensure!(
                self.next.revision == 1
                    && self.agent_change
                    && self.client_change == self.next.client.is_some()
                    && !self.was_running
                    && self.node_id.is_none(),
                "首装事务信息不一致"
            );
        }
        ensure!(
            !self.stop_for_offline_plugins
                || (self.offline_selection.is_some() && self.plugin_change),
            "离线覆盖的停机事务缺少插件选择"
        );
        if let Some(selection) = &self.offline_selection {
            ensure!(
                self.plugin_change
                    && valid_digest(&selection.archive_sha256)
                    && (1..=64).contains(&selection.plugin_ids.len()),
                "标准部署载荷选择无效"
            );
        }
        if let Some(executor) = &self.executor_switch {
            ensure!(
                self.old.is_some()
                    && valid_digest(&executor.original)
                    && valid_digest(&executor.candidate)
                    && executor.original != executor.candidate,
                "执行器切换日志缺少有效原构建或候选摘要"
            );
        }
        ensure!(
            self.was_running == self.node_id.is_some(),
            "事务中缺少原节点身份"
        );
        Ok(self)
    }
}

pub struct Files {
    pub root: PathBuf,
    pub control: PathBuf,
}

impl Files {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            control: root.join(".gsm-setup"),
        }
    }

    pub fn ensure_unclaimed_control(&self) -> Result<()> {
        if !directory(&self.control)? {
            return Ok(());
        }
        for path in [
            self.control.join(RECORD),
            self.control.join(TRANSACTION),
            self.backup(AGENT),
            self.backup(CLIENT),
        ] {
            ensure!(
                !regular(&path)?,
                "未登记的安装位置已有同名管理文件，不会接管：{}",
                path.display()
            );
        }
        ensure!(
            !directory(&self.staging())?,
            "未登记的安装位置已有同名暂存目录，不会接管"
        );
        Ok(())
    }

    pub fn record(&self) -> Result<Option<Record>> {
        if !directory(&self.control)? {
            return Ok(None);
        }
        read::<Record>(&self.control.join(RECORD))?
            .map(Record::validate)
            .transpose()
    }

    pub fn transaction(&self) -> Result<Option<Transaction>> {
        if !directory(&self.control)? {
            return Ok(None);
        }
        read::<Transaction>(&self.control.join(TRANSACTION))?
            .map(Transaction::validate)
            .transpose()
    }

    pub fn save(&self, value: &Record) -> Result<()> {
        write(&self.control.join(RECORD), value)
    }

    pub fn journal(&self, tx: &Transaction) -> Result<()> {
        write_json(
            &self.control.join(TRANSACTION),
            tx,
            tx.offline_selection.is_some(),
        )
    }

    pub fn cleanup_transaction(&self) -> Result<()> {
        let Some(tx) = self.transaction()? else {
            return Ok(());
        };
        if tx.agent_change && tx.old.is_some() {
            remove_file(&self.backup(AGENT))?;
        }
        if tx.client_change && tx.old.as_ref().is_some_and(|old| old.client.is_some()) {
            remove_file(&self.backup(CLIENT))?;
        }
        if tx.executor_switch.is_some() {
            remove_file(&self.backup("gsm-file-executor"))?;
        }
        if tx.plugin_change && tx.old.is_some() {
            if tx.offline_selection.is_some() {
                remove_file(&self.control.join(SETUP_SNAPSHOT))?;
            } else {
                remove_file(&self.snapshot())?;
            }
        }
        if tx.plugin_change && directory(&self.staging())? {
            // 固定暂存目录仅由持久事务创建，不使用记录提供的任意路径。
            fs::remove_dir_all(self.staging()).context("无法清理已记录的候选插件暂存目录")?;
        }
        remove_file(&self.control.join(TRANSACTION))
    }

    pub fn cleanup_control(&self) -> Result<()> {
        remove_file(&self.control.join(RECORD))?;
        remove_empty_dir(&self.control)
    }

    pub fn binary(&self, id: &str) -> PathBuf {
        self.root.join("bin").join(executable(id))
    }

    pub fn backup(&self, id: &str) -> PathBuf {
        self.control.join(format!("{id}.old"))
    }

    pub fn staging(&self) -> PathBuf {
        self.control.join("plugin-candidate")
    }

    pub fn snapshot(&self) -> PathBuf {
        self.root.join("state/.setup-snapshot.json")
    }

    pub fn verify_build(&self, id: &str, build: &Build) -> Result<()> {
        verify_digest(&self.binary(id), &build.digest)
    }
}

pub fn executable(id: &str) -> String {
    format!("{id}{}", std::env::consts::EXE_SUFFIX)
}

pub fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn exists(path: &Path) -> Result<Option<Metadata>> {
    let md = match fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("无法检查 {}", path.display())),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            md.file_attributes() & 0x400 == 0,
            "拒绝操作重解析点：{}",
            path.display()
        );
    }
    ensure!(
        !md.file_type().is_symlink(),
        "拒绝操作符号链接：{}",
        path.display()
    );
    Ok(Some(md))
}

pub fn directory(path: &Path) -> Result<bool> {
    let Some(md) = exists(path)? else {
        return Ok(false);
    };
    ensure!(md.is_dir(), "不是目录：{}", path.display());
    Ok(true)
}

pub fn regular(path: &Path) -> Result<bool> {
    let Some(md) = exists(path)? else {
        return Ok(false);
    };
    ensure!(md.is_file(), "不是常规文件：{}", path.display());
    Ok(true)
}

pub fn remove_file(path: &Path) -> Result<()> {
    if regular(path)? {
        fs::remove_file(path).with_context(|| format!("无法移除 {}", path.display()))?;
    }
    Ok(())
}

pub fn remove_empty_dir(path: &Path) -> Result<()> {
    if directory(path)? && fs::read_dir(path)?.next().transpose()?.is_none() {
        fs::remove_dir(path).with_context(|| format!("无法移除空目录 {}", path.display()))?;
    }
    Ok(())
}

pub fn file_digest(path: &Path) -> Result<String> {
    ensure!(regular(path)?, "缺少文件 {}", path.display());
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    std::io::copy(&mut file, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

pub fn verify_digest(path: &Path, expected: &str) -> Result<()> {
    ensure!(
        file_digest(path)? == expected,
        "文件校验不一致：{}",
        path.display()
    );
    Ok(())
}

pub fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if !regular(path)? {
        return Ok(None);
    }
    let mut data = Vec::new();
    File::open(path)?
        .take(MAX_JSON + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_JSON,
        "安装记录过大：{}",
        path.display()
    );
    Ok(Some(
        serde_json::from_slice(&data).with_context(|| format!("无法解析 {}", path.display()))?,
    ))
}

pub(crate) fn write(path: &Path, data: &impl Serialize) -> Result<()> {
    write_json(path, data, false)
}

pub(crate) fn write_settings(path: &Path, data: &impl Serialize) -> Result<()> {
    write_json(path, data, true)
}

fn write_json(path: &Path, data: &impl Serialize, readable: bool) -> Result<()> {
    let parent = path.parent().context("安装记录没有父目录")?;
    regular(path)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(file.as_file_mut(), data)?;
    file.write_all(b"\n")?;
    #[cfg(unix)]
    if readable {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    #[cfg(not(unix))]
    let _ = readable;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("无法写入 {}", path.display()))?;
    sync_dir(parent);
    Ok(())
}

fn sync_dir(path: &Path) {
    #[cfg(unix)]
    {
        let _ = File::open(path).and_then(|file| file.sync_all());
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub fn publish_binary(src: &Path, dest: &Path, digest: &str, overwrite: bool) -> Result<()> {
    ensure!(regular(src)?, "缺少构建 {}", src.display());
    let dest_exists = regular(dest)?;
    if dest_exists && !overwrite {
        bail!("已有不属于本安装的文件，不会覆盖：{}", dest.display());
    }
    let parent = dest.parent().context("构建缺少目标目录")?;
    ensure!(directory(parent)?, "构建目标目录不存在");
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    std::io::copy(&mut File::open(src)?, staged.as_file_mut())?;
    verify_digest(staged.path(), digest)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    staged.as_file().sync_all()?;
    if overwrite {
        staged.persist(dest)
    } else {
        staged.persist_noclobber(dest)
    }
    .with_context(|| {
        format!(
            "无法发布构建 {}；若程序正在使用该文件，请先退出",
            dest.display()
        )
    })?;
    sync_dir(parent);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_only_verified_payloads_and_preserves_an_existing_unclaimed_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source");
        let dest = dir.path().join("dest");
        fs::write(&src, b"candidate")?;
        let digest = format!("{:x}", Sha256::digest(b"candidate"));
        assert!(publish_binary(&src, &dest, &"0".repeat(64), false).is_err());
        assert!(!dest.exists());
        fs::write(&dest, b"unrelated")?;
        assert!(publish_binary(&src, &dest, &digest, false).is_err());
        assert_eq!(fs::read(&dest)?, b"unrelated");
        publish_binary(&src, &dest, &digest, true)?;
        verify_digest(&dest, &digest)
    }

    #[test]
    fn historical_logs_and_unrelated_files_allow_reinstall_but_fake_records_do_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let files = Files::new(dir.path());
        fs::create_dir(&files.control)?;
        let log = files.control.join("background.log");
        let sentinel = files.control.join("unrelated.txt");
        fs::write(&log, b"old run")?;
        fs::write(&sentinel, b"keep")?;
        files.ensure_unclaimed_control()?;
        fs::write(files.control.join(RECORD), b"untrusted placeholder")?;
        assert!(files.ensure_unclaimed_control().is_err());
        fs::remove_file(files.control.join(RECORD))?;
        files.ensure_unclaimed_control()?;
        assert_eq!(fs::read(log)?, b"old run");
        assert_eq!(fs::read(sentinel)?, b"keep");
        Ok(())
    }

    #[test]
    fn cleanup_uses_only_the_transaction_owned_staging_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let files = Files::new(dir.path());
        fs::create_dir(&files.control)?;
        fs::create_dir(files.staging())?;
        let unrelated = dir.path().join("keep");
        fs::write(&unrelated, b"unrelated")?;
        files.cleanup_transaction()?;
        assert!(files.staging().exists());
        let next = Record {
            format: 1,
            revision: 1,
            agent: Build {
                version: "1.0".into(),
                digest: "a".repeat(64),
            },
            client: None,
        };
        let tx = Transaction {
            old: None,
            next,
            agent_change: true,
            client_change: false,
            plugin_change: true,
            new_plugins: vec!["demo.echo".into()],
            applying: true,
            was_running: false,
            node_id: None,
            offline_selection: None,
            stop_for_offline_plugins: false,
            activate_standard: false,
            guarded_switch_started: None,
            executor_switch: None,
        };
        files.journal(&tx)?;
        files.cleanup_transaction()?;
        assert!(files.transaction()?.is_none());
        assert!(!files.staging().exists());
        assert_eq!(fs::read(unrelated)?, b"unrelated");
        Ok(())
    }
}
