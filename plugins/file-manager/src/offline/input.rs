use super::{error, object};
use gsm_plugin_sdk::{CallCode, CallError, Object, TaskContext, TaskState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, ReadDir},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const RECORD_LIMIT: u64 = 64 * 1024;
const URL_LIMIT: usize = 8192;

pub struct Inputs {
    dir: PathBuf,
    writer: Mutex<()>,
    cursor: Mutex<Option<ReadDir>>,
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
pub struct Target {
    pub path: String,
    pub overwrite: bool,
}

pub struct Input {
    pub target: Target,
    pub url: String,
    pub sha256: Option<[u8; 32]>,
}

#[derive(Deserialize, Serialize)]
pub struct Record {
    pub target: Target,
    pub generation: String,
    pub reference: String,
    pub sha256: Option<[u8; 32]>,
    url_digest: [u8; 32],
    pub url: Option<String>,
    task_id: Option<String>,
}

impl Record {
    pub fn new(target: Target, url: String, sha256: Option<[u8; 32]>, generation: String) -> Self {
        Self {
            target,
            generation,
            reference: Uuid::new_v4().simple().to_string(),
            sha256,
            url_digest: Sha256::digest(url.as_bytes()).into(),
            url: Some(url),
            task_id: None,
        }
    }
    pub fn matches(&self, target: &Target, url: &str, sha256: Option<[u8; 32]>) -> bool {
        let digest: [u8; 32] = Sha256::digest(url.as_bytes()).into();
        self.target == *target && self.url_digest == digest && self.sha256 == sha256
    }
    pub fn task_params(&self) -> Object {
        object(
            json!({ "path":self.target.path, "overwrite":self.target.overwrite,
            "generation":self.generation, "inputRef":self.reference }),
        )
    }
}

impl Inputs {
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        let parent = dir
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "缺少插件状态父目录"))?;
        ensure_private(parent)?;
        ensure_private(&dir)?;
        Ok(Self {
            dir,
            writer: Mutex::new(()),
            cursor: Mutex::new(None),
        })
    }
    pub fn load(&self, request_id: &str) -> Result<Option<Record>, CallError> {
        load(&self.path(request_id)).map_err(record_error)
    }
    pub fn prepare(&self, request_id: &str, record: Record) -> Result<Record, CallError> {
        let _guard = self.writer.lock().unwrap();
        let path = self.path(request_id);
        let result = save(&path, &record, false);
        match result {
            Ok(()) => Ok(record),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let actual = load(&path)
                    .map_err(record_error)?
                    .ok_or_else(|| error(CallCode::Unavailable, "离线提交记录暂不可用"))?;
                if record.target != actual.target
                    || record.url_digest != actual.url_digest
                    || record.sha256 != actual.sha256
                {
                    Err(error(
                        CallCode::InvalidArgument,
                        "原提交号已绑定不同的离线下载参数",
                    ))
                } else {
                    Ok(actual)
                }
            }
            Err(err) => Err(record_error(err)),
        }
    }
    pub fn bind(&self, request_id: &str, reference: &str, task_id: &str) -> io::Result<()> {
        self.update(&self.path(request_id), reference, task_id, false)
    }
    pub fn erase_secret(&self, request_id: &str, reference: &str, task_id: &str) -> io::Result<()> {
        self.update(&self.path(request_id), reference, task_id, true)
    }
    fn update(&self, path: &Path, reference: &str, task_id: &str, erase: bool) -> io::Result<()> {
        let _guard = self.writer.lock().unwrap();
        let Some(mut record) = load(path)? else {
            return Ok(());
        };
        if record.reference != reference
            || record
                .task_id
                .as_ref()
                .is_some_and(|bound| bound != task_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "离线输入引用与实际任务不符",
            ));
        }
        if record.task_id.is_some() && (!erase || record.url.is_none()) {
            return Ok(());
        }
        record.task_id = Some(task_id.to_owned());
        if erase {
            record.url = None;
        }
        save(path, &record, true)
    }
    pub async fn reap(&self, context: &TaskContext, action: &str) {
        // 每次提交最多扫描一小段，跨请求推进游标；不让目录历史拖慢短动作。
        let paths = {
            let mut cursor = self.cursor.lock().unwrap();
            if cursor.is_none() {
                *cursor = fs::read_dir(&self.dir).ok();
            }
            let Some(iter) = &mut *cursor else {
                return;
            };
            let mut paths = Vec::new();
            for _ in 0..8 {
                match iter.next() {
                    Some(Ok(item)) if item.path().extension().is_some_and(|ext| ext == "json") => {
                        paths.push(item.path())
                    }
                    Some(_) => {}
                    None => {
                        *cursor = None;
                        break;
                    }
                }
            }
            paths
        };
        let work = async {
            for path in paths {
                if let Ok(Some(record)) = load(&path)
                    && record.url.is_some()
                    && let Some(task_id) = &record.task_id
                    && let Ok(task) = context.tasks.get(task_id.clone()).await
                    && task.action == action
                    && self.path(&task.request_id) == path
                    && !matches!(task.state, TaskState::Queued | TaskState::Running)
                {
                    let _ = self.update(&path, &record.reference, task_id, true);
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(150), work).await;
    }
    fn path(&self, request_id: &str) -> PathBuf {
        self.dir.join(format!(
            "{}.json",
            hex::encode(Sha256::digest(request_id.as_bytes()))
        ))
    }
}

pub fn submission(mut fields: Object) -> Result<Input, CallError> {
    let url = required(&mut fields, "url", URL_LIMIT)?;
    let parsed = url::Url::parse(&url).map_err(|_| invalid("离线源 URL 无效"))?;
    if url.chars().any(char::is_control)
        || url != url.trim()
        || parsed.host_str().is_none()
        || !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(invalid("离线源必须为无用户名、密码和片段的 HTTP(S) 直链"));
    }
    let path = required(&mut fields, "path", 16 * 1024)?;
    if path.contains('\0') {
        return Err(invalid("离线下载目标路径无效"));
    }
    let overwrite = match fields.remove("overwrite") {
        None => false,
        Some(Value::Bool(v)) => v,
        _ => return Err(invalid("覆盖参数必须是布尔值")),
    };
    let sha256 = match fields.remove("sha256") {
        None => None,
        Some(Value::String(value)) => {
            let mut bytes = [0; 32];
            hex::decode_to_slice(value, &mut bytes)
                .map_err(|_| invalid("SHA-256 必须为 64 位十六进制"))?;
            Some(bytes)
        }
        _ => return Err(invalid("SHA-256 参数无效")),
    };
    if !fields.is_empty() {
        return Err(invalid("离线下载请求包含未知参数"));
    }
    Ok(Input {
        target: Target { path, overwrite },
        url,
        sha256,
    })
}

fn required(fields: &mut Object, key: &str, max: usize) -> Result<String, CallError> {
    match fields.remove(key) {
        Some(Value::String(value)) if !value.is_empty() && value.len() <= max => Ok(value),
        _ => Err(invalid("缺少必填参数或字符串超过大小上限")),
    }
}
fn invalid(message: &'static str) -> CallError {
    error(CallCode::InvalidArgument, message)
}
fn record_error(_: io::Error) -> CallError {
    error(CallCode::Unavailable, "无法读写插件私有离线输入记录")
}

fn ensure_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(windows)]
    let created = fs::create_dir(path);
    match created {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || !private(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "离线记录目录不是私有普通目录",
        ));
    }
    Ok(())
}
fn private(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        !meta.is_symlink() && meta.permissions().mode() & 0o077 == 0
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // 继承已核验的节点状态 ACL；不跟随用户可置换的重解析点。
        !meta.is_symlink() && meta.file_attributes() & 0x400 == 0
    }
}
fn load(path: &Path) -> io::Result<Option<Record>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !meta.is_file() || !private(&meta) || meta.len() > RECORD_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "离线记录不是有界私有文件",
        ));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(RECORD_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "离线记录超限"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
}
fn save(path: &Path, value: &Record, replace: bool) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "缺少记录目录"))?;
    let mut staging = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut staging, value).map_err(io::Error::other)?;
    staging.flush()?;
    staging.as_file().sync_all()?;
    if replace {
        staging.persist(path)
    } else {
        staging.persist_noclobber(path)
    }
    .map_err(|err| err.error)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sensitive_url_never_enters_task_input_and_same_key_preserves_target() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = Inputs::open(dir.path().join("private").join("input")).unwrap();
        let target = Target {
            path: "/target".into(),
            overwrite: false,
        };
        let original = "https://example.test/a?signature=top-secret";
        let first = inputs
            .prepare(
                "request-a",
                Record::new(target.clone(), original.into(), None, "generation1".into()),
            )
            .unwrap_or_else(|error| panic!("{}", error.message));
        let replay = inputs
            .prepare(
                "request-a",
                Record::new(target.clone(), original.into(), None, "generation2".into()),
            )
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(first.reference, replay.reference);
        assert_eq!(first.generation, replay.generation);
        let wire = serde_json::to_string(&first.task_params()).unwrap();
        assert!(!wire.contains("https"));
        assert!(!wire.contains("secret"));
        assert!(
            inputs
                .prepare(
                    "request-a",
                    Record::new(
                        target.clone(),
                        "https://example.test/other".into(),
                        None,
                        "generation1".into()
                    )
                )
                .is_err()
        );
        assert!(inputs.bind("request-a", "wrong", "task-1").is_err());
        inputs
            .bind("request-a", &first.reference, "task-1")
            .unwrap();
        assert!(
            inputs
                .erase_secret("request-a", &first.reference, "task-2")
                .is_err()
        );
        inputs
            .erase_secret("request-a", &first.reference, "task-1")
            .unwrap();
        let saved = inputs
            .load("request-a")
            .unwrap_or_else(|error| panic!("{}", error.message))
            .unwrap();
        assert!(saved.url.is_none());
        assert!(saved.matches(&target, original, None));
    }
    #[test]
    fn signed_http_url_is_data_and_invalid_request_never_reports_it() {
        let values = |url: &str| object(json!({"url":url, "path":"/file"}));
        let signed = "https://example.test/signed?a=%2B";
        assert_eq!(
            submission(values(signed))
                .unwrap_or_else(|error| panic!("{}", error.message))
                .url,
            signed
        );
        for bad in [
            "file:///host/target",
            "http://name:secret@example.test/",
            "https://example.test/#secret",
        ] {
            assert!(
                !submission(values(bad))
                    .err()
                    .unwrap()
                    .message
                    .contains("secret")
            );
        }
    }
}
