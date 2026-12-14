//! 只暂存原始发行归档：验证内容完整不代表发行签名可信。
use anyhow::{Context, Result, ensure};
use gsm_node_api::{TransferBody, TransferGrant, proto};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncWriteExt, time::timeout};
use tokio_stream::StreamExt;
use tonic::Status;
use uuid::Uuid;

pub(super) const MAX_ARCHIVE_BYTES: u64 = 1 << 30;
const MAX_STAGED_BYTES: u64 = 4 * MAX_ARCHIVE_BYTES;
const MAX_PENDING: usize = 8;
const MAX_RECEIVERS: usize = 3;
const MAX_RECORDS: usize = 256;
const DISK_HEADROOM: u64 = 16 * 1024 * 1024;
const TICKET_TTL: Duration = Duration::from_secs(10 * 60);
const RECEIVE_TTL: Duration = Duration::from_secs(15 * 60);
const IDLE_LIMIT: Duration = Duration::from_secs(20);
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const KEEP_FAILURE: Duration = Duration::from_secs(20 * 60);
const TEMP_PREFIX: &str = ".receiving-";
const RECEIPT_LIMIT: u64 = 4096;

pub(super) struct Uploads {
    shared: Arc<Shared>,
}

struct Shared {
    root: PathBuf,
    index: Mutex<HashMap<String, Record>>,
    _lease: File,
}

#[derive(Clone, Debug)]
pub(super) struct Received {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
    pub(super) size: u64,
    _retention: Arc<()>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    request_id: String,
    size: u64,
    expected: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    id: String,
    intent: Intent,
    sha256: String,
    finished_at: i64,
}

struct Record {
    intent: Intent,
    bytes: u64,
    state: Phase,
    retention: Arc<()>,
}

enum Phase {
    Offered {
        secret: String,
        deadline: Instant,
        expires_at: i64,
    },
    Receiving,
    Complete(Receipt),
    Failed {
        error: String,
        until: i64,
    },
    Expired {
        until: i64,
    },
}

impl Intent {
    fn valid(&self) -> bool {
        !self.request_id.is_empty()
            && self.request_id.len() <= 128
            && self
                .request_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            && (1..=MAX_ARCHIVE_BYTES).contains(&self.size)
            && self
                .expected
                .as_deref()
                .is_none_or(|digest| lower_hex(digest, 64))
    }
}

impl Uploads {
    pub(super) fn open(state: &Path) -> Result<Self> {
        let state = crate::privacy::open(state)?;
        let root = crate::privacy::open(&state.join("package-uploads"))?;
        let lease = open_file(&root.join("lease"), true)?;
        fs2::FileExt::try_lock_exclusive(&lease).context("包暂存目录已被另一 Agent 进程锁定")?;
        let index = recover(&root)?;
        let uploads = Self {
            shared: Arc::new(Shared {
                root,
                index: Mutex::new(index),
                _lease: lease,
            }),
        };
        {
            let mut index = uploads.shared.index();
            uploads.shared.prune(&mut index);
        }
        Ok(uploads)
    }

    pub(super) fn begin(
        &self,
        request: proto::BeginPackageUploadRequest,
    ) -> Result<TransferGrant, Status> {
        let intent = Intent {
            request_id: request.request_id,
            size: request.size,
            expected: request
                .archive_sha256
                .map(|value| value.to_ascii_lowercase()),
        };
        if !intent.valid() {
            return Err(Status::invalid_argument(
                "包上传请求标识、归档大小或 SHA-256 格式无效",
            ));
        }
        let mut index = self.shared.index();
        self.shared.prune(&mut index);
        if let Some((id, record)) = index
            .iter()
            .find(|(_, r)| r.intent.request_id == intent.request_id)
        {
            if record.intent.size != intent.size || record.intent.expected != intent.expected {
                return Err(Status::already_exists(
                    "同一上传请求标识不得用于不同的归档参数",
                ));
            }
            return match &record.state {
                Phase::Offered {
                    secret, expires_at, ..
                } => Ok(TransferGrant {
                    id: id.clone(),
                    ticket: secret.clone(),
                    expires_at_unix_seconds: *expires_at,
                }),
                _ => Err(Status::already_exists(format!(
                    "该上传请求已受理，请查询传输 {id}；不会重新签发票据"
                ))),
            };
        }
        let (pending, staged, reserved) = index.values().fold(
            (0usize, 0u64, 0u64),
            |(count, staged, reserved), r| match r.state {
                Phase::Offered { .. } | Phase::Receiving => (
                    count + 1,
                    staged.saturating_add(r.intent.size),
                    reserved.saturating_add(r.intent.size),
                ),
                Phase::Complete(_) => (count, staged.saturating_add(r.intent.size), reserved),
                _ => (count, staged, reserved),
            },
        );
        if index.len() >= MAX_RECORDS
            || pending >= MAX_PENDING
            || staged.saturating_add(intent.size) > MAX_STAGED_BYTES
        {
            return Err(Status::resource_exhausted("包暂存数量或总空间达到上限"));
        }
        let free = fs2::available_space(&self.shared.root)
            .map_err(|_| Status::unavailable("无法核对包暂存可用空间"))?;
        if free
            < reserved
                .saturating_add(intent.size)
                .saturating_add(DISK_HEADROOM)
        {
            return Err(Status::resource_exhausted("包暂存磁盘没有足够可用空间"));
        }
        let id = loop {
            let id = Uuid::new_v4().simple().to_string();
            if !index.contains_key(&id) {
                break id;
            }
        };
        let ticket = Uuid::new_v4().simple().to_string();
        let expires_at = unix_secs().saturating_add(TICKET_TTL.as_secs() as i64);
        index.insert(
            id.clone(),
            Record {
                intent,
                bytes: 0,
                retention: Arc::new(()),
                state: Phase::Offered {
                    secret: ticket.clone(),
                    deadline: Instant::now() + TICKET_TTL,
                    expires_at,
                },
            },
        );
        Ok(TransferGrant {
            id,
            ticket,
            expires_at_unix_seconds: expires_at,
        })
    }

    pub(super) fn status(
        &self,
        request: proto::TransferQuery,
    ) -> Result<proto::PackageUpload, Status> {
        let id = request.transfer_id;
        require_id(&id)?;
        let mut index = self.shared.index();
        self.shared.prune(&mut index);
        let record = index.get(&id).ok_or_else(missing)?;
        let (state, error, sha256) = match &record.state {
            Phase::Offered { .. } => (proto::TransferState::Ready, String::new(), None),
            Phase::Receiving => (proto::TransferState::InProgress, String::new(), None),
            Phase::Complete(receipt) => (
                proto::TransferState::Complete,
                String::new(),
                Some(receipt.sha256.clone()),
            ),
            Phase::Failed { error, .. } => (proto::TransferState::Failed, error.clone(), None),
            Phase::Expired { .. } => (
                proto::TransferState::Expired,
                "包上传票据已过期".into(),
                None,
            ),
        };
        Ok(proto::PackageUpload {
            transfer: Some(proto::TransferStatus {
                transfer_id: id,
                state: state.into(),
                bytes_transferred: record.bytes,
                total_size: Some(record.intent.size),
                error,
            }),
            archive_sha256: sha256,
        })
    }

    pub(super) fn ready(&self, id: &str) -> Result<Received, Status> {
        require_id(id)?;
        let mut index = self.shared.index();
        self.shared.prune(&mut index);
        let record = index.get(id).ok_or_else(missing)?;
        let Phase::Complete(receipt) = &record.state else {
            return Err(Status::failed_precondition(
                "包归档尚未完整收到，不能准备应用",
            ));
        };
        let path = archive_path(&self.shared.root, id);
        let content = open_file(&path, false)
            .map_err(|_| Status::failed_precondition("已接收的暂存归档缺失或不是私有常规文件"))?;
        if content
            .metadata()
            .map_err(|_| Status::unavailable("无法读取暂存归档属性"))?
            .len()
            != receipt.intent.size
        {
            return Err(Status::failed_precondition("已接收的暂存归档大小已变化"));
        }
        Ok(Received {
            path,
            sha256: receipt.sha256.clone(),
            size: receipt.intent.size,
            _retention: record.retention.clone(),
        })
    }

    #[cfg(test)]
    async fn receive(
        &self,
        id: String,
        ticket: String,
        length: Option<u64>,
        body: TransferBody,
    ) -> Result<(), Status> {
        self.receive_with_policy(id, ticket, length, body, None)
            .await
    }

    pub(super) async fn receive_with_policy(
        &self,
        id: String,
        ticket: String,
        length: Option<u64>,
        body: TransferBody,
        state: Option<PathBuf>,
    ) -> Result<(), Status> {
        require_id(&id)?;
        require_id(&ticket)?;
        let (mut claim, intent) = self.claim(id, ticket)?;
        if length.is_some_and(|size| size != intent.size) {
            return Err(claim.fail(Status::invalid_argument(
                "HTTP 正文长度与申请的归档大小不符",
            )));
        }
        let received = timeout(RECEIVE_TTL, claim.write_body(body, &intent)).await;
        let (temp, receipt) = match received {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => return Err(claim.fail(error)),
            Err(_) => return Err(claim.fail(Status::deadline_exceeded("包上传超过总时限"))),
        };
        // 内容已读全、摘要核验且同步落盘后进入提交；此时断线不撤销提交，查询可核实。
        tokio::task::spawn_blocking(move || {
            let _payload = match state
                .as_deref()
                .map(crate::lifecycle::payload_write)
                .transpose()
            {
                Ok(guard) => guard,
                Err(error) => return Err(claim.fail(super::policy_status(error))),
            };
            if publish(&claim.shared.root, temp, &receipt).is_err() {
                return Err(claim.fail(Status::unavailable("无法发布已核验的归档暂存记录")));
            }
            claim.complete(receipt);
            Ok(())
        })
        .await
        .map_err(|_| Status::unavailable("包暂存提交中断，请查询该传输的实际状态"))?
    }

    fn claim(&self, id: String, ticket: String) -> Result<(Claim, Intent), Status> {
        let mut index = self.shared.index();
        self.shared.prune(&mut index);
        let receivers = index
            .values()
            .filter(|r| matches!(r.state, Phase::Receiving))
            .count();
        let record = index.get_mut(&id).ok_or_else(missing)?;
        let Phase::Offered { secret, .. } = &record.state else {
            return Err(missing());
        };
        // 票据仅保留在内存，使用固定长度比较，失败不消费有效票据。
        let difference = secret
            .bytes()
            .zip(ticket.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b));
        if std::hint::black_box(difference) != 0 {
            return Err(missing());
        }
        if receivers >= MAX_RECEIVERS {
            return Err(Status::resource_exhausted("正在接收的包上传已达并发上限"));
        }
        record.state = Phase::Receiving;
        Ok((
            Claim {
                shared: self.shared.clone(),
                id,
                settled: false,
            },
            record.intent.clone(),
        ))
    }
}

impl Shared {
    fn index(&self) -> MutexGuard<'_, HashMap<String, Record>> {
        self.index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn prune(&self, index: &mut HashMap<String, Record>) {
        let now = unix_secs();
        let until = now.saturating_add(KEEP_FAILURE.as_secs() as i64);
        let pending = self
            .root
            .parent()
            .and_then(|state| super::handoff::pending_request(state).ok().flatten());
        index.retain(|id, record| {
            match &record.state {
                Phase::Offered { deadline, .. } if Instant::now() >= *deadline => {
                    record.state = Phase::Expired { until }
                }
                Phase::Failed { until, .. } | Phase::Expired { until } if now >= *until => {
                    return false;
                }
                Phase::Complete(receipt)
                    if now >= receipt.finished_at.saturating_add(KEEP.as_secs() as i64)
                        && Arc::strong_count(&record.retention) == 1
                        && pending.as_ref().is_none_or(|request| {
                            request.upload_id != *id || request.archive_sha256 != receipt.sha256
                        }) =>
                {
                    // 归档先删；元数据随后移除。若不能移除完整记录，不释放该 ID 供新上传。
                    if remove_owned(&archive_path(&self.root, id)).is_ok()
                        && remove_owned(&receipt_path(&self.root, id)).is_ok()
                    {
                        return false;
                    }
                }
                _ => {}
            }
            true
        });
    }
}

struct Claim {
    shared: Arc<Shared>,
    id: String,
    settled: bool,
}

impl Claim {
    async fn write_body(
        &self,
        body: TransferBody,
        intent: &Intent,
    ) -> Result<(tempfile::NamedTempFile, Receipt), Status> {
        let temp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(&self.shared.root)
            .map_err(|_| Status::unavailable("无法创建私有归档暂存文件"))?;
        check_regular(temp.as_file()).map_err(|_| Status::unavailable("归档暂存文件权限不安全"))?;
        let mut output = tokio::fs::File::from_std(
            temp.reopen()
                .map_err(|_| Status::unavailable("无法打开归档暂存文件"))?,
        );
        let mut input = body.into_data_stream();
        let mut sha = Sha256::new();
        let mut bytes = 0u64;
        loop {
            let next = timeout(IDLE_LIMIT, input.next())
                .await
                .map_err(|_| Status::deadline_exceeded("等待下一段包上传正文超时"))?;
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.map_err(|_| Status::aborted("包上传正文在接收时中断"))?;
            bytes = bytes
                .checked_add(chunk.len() as u64)
                .filter(|size| *size <= intent.size)
                .ok_or_else(|| Status::invalid_argument("实际归档正文大于申请大小"))?;
            output
                .write_all(&chunk)
                .await
                .map_err(|_| Status::unavailable("写入归档暂存失败，可能磁盘已满"))?;
            sha.update(&chunk);
            if let Some(record) = self.shared.index().get_mut(&self.id) {
                record.bytes = bytes;
            }
        }
        if bytes != intent.size {
            return Err(Status::invalid_argument("实际归档正文小于申请大小"));
        }
        let sha256 = hex::encode(sha.finalize());
        if intent
            .expected
            .as_ref()
            .is_some_and(|expected| *expected != sha256)
        {
            return Err(Status::invalid_argument("实际归档 SHA-256 与预期不符"));
        }
        output
            .flush()
            .await
            .map_err(|_| Status::unavailable("刷新归档暂存文件失败"))?;
        output
            .sync_all()
            .await
            .map_err(|_| Status::unavailable("同步归档暂存文件失败"))?;
        drop(output);
        Ok((
            temp,
            Receipt {
                id: self.id.clone(),
                intent: intent.clone(),
                sha256,
                finished_at: unix_secs(),
            },
        ))
    }

    fn fail(&mut self, error: Status) -> Status {
        if let Some(record) = self.shared.index().get_mut(&self.id) {
            record.state = Phase::Failed {
                error: error.message().into(),
                until: unix_secs().saturating_add(KEEP_FAILURE.as_secs() as i64),
            };
        }
        self.settled = true;
        error
    }

    fn complete(&mut self, receipt: Receipt) {
        if let Some(record) = self.shared.index().get_mut(&self.id) {
            record.state = Phase::Complete(receipt);
        }
        self.settled = true;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.settled {
            self.fail(Status::aborted("包上传连接已中断；票据不可重用"));
        }
    }
}

fn lower_hex(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn require_id(id: &str) -> Result<(), Status> {
    if lower_hex(id, 32) {
        Ok(())
    } else {
        Err(missing())
    }
}

fn missing() -> Status {
    Status::not_found("没有可用的包上传传输或票据")
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|age| i64::try_from(age.as_secs()).ok())
        .unwrap_or(0)
}

fn archive_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{id}.archive"))
}
fn receipt_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{id}.receipt"))
}

fn publish(root: &Path, temp: tempfile::NamedTempFile, receipt: &Receipt) -> Result<()> {
    let archive = archive_path(root, &receipt.id);
    let mut manifest = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(root)?;
    check_regular(manifest.as_file())?;
    serde_json::to_writer(&mut manifest, receipt)?;
    manifest.flush()?;
    manifest.as_file().sync_all()?;
    temp.persist_noclobber(&archive)
        .map_err(|error| error.error)?;
    let written = (|| -> Result<()> {
        sync_directory(root)?;
        manifest
            .persist_noclobber(receipt_path(root, &receipt.id))
            .map_err(|error| error.error)?;
        // 回执重命名是提交点。目录刷新失败不意味着公开的回执尚未提交。
        let _ = sync_directory(root);
        Ok(())
    })();
    if written.is_err() {
        let _ = remove_owned(&archive);
    }
    written
}

fn recover(root: &Path) -> Result<HashMap<String, Record>> {
    let mut index = HashMap::new();
    let mut archives = Vec::new();
    for (entry_count, entry) in fs::read_dir(root)?.enumerate() {
        ensure!(entry_count <= MAX_RECORDS * 4, "私有包暂存目录条目数量异常");
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if let Some(id) = name.strip_suffix(".receipt").filter(|id| lower_hex(id, 32)) {
            let mut bytes = Vec::new();
            open_file(&entry.path(), false)?
                .take(RECEIPT_LIMIT + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= RECEIPT_LIMIT,
                "包上传回执超出长度限制"
            );
            let receipt: Receipt =
                serde_json::from_slice(&bytes).context("包上传回执 JSON 无效")?;
            ensure!(
                receipt.id == id
                    && receipt.finished_at > 0
                    && receipt.intent.valid()
                    && lower_hex(&receipt.sha256, 64)
                    && receipt
                        .intent
                        .expected
                        .as_ref()
                        .is_none_or(|expected| *expected == receipt.sha256),
                "包上传回执内容无效"
            );
            let archive = archive_path(root, id);
            match open_file(&archive, false) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    remove_owned(&entry.path())?;
                    continue;
                }
                Ok(file) => ensure!(
                    file.metadata()?.len() == receipt.intent.size,
                    "包暂存归档与回执的大小不符"
                ),
                Err(error) => return Err(error.into()),
            }
            ensure!(index.len() < MAX_RECORDS, "包上传回执超过数量限制");
            index.insert(
                id.into(),
                Record {
                    intent: receipt.intent.clone(),
                    bytes: receipt.intent.size,
                    state: Phase::Complete(receipt),
                    retention: Arc::new(()),
                },
            );
        } else if let Some(id) = name.strip_suffix(".archive").filter(|id| lower_hex(id, 32)) {
            archives.push((id.to_owned(), entry.path()));
        } else if name.starts_with(TEMP_PREFIX) {
            remove_owned(&entry.path())?;
        }
    }
    for (id, archive) in archives {
        if !index.contains_key(&id) {
            remove_owned(&archive)?;
        }
    }
    Ok(index)
}

fn open_file(path: &Path, create: bool) -> io::Result<File> {
    // 在受保护的 Agent 状态子目录内工作；创建/恢复时丝毫不跟随最终路径链接。
    let mut options = OpenOptions::new();
    options.read(true).write(create).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    check_regular(&file)?;
    Ok(file)
}

fn check_regular(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("包暂存路径不是普通文件"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(io::Error::other(
                "包暂存文件不属于当前用户、权限过宽或是硬链接",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || info.nNumberOfLinks != 1 {
            return Err(io::Error::other("包暂存文件是重解析点或硬链接"));
        }
        // 目录的受保护 DACL 由 privacy::open 校验；新文件继承此 DACL。
    }
    Ok(())
}

fn remove_owned(path: &Path) -> io::Result<()> {
    match open_file(path, false) {
        Ok(file) => {
            drop(file);
            fs::remove_file(path)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
#[cfg(not(unix))]
fn sync_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gsm_node_api::TransferBytes;
    use tonic::Code;

    fn setup() -> Result<(tempfile::TempDir, PathBuf, Uploads)> {
        let base = tempfile::tempdir()?;
        let state = base.path().join("state");
        let uploads = Uploads::open(&state)?;
        Ok((base, state, uploads))
    }

    fn request(id: &str, size: u64, sha256: Option<String>) -> proto::BeginPackageUploadRequest {
        proto::BeginPackageUploadRequest {
            request_id: id.into(),
            size,
            archive_sha256: sha256,
        }
    }

    fn status(uploads: &Uploads, id: &str) -> proto::TransferStatus {
        uploads
            .status(proto::TransferQuery {
                transfer_id: id.into(),
            })
            .unwrap()
            .transfer
            .unwrap()
    }

    #[tokio::test]
    async fn expiration_cannot_remove_an_in_use_archive_or_a_durable_handoff() -> Result<()> {
        use gsm_release_package::maintenance::{REQUEST_DIRECTORY, REQUEST_FILE, UpdateRequest};
        let (_base, state, uploads) = setup()?;
        let grant = uploads.begin(request("keep-sealed", 3, None))?;
        uploads
            .receive(
                grant.id.clone(),
                grant.ticket,
                Some(3),
                TransferBody::from("pkg"),
            )
            .await?;
        let used = uploads.ready(&grant.id)?;
        let record_path = receipt_path(&uploads.shared.root, &grant.id);
        {
            let mut index = uploads.shared.index();
            let Phase::Complete(receipt) = &mut index.get_mut(&grant.id).unwrap().state else {
                unreachable!()
            };
            receipt.finished_at = unix_secs() - KEEP.as_secs() as i64 - 1;
            fs::write(&record_path, serde_json::to_vec(receipt)?)?;
        }
        assert_eq!(
            status(&uploads, &grant.id).state(),
            proto::TransferState::Complete
        );
        let pending = crate::privacy::open(&state.join(REQUEST_DIRECTORY))?.join(REQUEST_FILE);
        fs::write(
            &pending,
            serde_json::to_vec(&UpdateRequest {
                task_id: Uuid::new_v4().to_string(),
                upload_id: grant.id.clone(),
                archive_sha256: used.sha256.clone(),
                component_ids: vec!["gsm-agent".into()],
                expected_agent_sha256: "bb".repeat(32),
                expected_boot_id: Uuid::new_v4().to_string(),
                file_bundle: None,
            })?,
        )?;
        drop(used);
        drop(uploads);
        let reopened = Uploads::open(&state)?;
        assert_eq!(
            status(&reopened, &grant.id).state(),
            proto::TransferState::Complete
        );
        fs::remove_file(pending)?;
        assert!(reopened.ready(&grant.id).is_err());
        assert!(!record_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn one_ticket_commits_exact_content_and_reopens_without_ticket() -> Result<()> {
        let (_base, state, uploads) = setup()?;
        let data = b"actual package bytes; signature checked separately";
        let actual = hex::encode(Sha256::digest(data));
        let request = request(
            "same-request",
            data.len() as u64,
            Some(actual.to_uppercase()),
        );
        let grant = uploads.begin(request.clone())?;
        let repeat = uploads.begin(request.clone())?;
        assert_eq!(
            (repeat.id, repeat.ticket),
            (grant.id.clone(), grant.ticket.clone())
        );
        assert!(
            matches!(uploads.begin(self::request("same-request", 1, None)), Err(error) if error.code() == Code::AlreadyExists)
        );
        assert!(Uploads::open(&state).is_err());
        assert!(uploads.ready(&grant.id).is_err());
        assert_eq!(
            uploads
                .receive(
                    grant.id.clone(),
                    "0".repeat(32),
                    None,
                    TransferBody::empty()
                )
                .await
                .unwrap_err()
                .code(),
            Code::NotFound
        );
        let chunks = [
            Ok::<_, io::Error>(TransferBytes::from_static(&data[..8])),
            Ok(TransferBytes::from_static(&data[8..])),
        ];
        uploads
            .receive(
                grant.id.clone(),
                grant.ticket.clone(),
                None,
                TransferBody::from_stream(tokio_stream::iter(chunks)),
            )
            .await?;
        assert!(
            uploads
                .receive(
                    grant.id.clone(),
                    grant.ticket,
                    None,
                    TransferBody::from(&data[..])
                )
                .await
                .is_err()
        );
        assert_eq!(
            status(&uploads, &grant.id).state(),
            proto::TransferState::Complete
        );
        drop(uploads);
        let reopened = Uploads::open(&state)?;
        let ready = reopened.ready(&grant.id)?;
        assert_eq!((ready.sha256, ready.size), (actual, data.len() as u64));
        assert_eq!(fs::read(ready.path)?, data);
        assert!(
            matches!(reopened.begin(request), Err(error) if error.code() == Code::AlreadyExists)
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_or_expired_uploads_never_become_candidates() -> Result<()> {
        let (_base, state, uploads) = setup()?;
        for (name, size, length, sha, data) in [
            ("short", 3, None, None, "xy"),
            ("long", 1, None, None, "xy"),
            ("header", 2, Some(1), None, "xy"),
            ("sha", 2, Some(2), Some("0".repeat(64)), "xy"),
        ] {
            let grant = uploads.begin(request(name, size, sha))?;
            assert_eq!(
                uploads
                    .receive(
                        grant.id.clone(),
                        grant.ticket,
                        length,
                        TransferBody::from(data)
                    )
                    .await
                    .unwrap_err()
                    .code(),
                Code::InvalidArgument
            );
            assert_eq!(
                status(&uploads, &grant.id).state(),
                proto::TransferState::Failed
            );
            assert!(uploads.ready(&grant.id).is_err());
        }
        let timeout_grant = uploads.begin(request("timeout", 1, None))?;
        if let Phase::Offered { deadline, .. } = &mut uploads
            .shared
            .index()
            .get_mut(&timeout_grant.id)
            .unwrap()
            .state
        {
            *deadline = Instant::now();
        }
        assert_eq!(
            status(&uploads, &timeout_grant.id).state(),
            proto::TransferState::Expired
        );
        assert!(
            uploads
                .receive(
                    timeout_grant.id,
                    timeout_grant.ticket,
                    None,
                    TransferBody::from("x")
                )
                .await
                .is_err()
        );
        let corrupt = "a".repeat(32);
        let orphan = archive_path(&uploads.shared.root, &corrupt);
        open_file(&orphan, true)?.write_all(b"created before record was committed")?;
        drop(uploads);
        let reopened = Uploads::open(&state)?;
        assert!(!orphan.exists());
        assert!(reopened.ready(&corrupt).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_releases_receive_slot_and_never_reuses_ticket() -> Result<()> {
        let (_base, _state, uploads) = setup()?;
        let grant = uploads.begin(request("cancel", 2, None))?;
        let first = tokio_stream::once(Ok::<_, io::Error>(TransferBytes::from_static(b"x")));
        let stream = first.chain(tokio_stream::pending());
        let mut receiving = Box::pin(uploads.receive(
            grant.id.clone(),
            grant.ticket.clone(),
            None,
            TransferBody::from_stream(stream),
        ));
        tokio::select! {
            result = &mut receiving => panic!("未收齐正文却结束: {result:?}"),
            _ = async {
                while status(&uploads, &grant.id).bytes_transferred != 1 { tokio::task::yield_now().await; }
            } => {}
        }
        drop(receiving);
        assert_eq!(
            status(&uploads, &grant.id).state(),
            proto::TransferState::Failed
        );
        assert!(uploads.ready(&grant.id).is_err());
        assert!(
            uploads
                .receive(grant.id, grant.ticket, None, TransferBody::from("xy"))
                .await
                .is_err()
        );
        let retry = uploads.begin(request("new-explicit-request", 2, None))?;
        uploads
            .receive(
                retry.id.clone(),
                retry.ticket,
                Some(2),
                TransferBody::from("xy"),
            )
            .await?;
        assert_eq!(
            uploads.ready(&retry.id)?.sha256,
            hex::encode(Sha256::digest(b"xy"))
        );
        Ok(())
    }

    #[test]
    fn caps_request_identity_space_and_concurrency() -> Result<()> {
        let (_base, _state, uploads) = setup()?;
        for (name, size) in [
            ("", 1),
            ("../xyz", 1),
            ("zero-size", 0),
            ("big", MAX_ARCHIVE_BYTES + 1),
        ] {
            assert!(
                matches!(uploads.begin(request(name, size, None)), Err(error) if error.code() == Code::InvalidArgument)
            );
        }
        let mut claims = Vec::new();
        for n in 0..MAX_PENDING {
            let grant = uploads.begin(request(&format!("offered-{n}"), 1, None))?;
            if n < MAX_RECEIVERS {
                claims.push(uploads.claim(grant.id, grant.ticket)?.0);
            } else {
                assert!(
                    matches!(uploads.claim(grant.id, grant.ticket), Err(error) if error.code() == Code::ResourceExhausted)
                );
            }
        }
        assert!(
            matches!(uploads.begin(request("overflow", 1, None)), Err(error) if error.code() == Code::ResourceExhausted)
        );
        drop(claims);
        assert!(uploads.begin(request("fresh", 1, None)).is_ok());
        Ok(())
    }

    #[test]
    fn hard_link_cannot_be_recovered_as_a_transfer_archive() -> Result<()> {
        let (_base, state, uploads) = setup()?;
        let original = uploads.shared.root.join("not-owned-by-transfer");
        open_file(&original, true)?.write_all(b"untouched")?;
        let fake = archive_path(&uploads.shared.root, &"c".repeat(32));
        fs::hard_link(&original, &fake)?;
        assert!(open_file(&fake, false).is_err());
        assert!(remove_owned(&fake).is_err());
        drop(uploads);
        assert!(Uploads::open(&state).is_err());
        assert_eq!(fs::read(original)?, b"untouched");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_tampered_archive_links_or_unprotected_permissions() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_base, state, uploads) = setup()?;
        let root = &uploads.shared.root;
        let original = root.join("not-owned-by-transfer");
        open_file(&original, true)?.write_all(b"untouched")?;
        let fake = archive_path(root, &"a".repeat(32));
        symlink(&original, &fake)?;
        assert!(open_file(&fake, false).is_err());
        assert!(remove_owned(&fake).is_err());
        fs::remove_file(&fake)?;
        fs::set_permissions(&original, fs::Permissions::from_mode(0o644))?;
        assert!(open_file(&original, false).is_err());
        assert_eq!(fs::read(&original)?, b"untouched");
        drop(uploads);
        fs::set_permissions(
            state.join("package-uploads"),
            fs::Permissions::from_mode(0o755),
        )?;
        assert!(Uploads::open(&state).is_err());
        Ok(())
    }
}
