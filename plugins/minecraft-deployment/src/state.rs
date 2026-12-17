use crate::config::DATA_DIRECTORY;
use crate::model::{Core, RuntimeSelection, error};
use gsm_plugin_sdk::{CallCode, CallError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const MAX_STATE_FILE: u64 = 256 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Artifact {
    /// 相对部署目录的产物文件名；Forge 现代版是 args 文件。
    pub(crate) file: String,
    /// 本次产物实际使用的下载地址；重试时优先复用，避免重复调用镜像限流接口。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sha256: Option<String>,
    #[serde(default)]
    pub(crate) size: u64,
    /// `msl`、`mojang`、`papermc`、`fabric`、`forge`。
    #[serde(default)]
    pub(crate) source: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Status {
    AwaitingEula,
    Deployed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Eula {
    Pending,
    Accepted,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Properties {
    Pending,
    Written,
    Preserved,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) directory: PathBuf,
    pub(crate) core: Core,
    pub(crate) minecraft_version: String,
    #[serde(default)]
    pub(crate) build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) runtime: Option<RuntimeSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) launch: Option<Value>,
    pub(crate) java_major: u32,
    pub(crate) java_program: PathBuf,
    pub(crate) artifact: Artifact,
    pub(crate) status: Status,
    pub(crate) eula: Eula,
    pub(crate) server_properties: Properties,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) template: Option<Value>,
    #[serde(default)]
    pub(crate) notes: Vec<String>,
    pub(crate) updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task_id: Option<String>,
}

pub(crate) struct Store {
    root: PathBuf,
}

impl Store {
    pub(crate) fn open(state: &Path) -> anyhow::Result<Self> {
        let root = state.join(DATA_DIRECTORY);
        for directory in [
            root.clone(),
            root.join("cache"),
            root.join("deployments"),
            root.join("mods"),
            root.join("locks"),
            root.join("logs"),
            root.join("runtimes"),
            root.join("staging"),
        ] {
            private_dir(&directory)?;
        }
        Ok(Self { root })
    }

    pub(crate) fn data_root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn node_state(&self) -> &Path {
        self.root
            .parent()
            .expect("插件状态目录总是节点状态的直接子目录")
    }

    pub(crate) fn runtimes(&self) -> PathBuf {
        self.root.join("runtimes")
    }

    pub(crate) fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub(crate) fn staging(&self, nonce: Uuid) -> Result<PathBuf, CallError> {
        let path = self.root.join("staging").join(nonce.to_string());
        private_dir(&path).map_err(unavailable)?;
        Ok(path)
    }

    pub(crate) fn clear_staging(&self, nonce: Uuid) -> Result<(), CallError> {
        let path = self.root.join("staging").join(nonce.to_string());
        match std::fs::remove_dir_all(&path) {
            Ok(()) => Ok(()),
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(cause) => Err(unavailable(cause)),
        }
    }

    pub(crate) fn log_path(&self, name: &str) -> Result<PathBuf, CallError> {
        Ok(self.logs().join(sanitize(name)))
    }

    pub(crate) fn lock(&self, target: &Path) -> Result<File, CallError> {
        let path = self
            .root
            .join("locks")
            .join(format!("{}.lock", path_key(target)));
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            ensure_regular(&meta, "部署锁文件")?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(unavailable)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(error(
                CallCode::Unavailable,
                if target.starts_with(self.runtimes()) {
                    "同一主版本的 Java 运行时正在准备中；请等待原任务结束后重试"
                } else {
                    "同一部署目录已有未完成的操作；请先查询原部署任务"
                },
            )),
            Err(std::fs::TryLockError::Error(cause)) => Err(unavailable(cause)),
        }
    }

    fn record_path(&self, target: &Path) -> PathBuf {
        self.root
            .join("deployments")
            .join(format!("{}.json", path_key(target)))
    }

    pub(crate) fn record(&self, target: &Path) -> Result<Option<Record>, CallError> {
        let path = self.record_path(target);
        let Some(bytes) = read_small(&path)? else {
            return Ok(None);
        };
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| {
            error(
                CallCode::Unavailable,
                format!("部署记录 {} 已损坏；请先核对，未执行覆盖", path.display()),
            )
        })?;
        if record.directory != target {
            return Err(error(
                CallCode::Unavailable,
                "部署记录路径与当前目标不一致；未执行覆盖",
            ));
        }
        Ok(Some(record))
    }

    pub(crate) fn save(&self, record: &Record) -> Result<(), CallError> {
        let bytes = serde_json::to_vec(record)
            .map_err(|_| error(CallCode::Internal, "部署记录无法编码"))?;
        persist(&self.record_path(&record.directory), &bytes).map_err(unavailable)
    }

    /// 返回缓存内容及其年龄（秒）；过期判断由调用方按用途决定。
    pub(crate) fn cached_json(&self, key: &str) -> Option<(u64, Value)> {
        let path = self.cache().join(format!("{}.json", sanitize(key)));
        let bytes = read_small(&path).ok()??;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        let fetched = value.get("fetchedAtMs").and_then(Value::as_i64)?;
        let body = value.get("body")?.clone();
        let age = now_ms().saturating_sub(fetched).max(0) as u64 / 1000;
        Some((age, body))
    }

    /// 返回缓存内容（如果存在且未超过 TTL）。
    pub(crate) fn cached_json_ttl(&self, key: &str, ttl: Duration) -> Option<Value> {
        let (age, body) = self.cached_json(key)?;
        (age < ttl.as_secs()).then_some(body)
    }

    pub(crate) fn put_cache(&self, key: &str, body: &Value) -> Result<(), CallError> {
        let value = json!({"fetchedAtMs": now_ms(), "body": body});
        let bytes = serde_json::to_vec(&value)
            .map_err(|_| error(CallCode::Internal, "缓存内容无法编码"))?;
        persist(
            &self.cache().join(format!("{}.json", sanitize(key))),
            &bytes,
        )
        .map_err(unavailable)
    }

    /// 已准备好的 Java 运行时概览；只读标记，不执行 Java。
    pub(crate) fn runtime_report(&self) -> Result<Vec<Value>, CallError> {
        let mut runtimes = Vec::new();
        let entries = std::fs::read_dir(self.runtimes()).map_err(unavailable)?;
        for entry in entries {
            let entry = entry.map_err(unavailable)?;
            if !entry.file_type().map_err(unavailable)?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("temurin-") {
                continue;
            }
            let Some(bytes) = read_small(&entry.path().join("runtime.json"))? else {
                continue;
            };
            let marker: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            runtimes.push(json!({
                "key": name,
                "major": marker.get("major").cloned().unwrap_or(Value::Null),
                "version": marker.get("version").cloned().unwrap_or(Value::Null),
                "program": marker.get("program").cloned().unwrap_or(Value::Null),
            }));
        }
        Ok(runtimes)
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub(crate) fn path_key(target: &Path) -> String {
    let text = target.to_string_lossy();
    let text = if cfg!(windows) {
        text.replace('\\', "/").to_lowercase()
    } else {
        text.into_owned()
    };
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn sanitize(key: &str) -> String {
    let mut output = String::with_capacity(key.len().min(120));
    for character in key.chars().take(120) {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            output.push(character);
        } else {
            output.push('_');
        }
    }
    if output.is_empty() {
        "empty".into()
    } else {
        output
    }
}

fn ensure_regular(meta: &std::fs::Metadata, what: &str) -> Result<(), CallError> {
    if !meta.is_file() || crate::paths::redirected(meta) {
        return Err(error(
            CallCode::Unavailable,
            format!("{what}不是普通文件；拒绝继续"),
        ));
    }
    Ok(())
}

pub(crate) fn read_small(path: &Path) -> Result<Option<Vec<u8>>, CallError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(unavailable(cause)),
    };
    ensure_regular(&meta, "插件状态文件")?;
    if meta.len() > MAX_STATE_FILE {
        return Err(error(
            CallCode::Unavailable,
            "插件状态文件超过大小上限；拒绝读取",
        ));
    }
    let file = File::open(path).map_err(unavailable)?;
    let mut bytes = Vec::new();
    file.take(MAX_STATE_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.len() as u64 > MAX_STATE_FILE {
        return Err(error(
            CallCode::Unavailable,
            "插件状态文件超过大小上限；拒绝读取",
        ));
    }
    Ok(Some(bytes))
}

pub(crate) fn persist(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "状态路径缺少父目录")
    })?;
    let mut staging = tempfile::NamedTempFile::new_in(parent)?;
    staging.write_all(bytes)?;
    staging.as_file().sync_all()?;
    staging.persist(path).map_err(|error| error.error)?;
    sync_directory(parent)
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    match builder.create(path) {
        Ok(()) => (),
        Err(cause) if cause.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(cause) => return Err(cause),
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() || crate::paths::redirected(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "插件状态目录不是普通目录",
        ));
    }
    Ok(())
}

pub(crate) fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return File::open(path)?.sync_all();
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn unavailable(cause: impl std::fmt::Display) -> CallError {
    error(
        CallCode::Unavailable,
        format!("插件私有状态不可用：{cause}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_written_by_older_versions_with_a_trailing_separator_stay_reachable() {
        // 旧版 Linux 的 std::path::absolute 保留结尾分隔符，部署记录按该写法散列落盘；
        // 现在的目录校验仍接受并保留这种写法，deployment.get 与带记录的 mods.list 才能按原键查到。
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let plain = temp.path().join("legacy server");
        let text = format!("{}/", plain.display());
        let suffixed = PathBuf::from(&text);
        let target = crate::paths::normalize(&suffixed).unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(target.as_os_str(), suffixed.as_os_str());
        // 旧版落盘时的散列规则：Windows 统一分隔符并转小写，其他平台原样；这里独立重算一遍，
        // 再与记录键比较，避免测试直接调用被测函数而失去对照意义。
        let legacy_key = |text: &str| {
            let folded = if cfg!(windows) {
                text.replace('\\', "/").to_lowercase()
            } else {
                text.to_owned()
            };
            hex::encode(Sha256::digest(folded.as_bytes()))
        };
        let key = legacy_key(&text);
        assert_eq!(path_key(&target), key);
        assert_ne!(key, legacy_key(&plain.to_string_lossy()));
        let record = Record {
            directory: suffixed.clone(),
            core: Core::Vanilla,
            minecraft_version: "1.21.4".into(),
            build: None,
            runtime: None,
            launch: None,
            java_major: 21,
            java_program: PathBuf::from("/jre/bin/java"),
            artifact: Artifact {
                file: "server.jar".into(),
                url: None,
                sha1: None,
                sha256: None,
                size: 3,
                source: "msl".into(),
            },
            status: Status::Deployed,
            eula: Eula::Accepted,
            server_properties: Properties::Written,
            template: None,
            notes: vec![],
            updated_at_ms: 1,
            task_id: Some("legacy".into()),
        };
        // 按旧版的做法直接落到带尾斜杠写法的键下。
        std::fs::write(
            store
                .data_root()
                .join("deployments")
                .join(format!("{key}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let loaded = store
            .record(&target)
            .unwrap_or_else(|failure| panic!("{}", failure.message))
            .expect("旧记录必须按原键查到");
        assert_eq!(loaded.directory, suffixed);
        assert_eq!(loaded.task_id.as_deref(), Some("legacy"));
        // 去掉尾斜杠是另一个键，与旧版一致：不会把别的目录误认成这条记录。
        // 注意不能用 parent()：它去掉的是最后一级目录名，而不是结尾分隔符。
        assert_eq!(
            plain,
            Path::new(&text).parent().unwrap().join("legacy server")
        );
        // Path 的比较忽略结尾分隔符，拼写差别要按原始字节比较。
        assert_eq!(plain, suffixed);
        assert_ne!(plain.as_os_str(), suffixed.as_os_str());
        assert!(
            store
                .record(&plain)
                .unwrap_or_else(|failure| panic!("{}", failure.message))
                .is_none()
        );
    }

    #[test]
    fn records_and_caches_roundtrip_within_the_private_root() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let target = temp.path().join("server");
        std::fs::create_dir_all(&target).unwrap();
        assert!(
            store
                .record(&target)
                .unwrap_or_else(|failure| panic!("{}", failure.message))
                .is_none()
        );
        let record = Record {
            directory: target.clone(),
            core: Core::Vanilla,
            minecraft_version: "1.21.4".into(),
            build: None,
            runtime: None,
            launch: None,
            java_major: 21,
            java_program: PathBuf::from(if cfg!(windows) {
                r"C:\jre\bin\java.exe"
            } else {
                "/jre/bin/java"
            }),
            artifact: Artifact {
                file: "server.jar".into(),
                url: Some("https://example.invalid/server.jar".into()),
                sha1: Some("abc".into()),
                sha256: None,
                size: 3,
                source: "msl".into(),
            },
            status: Status::AwaitingEula,
            eula: Eula::Pending,
            server_properties: Properties::Pending,
            template: None,
            notes: vec![],
            updated_at_ms: now_ms(),
            task_id: Some("fixture".into()),
        };
        store
            .save(&record)
            .unwrap_or_else(|failure| panic!("{}", failure.message));
        let loaded = store
            .record(&target)
            .unwrap_or_else(|failure| panic!("{}", failure.message))
            .unwrap();
        assert_eq!(loaded.minecraft_version, "1.21.4");
        assert_eq!(loaded.artifact.file, "server.jar");
        assert!(store.cached_json("missing").is_none());
        store
            .put_cache("paper.builds.1.21.4", &json!({"builds": [1]}))
            .unwrap_or_else(|failure| panic!("{}", failure.message));
        let (age, body) = store.cached_json("paper.builds.1.21.4").unwrap();
        assert_eq!(body, json!({"builds": [1]}));
        assert!(age < 60);
        assert_eq!(
            store.cached_json_ttl("paper.builds.1.21.4", Duration::from_secs(60)),
            Some(body.clone())
        );
        assert!(
            store
                .cached_json_ttl("paper.builds.1.21.4", Duration::ZERO)
                .is_none()
        );
        let other = temp.path().join("server2");
        std::fs::create_dir_all(&other).unwrap();
        assert!(
            store
                .record(&other)
                .unwrap_or_else(|failure| panic!("{}", failure.message))
                .is_none()
        );
        assert!(store.lock(&target).is_ok());
    }
}
