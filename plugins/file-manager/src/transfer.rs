use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use gsm_file_access::{Access, DirectoryBinding, EntryKind, WriteMode};
use gsm_plugin_file_manager::{clone::remote, instance, management::Manager};
use gsm_plugin_sdk::{CallCode, CallError, Object};
use gsm_plugin_sdk::{
    StreamCode, StreamError, StreamMethod, StreamOutput, StreamPeer, file_transfer as wire,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::{
    sync::mpsc,
    task::spawn_blocking,
    time::{self, Instant},
};
use uuid::Uuid;

const TICKET_TTL: Duration = Duration::from_secs(90);
const HISTORY_TTL: Duration = Duration::from_secs(600);
const MAX_RECORDS: usize = 1024;
const AUTH_INTERVAL: Duration = Duration::from_secs(1);
const SCOPED_LEASE: Duration = Duration::from_secs(20);
const UPLOAD_IDLE: Duration = Duration::from_secs(60);

pub struct Transfers {
    access: Access,
    manager: Arc<Manager>,
    tickets: Mutex<HashMap<String, Arc<Ticket>>>,
}

struct Ticket {
    max_bytes: Option<u64>,
    secret: [u8; 32],
    path: String,
    generation: String,
    direction: wire::Direction,
    overwrite: bool,
    limit: Option<NonZeroU64>,
    expires: Instant,
    scope: Option<DirectoryBinding>,
    revision: Option<String>,
    deadline: Option<Instant>,
    identity: Option<String>,
    state: Mutex<Lifecycle>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScopedPath {
    max_bytes: Option<u64>,
    scope: DirectoryBinding,
    path: String,
    expires_at: Option<i64>,
    revision: Option<String>,
}

struct Lifecycle {
    snapshot: wire::Snapshot,
    last: Instant,
    lease: Option<Instant>,
    revoked: bool,
    publishing: bool,
}

struct Active {
    ticket: Arc<Ticket>,
    committing: bool,
    finished: bool,
}

impl Transfers {
    pub fn new(manager: Arc<Manager>) -> Self {
        Self {
            access: manager.access().clone(),
            manager,
            tickets: Mutex::new(HashMap::new()),
        }
    }

    pub async fn handle(
        &self,
        method: StreamMethod,
        payload: Vec<u8>,
        peer: StreamPeer,
    ) -> Result<(), StreamError> {
        if method != StreamMethod::FileTransfer {
            return Err(error(StreamCode::InvalidArgument, "不支持此文件流方法"));
        }
        let request = serde_json::from_slice::<wire::Request>(&payload)
            .map_err(|_| error(StreamCode::InvalidArgument, "文件传输控制帧无效"))?;
        let (incoming, mut output) = peer.split();
        match request {
            wire::Request::Create {
                direction,
                path,
                overwrite,
                max_bytes_per_second,
            } => {
                if path.is_empty()
                    || path.len() > 16 * 1024
                    || path.contains('\0')
                    || (direction == wire::Direction::Upload && max_bytes_per_second.is_some())
                    || (direction == wire::Direction::Download && overwrite)
                {
                    return Err(error(
                        StreamCode::InvalidArgument,
                        "传输路径、速率或覆盖选项无效",
                    ));
                }
                if remote::is_transfer(&path) {
                    if direction != wire::Direction::Download {
                        return Err(error(StreamCode::InvalidArgument, "克隆票据只能下载"));
                    }
                    let manager = self.manager.clone();
                    let key = path.clone();
                    let (generation, size) =
                        blocking(move || remote::inspect(&manager, &key)).await?;
                    let grant = self.issue(
                        path,
                        generation,
                        direction,
                        false,
                        max_bytes_per_second,
                        Some(size),
                        None,
                        None,
                    )?;
                    return send(&mut output, &grant).await;
                }
                let scoped = decode_path(&path)?;
                let revision = scoped.as_ref().and_then(|spec| spec.revision.clone());
                let backup = scoped
                    .as_ref()
                    .is_some_and(|spec| is_backup_zip(&spec.path));
                let max_bytes = scoped.as_ref().and_then(|spec| spec.max_bytes);
                if (scoped.is_some() && overwrite)
                    || (direction == wire::Direction::Download && revision.is_some() != backup)
                    || (backup && (direction != wire::Direction::Download || max_bytes.is_none()))
                {
                    return Err(error(
                        StreamCode::InvalidArgument,
                        "禁止无条件覆盖；仅实例上传和受管备份下载接受对象版本，备份下载须指定版本与字节上限",
                    ));
                }
                let path = scoped.as_ref().map_or(path, |spec| spec.path.clone());
                let access = self.access.clone();
                let checked = path.clone();
                let scope = scoped.as_ref().map(|spec| spec.scope.clone());
                let (generation, total_size, identity) = blocking(move || {
                    let (access, generation) = match &scope {
                        Some(scope) => (instance::open(&access, scope)?, scope.generation.clone()),
                        None => {
                            let generation = access.generation()?;
                            (access, generation)
                        }
                    };
                    if scope.is_some() && !backup {
                        instance::ordinary_path(&checked)?;
                    }
                    if direction == wire::Direction::Download {
                        let entry = access.stat(&checked, &generation)?;
                        if backup {
                            verify_download(&entry, revision.as_deref(), max_bytes)?;
                        }
                        if entry.kind != EntryKind::File {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "下载目标必须是普通文件",
                            ));
                        }
                        Ok((generation, Some(entry.size), scope.map(|_| entry.identity)))
                    } else {
                        if scope.is_some() {
                            check_upload(&access, &generation, &checked, revision.as_deref())?;
                        }
                        Ok((generation, None, None))
                    }
                })
                .await?;
                let grant = self.issue(
                    path,
                    generation,
                    direction,
                    overwrite,
                    max_bytes_per_second,
                    total_size,
                    scoped,
                    identity,
                )?;
                send(&mut output, &grant).await
            }
            wire::Request::Status { id } => {
                let ticket = self.find(&id)?;
                let state = ticket.snapshot();
                send(&mut output, &state).await
            }
            wire::Request::Begin {
                id,
                ticket: secret,
                direction,
                content_length,
            } => {
                let ticket = self.find(&id)?;
                let mut active = ticket.claim(&secret, direction)?;
                let result = match direction {
                    wire::Direction::Upload => {
                        self.upload(&mut active, content_length, incoming, &mut output)
                            .await
                    }
                    wire::Direction::Download if content_length.is_none() => {
                        self.download(&mut active, &mut output).await
                    }
                    wire::Direction::Download => {
                        Err(error(StreamCode::InvalidArgument, "下载不可携带上传长度"))
                    }
                };
                if let Err(error) = &result {
                    active.fail(&error.message);
                }
                result
            }
        }
    }

    pub fn control(&self, action: &str, input: &Object) -> Result<Object, CallError> {
        let id = input
            .get("transferId")
            .and_then(serde_json::Value::as_str)
            .filter(|id| wire::valid_key(id) && input.len() == 1)
            .ok_or_else(|| CallError::invalid("传输控制需要有效的 transferId"))?;
        let ticket = match self.find(id) {
            Ok(ticket) => ticket,
            Err(_) if action == instance::REVOKE => return Ok(Object::new()),
            Err(_) => {
                return Err(CallError {
                    code: CallCode::NotFound,
                    message: "实例传输票据不存在或已失效".into(),
                });
            }
        };
        if ticket.scope.is_none() {
            return Err(CallError::invalid("不能控制非实例传输票据"));
        }
        let now = Instant::now();
        let mut state = ticket.state.lock().unwrap();
        ticket.expire(&mut state, now);
        if action == instance::REVOKE {
            if matches!(
                state.snapshot.state,
                wire::State::Ready | wire::State::InProgress
            ) && !state.publishing
            {
                state.revoked = true;
                state.snapshot.state = wire::State::Failed;
                state.snapshot.error = "实例传输已撤销".into();
                state.last = now;
            }
        } else {
            if !matches!(
                state.snapshot.state,
                wire::State::Ready | wire::State::InProgress
            ) {
                return Err(CallError {
                    code: CallCode::NotFound,
                    message: "实例传输已结束或租期已过，不可续租".into(),
                });
            }
            state.lease = Some(ticket.clamp(now + SCOPED_LEASE));
        }
        Ok(Object::new())
    }

    #[allow(clippy::too_many_arguments)]
    fn issue(
        &self,
        path: String,
        generation: String,
        direction: wire::Direction,
        overwrite: bool,
        limit: Option<NonZeroU64>,
        total_size: Option<u64>,
        scoped: Option<ScopedPath>,
        identity: Option<String>,
    ) -> Result<wire::Grant, StreamError> {
        let now = Instant::now();
        let wall_now = SystemTime::now();
        let business = scoped
            .as_ref()
            .and_then(|spec| spec.expires_at)
            .map(|end| deadline(now, wall_now, end))
            .transpose()?;
        let expires = business.map_or(now + TICKET_TTL, |end| (now + TICKET_TTL).min(end));
        let lease = scoped
            .as_ref()
            .map(|_| business.map_or(now + SCOPED_LEASE, |end| (now + SCOPED_LEASE).min(end)));
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, value| {
            let mut state = value.state.lock().unwrap();
            value.expire(&mut state, now);
            matches!(
                state.snapshot.state,
                wire::State::InProgress | wire::State::Ready
            ) || now.duration_since(state.last) < HISTORY_TTL
        });
        if tickets.len() >= MAX_RECORDS {
            // 已结束的回执可被淘汰；不能挤掉在途任务或尚未兑换的票据。
            let oldest = tickets
                .iter()
                .filter_map(|(key, ticket)| {
                    let state = ticket.state.lock().unwrap();
                    (!matches!(
                        state.snapshot.state,
                        wire::State::InProgress | wire::State::Ready
                    ))
                    .then_some((key.clone(), state.last))
                })
                .min_by_key(|(_, last)| *last);
            if let Some((key, _)) = oldest {
                tickets.remove(&key);
            } else {
                return Err(error(
                    StreamCode::ResourceExhausted,
                    "未领取或正在传输的票据过多",
                ));
            }
        }
        let id = Uuid::new_v4().simple().to_string();
        let secret = Uuid::new_v4().simple().to_string();
        let expires_at_unix_seconds = (wall_now + expires.duration_since(now))
            .duration_since(UNIX_EPOCH)
            .map_err(|_| error(StreamCode::Internal, "系统时间无效"))?
            .as_secs() as i64;
        let ticket = Arc::new(Ticket {
            secret: Sha256::digest(secret.as_bytes()).into(),
            path,
            generation,
            direction,
            overwrite,
            limit,
            expires,
            revision: scoped.as_ref().and_then(|spec| spec.revision.clone()),
            max_bytes: scoped
                .as_ref()
                .and_then(|spec| upload_limit(&spec.path, spec.max_bytes)),
            scope: scoped.map(|spec| spec.scope),
            deadline: business,
            identity,
            state: Mutex::new(Lifecycle {
                snapshot: wire::Snapshot {
                    state: wire::State::Ready,
                    bytes_transferred: 0,
                    total_size,
                    error: String::new(),
                },
                last: now,
                lease,
                revoked: false,
                publishing: false,
            }),
        });
        if let Some(scope) = &ticket.scope {
            let weak = Arc::downgrade(&ticket);
            gsm_plugin_file_manager::track_save_transfer(scope, &ticket.path, move || {
                weak.upgrade().is_some_and(|t| {
                    matches!(
                        t.snapshot().state,
                        wire::State::Ready | wire::State::InProgress
                    )
                })
            })
            .map_err(|_| error(StreamCode::Unavailable, "存档正在发布或清理"))?;
        }
        tickets.insert(id.clone(), ticket);
        Ok(wire::Grant {
            id,
            ticket: secret,
            expires_at_unix_seconds,
        })
    }

    fn find(&self, id: &str) -> Result<Arc<Ticket>, StreamError> {
        if !wire::valid_key(id) {
            return Err(absent());
        }
        self.tickets
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(absent)
    }

    async fn download(
        &self,
        active: &mut Active,
        output: &mut StreamOutput,
    ) -> Result<(), StreamError> {
        let access = self.access.clone();
        let ticket = active.ticket.clone();
        let manager = self.manager.clone();
        let read = blocking(move || {
            if ticket.scope.is_none() && remote::is_transfer(&ticket.path) {
                return remote::take(&manager, &ticket.path, &ticket.generation);
            }
            let access = ticket.access(&access)?;
            let read = access.open_read(&ticket.path, &ticket.generation)?;
            verify_download(
                read.metadata(),
                ticket.revision.as_deref(),
                ticket.max_bytes,
            )?;
            if ticket
                .identity
                .as_ref()
                .is_some_and(|id| id != &read.metadata().identity)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "下载目标已更换，请重新申请",
                ));
            }
            Ok((
                read.metadata().size,
                read.metadata().name.clone(),
                Box::new(read) as Box<dyn Read + Send>,
            ))
        })
        .await?;
        active.ticket.live()?;
        let (size, name, mut read) = read;
        active.total(Some(size));
        send(
            output,
            &wire::Opened {
                size: Some(size),
                name: Some(name),
            },
        )
        .await?;
        let mut count = 0;
        let mut expires = Instant::now() + AUTH_INTERVAL;
        let mut pacer = Pacer::new(active.ticket.limit);
        while count < size {
            active.ticket.live()?;
            let amount = (size - count).min(pacer.chunk() as u64) as usize;
            let (next, data) = blocking(move || {
                let mut data = vec![0u8; amount];
                read.read_exact(&mut data)?;
                Ok((read, data))
            })
            .await?;
            read = next;
            let deadline = pacer.deadline(amount);
            while expires <= deadline || expires <= Instant::now() {
                time::sleep_until(expires).await;
                self.check_authorization(&active.ticket).await?;
                expires = Instant::now() + AUTH_INTERVAL;
            }
            time::sleep_until(deadline).await;
            self.send_checked(&active.ticket, output, data, &mut expires)
                .await?;
            count += amount as u64;
            active.progress(count);
        }
        self.check_authorization(&active.ticket).await?;
        active.complete();
        Ok(())
    }

    async fn send_checked(
        &self,
        ticket: &Ticket,
        output: &mut StreamOutput,
        data: Vec<u8>,
        expires: &mut Instant,
    ) -> Result<(), StreamError> {
        ticket.live()?;
        let sending = output.send(data);
        tokio::pin!(sending);
        loop {
            tokio::select! {
                biased;
                _ = time::sleep_until(*expires) => {
                    self.check_authorization(ticket).await?;
                    *expires = Instant::now() + AUTH_INTERVAL;
                }
                result = &mut sending => return result,
            }
        }
    }

    async fn check_authorization(&self, ticket: &Ticket) -> Result<(), StreamError> {
        ticket.live()?;
        let access = self.access.clone();
        let scope = ticket.scope.clone();
        let backup = (ticket.direction == wire::Direction::Download && ticket.revision.is_some())
            .then(|| {
                (
                    ticket.path.clone(),
                    ticket.revision.clone(),
                    ticket.max_bytes,
                )
            });
        let actual = blocking(move || {
            if let Some(scope) = &scope {
                let bound = instance::open(&access, scope)?;
                if let Some((path, revision, max)) = backup {
                    verify_download(
                        &bound.stat(&path, &scope.generation)?,
                        revision.as_deref(),
                        max,
                    )?;
                }
                Ok(scope.generation.clone())
            } else {
                access.generation()
            }
        })
        .await?;
        ticket.live()?;
        if actual != ticket.generation {
            return Err(error(StreamCode::Unavailable, "文件管理授权已换代或撤销"));
        }
        Ok(())
    }

    async fn upload(
        &self,
        active: &mut Active,
        length: Option<u64>,
        mut incoming: mpsc::Receiver<Vec<u8>>,
        output: &mut StreamOutput,
    ) -> Result<(), StreamError> {
        let access = self.access.clone();
        let ticket = active.ticket.clone();
        if let Some(n) = length {
            ticket.check_size(n)?;
        }
        let mut target = blocking(move || {
            ticket
                .access(&access)?
                .begin_write(
                    &ticket.path,
                    &ticket.generation,
                    if let Some(revision) = &ticket.revision {
                        WriteMode::IfRevision(revision.clone())
                    } else if ticket.overwrite {
                        WriteMode::Replace
                    } else {
                        WriteMode::CreateNew
                    },
                )
                .map_err(|e| ticket.upload_error(e))
        })
        .await?;
        active.ticket.live()?;
        active.total(length);
        send(
            output,
            &wire::Opened {
                size: length,
                name: None,
            },
        )
        .await?;
        let mut count = 0u64;
        loop {
            let receiving = time::timeout(UPLOAD_IDLE, incoming.recv());
            tokio::pin!(receiving);
            let payload = loop {
                tokio::select! {
                    biased;
                    result = &mut receiving => break result,
                    _ = time::sleep(AUTH_INTERVAL), if active.ticket.scope.is_some() => {
                        self.check_authorization(&active.ticket).await?;
                    }
                }
            }
            .map_err(|_| error(StreamCode::Unavailable, "上传正文长时间没有进度"))?
            .ok_or_else(|| error(StreamCode::Unavailable, "上传正文已中断"))?;
            active.ticket.live()?;
            if payload.is_empty() {
                break;
            }
            count = count
                .checked_add(payload.len() as u64)
                .ok_or_else(|| error(StreamCode::ResourceExhausted, "上传正文大小溢出"))?;
            active.ticket.check_size(count)?;
            if length.is_some_and(|expected| count > expected) {
                return Err(error(StreamCode::InvalidArgument, "上传正文超过声明长度"));
            }
            target = blocking(move || {
                target.write_all(&payload)?;
                Ok(target)
            })
            .await?;
            active.progress(count);
            output.send(wire::WRITE_ACK.to_vec()).await?;
        }
        if length.is_some_and(|expected| count != expected) {
            return Err(error(StreamCode::InvalidArgument, "上传正文未达到声明长度"));
        }
        active.committing = true;
        let ticket = active.ticket.clone();
        let access = self.access.clone();
        let committed = spawn_blocking(move || {
            if ticket.scope.is_some() {
                ticket.access(&access)?;
                target
                    .commit_before(ticket.begin_publish()?)
                    .map_err(|e| ticket.upload_error(e))
            } else {
                target.commit()
            }
        })
        .await;
        match committed {
            Ok(Ok(_)) => active.complete(),
            Ok(Err(err)) => {
                // 执行器明确拒绝与在提交阶段失去回执不同。
                active.committing = err.kind() == io::ErrorKind::ConnectionAborted;
                return Err(io_stream(err));
            }
            Err(_) => {
                return Err(error(
                    StreamCode::Unavailable,
                    "上传发布回执未知，请核对实际目标",
                ));
            }
        }
        output.send(wire::PUBLISHED.to_vec()).await
    }
}

fn is_backup_zip(path: &str) -> bool {
    let mut parts = path.split('/');
    let canonical = |id: &str| Uuid::parse_str(id).is_ok_and(|v| v.to_string() == id);
    parts.next() == Some(".gsm-game-backups")
        && parts.next().is_some_and(canonical)
        && parts.next() == Some("items")
        && parts.next().is_some_and(canonical)
        && parts.next() == Some("backup.zip")
        && parts.next().is_none()
}

fn verify_download(
    entry: &gsm_file_access::Entry,
    revision: Option<&str>,
    max: Option<u64>,
) -> io::Result<()> {
    if let Some(expected) = revision
        && (entry.revision != expected || max.is_none_or(|n| entry.size > n.min(8 << 30)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "备份版本已改变或超过票据字节上限，请重新核对后申请下载",
        ));
    }
    Ok(())
}

fn upload_limit(path: &str, limit: Option<u64>) -> Option<u64> {
    const MAX: u64 = 8 << 30;
    if path.to_ascii_lowercase().starts_with(".gsm-mc-saves/txn/") {
        Some(limit.unwrap_or(MAX).min(MAX))
    } else {
        limit
    }
}
impl Ticket {
    fn upload_error(&self, cause: io::Error) -> io::Error {
        if self.scope.is_some() {
            upload_error(self.revision.as_deref(), cause)
        } else {
            cause
        }
    }
    fn check_size(&self, n: u64) -> Result<(), StreamError> {
        if self.max_bytes.is_some_and(|max| n > max) {
            return Err(error(
                StreamCode::ResourceExhausted,
                "上传正文超过票据字节上限",
            ));
        }
        Ok(())
    }
    fn clamp(&self, time: Instant) -> Instant {
        self.deadline.map_or(time, |deadline| time.min(deadline))
    }
    fn access(&self, access: &Access) -> io::Result<Access> {
        match &self.scope {
            Some(scope) => instance::open(access, scope),
            None => Ok(access.clone()),
        }
    }
    fn expire(&self, state: &mut Lifecycle, now: Instant) {
        if !state.publishing
            && ((state.snapshot.state == wire::State::Ready && now >= self.expires)
                || (matches!(
                    state.snapshot.state,
                    wire::State::Ready | wire::State::InProgress
                ) && state.lease.is_some_and(|lease| now >= lease)))
        {
            state.snapshot.state = wire::State::Expired;
            state.last = now;
        }
    }
    fn live(&self) -> Result<(), StreamError> {
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state, Instant::now());
        if state.revoked || state.snapshot.state != wire::State::InProgress {
            return Err(error(StreamCode::NotFound, "实例传输已撤销或租期已过"));
        }
        Ok(())
    }
    fn begin_publish(&self) -> io::Result<u64> {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        self.expire(&mut state, now);
        if state.revoked || state.snapshot.state != wire::State::InProgress {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "实例传输已撤销或租期已过，未发布",
            ));
        }
        let until = state
            .lease
            .ok_or_else(|| io::Error::other("缺少实例传输租期"))?;
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| io::Error::other("系统时间无效"))?;
        let cutoff = u64::try_from((wall + until.duration_since(now)).as_millis())
            .map_err(|_| io::Error::other("租期时间溢出"))?;
        state.publishing = true;
        Ok(cutoff)
    }

    fn snapshot(&self) -> wire::Snapshot {
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state, Instant::now());
        state.snapshot.clone()
    }

    fn claim(
        self: &Arc<Self>,
        presented: &str,
        direction: wire::Direction,
    ) -> Result<Active, StreamError> {
        if !wire::valid_key(presented)
            || direction != self.direction
            || !bool::from(
                self.secret
                    .ct_eq(&Sha256::digest(presented.as_bytes()).as_ref()),
            )
        {
            return Err(absent());
        }
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state, Instant::now());
        if state.snapshot.state != wire::State::Ready {
            return Err(absent());
        }
        state.snapshot.state = wire::State::InProgress;
        Ok(Active {
            ticket: self.clone(),
            committing: false,
            finished: false,
        })
    }
}

impl Active {
    fn total(&self, size: Option<u64>) {
        self.ticket.state.lock().unwrap().snapshot.total_size = size;
    }
    fn progress(&self, count: u64) {
        self.ticket.state.lock().unwrap().snapshot.bytes_transferred = count;
    }
    fn complete(&mut self) {
        self.finish(wire::State::Complete, "");
    }
    fn fail(&mut self, cause: &str) {
        if self.committing {
            self.finish(
                wire::State::OutcomeUnknown,
                "上传发布结果未知；请核对实际目标，不要重放",
            );
        } else {
            self.finish(wire::State::Failed, cause);
        }
    }
    fn finish(&mut self, state: wire::State, detail: &str) {
        if self.finished {
            return;
        }
        let mut current = self.ticket.state.lock().unwrap();
        if current.snapshot.state == wire::State::InProgress {
            current.snapshot.state = state;
            current.snapshot.error = detail.to_owned();
            current.last = Instant::now();
        }
        current.publishing = false;
        self.finished = true;
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        self.fail("浏览器已断开或提供方已撤销此流");
    }
}

fn upload_error(revision: Option<&str>, cause: io::Error) -> io::Error {
    use io::ErrorKind::*;
    match (revision, cause.kind()) {
        (Some(_), NotFound | NotADirectory | AlreadyExists | InvalidData) => {
            io::Error::new(InvalidData, "上传目标已变化，请重新预检")
        }
        (None, AlreadyExists) => io::Error::new(AlreadyExists, "上传目标已存在，请重新预检"),
        _ => cause,
    }
}

fn check_upload(
    access: &Access,
    generation: &str,
    path: &str,
    revision: Option<&str>,
) -> io::Result<()> {
    // 签票只做预检。直传与面板代理共用的 commit_before 在真正发布前再次串行核对。
    access.check_publication()?;
    if revision.is_some() && !access.instance_batch_available(generation)? {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "请先一起更新文件插件与执行器，再重新预检上传",
        ));
    }
    match (revision, access.stat(path, generation)) {
        (None, Err(e)) if e.kind() == io::ErrorKind::NotFound => (),
        (Some(expected), Ok(item)) if item.kind == EntryKind::File && item.revision == expected => {
        }
        (_, Ok(_)) => return Err(upload_error(revision, io::ErrorKind::AlreadyExists.into())),
        (_, Err(e)) => return Err(upload_error(revision, e)),
    }
    let parent = path.rsplit_once('/').map_or("", |(prefix, _)| prefix);
    if access.stat(parent, generation)?.kind != EntryKind::Directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "上传父路径不是目录",
        ));
    }
    Ok(())
}

fn decode_path(path: &str) -> Result<Option<ScopedPath>, StreamError> {
    let Some(encoded) = path.strip_prefix(instance::TRANSFER_PREFIX) else {
        return Ok(None);
    };
    let invalid = || error(StreamCode::InvalidArgument, "实例传输参数无效");
    let raw = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
    let spec: ScopedPath = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    if spec
        .revision
        .as_ref()
        .is_some_and(|v| v.is_empty() || v.len() > 256)
    {
        return Err(invalid());
    }
    instance::relative_path(&spec.path, false).map_err(io_stream)?;
    Ok(Some(spec))
}

fn deadline(now: Instant, wall: SystemTime, end: i64) -> Result<Instant, StreamError> {
    u64::try_from(end)
        .ok()
        .and_then(|end| UNIX_EPOCH.checked_add(Duration::from_secs(end)))
        .and_then(|end| end.duration_since(wall).ok())
        .filter(|duration| !duration.is_zero())
        .and_then(|duration| now.checked_add(duration))
        .ok_or_else(|| error(StreamCode::InvalidArgument, "实例传输的业务期限已过或无效"))
}

struct Pacer {
    rate: Option<NonZeroU64>,
    next: Instant,
}
impl Pacer {
    fn new(rate: Option<NonZeroU64>) -> Self {
        Self {
            rate,
            next: Instant::now(),
        }
    }
    fn chunk(&self) -> usize {
        self.rate.map_or(wire::CHUNK_BYTES, |rate| {
            (rate.get() / 20).clamp(1, wire::CHUNK_BYTES as u64) as usize
        })
    }
    fn deadline(&mut self, bytes: usize) -> Instant {
        let now = Instant::now();
        let Some(rate) = self.rate else {
            return now;
        };
        let nanos = (bytes as u128 * 1_000_000_000).div_ceil(rate.get() as u128) as u64;
        self.next = self.next.max(now) + Duration::from_nanos(nanos);
        self.next
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, StreamError> {
    spawn_blocking(operation)
        .await
        .map_err(|_| error(StreamCode::Unavailable, "文件执行过程提前退出"))?
        .map_err(io_stream)
}

async fn send(output: &mut StreamOutput, value: &impl Serialize) -> Result<(), StreamError> {
    output
        .send(
            serde_json::to_vec(value)
                .map_err(|_| error(StreamCode::Internal, "文件传输回执不可编码"))?,
        )
        .await
}

fn io_stream(err: io::Error) -> StreamError {
    let code = match err.kind() {
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData | io::ErrorKind::AlreadyExists => {
            StreamCode::InvalidArgument
        }
        io::ErrorKind::NotFound => StreamCode::NotFound,
        io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::TimedOut => StreamCode::Unavailable,
        io::ErrorKind::StorageFull | io::ErrorKind::OutOfMemory | io::ErrorKind::QuotaExceeded => {
            StreamCode::ResourceExhausted
        }
        _ => StreamCode::Internal,
    };
    error(code, err.to_string())
}

fn error(code: StreamCode, message: impl Into<String>) -> StreamError {
    StreamError {
        code,
        message: message.into(),
    }
}
fn absent() -> StreamError {
    error(
        StreamCode::NotFound,
        "文件票据不存在、已使用、过期或方向不符",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(expires: Instant) -> Arc<Ticket> {
        Arc::new(Ticket {
            max_bytes: None,
            secret: Sha256::digest(b"00000000000000000000000000000000").into(),
            path: "/ignored".into(),
            generation: "1".into(),
            direction: wire::Direction::Upload,
            overwrite: false,
            limit: None,
            expires,
            scope: None,
            revision: None,
            deadline: None,
            identity: None,
            state: Mutex::new(Lifecycle {
                snapshot: wire::Snapshot {
                    state: wire::State::Ready,
                    bytes_transferred: 0,
                    total_size: None,
                    error: String::new(),
                },
                last: Instant::now(),
                lease: None,
                revoked: false,
                publishing: false,
            }),
        })
    }

    #[test]
    fn claim_is_one_time_and_only_applies_ticket_before_expiry() {
        let key = "0".repeat(32);
        let valid = ticket(Instant::now() + TICKET_TTL);
        assert!(
            valid
                .claim(&"1".repeat(32), wire::Direction::Upload)
                .is_err()
        );
        assert!(valid.claim(&key, wire::Direction::Download).is_err());
        let mut active = valid.claim(&key, wire::Direction::Upload).unwrap();
        assert!(valid.claim(&key, wire::Direction::Upload).is_err());
        active.committing = true;
        drop(active);
        assert!(matches!(
            valid.snapshot().state,
            wire::State::OutcomeUnknown
        ));
        let expired = ticket(Instant::now());
        assert!(expired.claim(&key, wire::Direction::Upload).is_err());
        assert!(matches!(expired.snapshot().state, wire::State::Expired));
    }

    #[cfg(windows)]
    #[test]
    fn managed_download_rechecks_the_open_handle() -> io::Result<()> {
        use std::fs;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("game");
        let access = Access::for_node("backup")?;
        let generation = access.generation()?;
        let bound = access.instance(&access.bind_directory(
            root.to_str().unwrap(),
            &generation,
            true,
            false,
        )?)?;
        let path = format!(
            ".gsm-game-backups/{}/items/{}/backup.zip",
            Uuid::new_v4(),
            Uuid::new_v4()
        );
        assert!(is_backup_zip(&path));
        assert!(!is_backup_zip(&path.replace("backup.zip", "meta.json")));
        assert!(!is_backup_zip(&format!("{path}/x")));
        fs::create_dir_all(root.join(&path).parent().unwrap())?;
        fs::write(root.join(&path), b"data")?;
        let entry = bound.stat(&path, &generation)?;
        verify_download(&entry, Some(&entry.revision), Some(4))?;
        assert!(verify_download(&entry, Some(&entry.revision), Some(3)).is_err());
        fs::rename(root.join(&path), root.join("old"))?;
        fs::write(root.join(&path), b"data")?;
        let handle = bound.open_read(&path, &generation)?;
        assert!(verify_download(handle.metadata(), Some(&entry.revision), Some(4)).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn conditional_upload_checks_issue_and_publication_against_same_revision() -> io::Result<()> {
        use std::fs;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("game");
        let access = Access::for_node("upload")?;
        let g = access.generation()?;
        let bound =
            access.instance(&access.bind_directory(root.to_str().unwrap(), &g, true, false)?)?;
        check_upload(&bound, &g, "file", None)?;
        fs::write(root.join("file"), b"initial")?;
        let revision = bound.stat("file", &g)?.revision;
        assert!(
            check_upload(&bound, &g, "file", None)
                .unwrap_err()
                .to_string()
                .starts_with("上传目标已存在")
        );
        check_upload(&bound, &g, "file", Some(&revision))?;
        let old_modified = fs::metadata(root.join("file"))?.modified()?;
        let mut pending = bound.begin_write("file", &g, WriteMode::IfRevision(revision.clone()))?;
        pending.write_all(b"late upload")?;
        fs::write(root.join("file"), b"changed")?;
        fs::OpenOptions::new()
            .write(true)
            .open(root.join("file"))?
            .set_times(fs::FileTimes::new().set_modified(old_modified + Duration::from_secs(2)))?;
        assert!(check_upload(&bound, &g, "file", Some(&revision)).is_err());
        let failed = upload_error(
            Some(&revision),
            pending.commit_before(u64::MAX).unwrap_err(),
        );
        assert!(failed.to_string().starts_with("上传目标已变化"));
        assert_eq!(fs::read(root.join("file"))?, b"changed");
        let mut fresh = bound.begin_write(
            "file",
            &g,
            WriteMode::IfRevision(bound.stat("file", &g)?.revision),
        )?;
        fresh.write_all(b"accepted")?;
        fresh.commit_before(u64::MAX)?;
        assert_eq!(fs::read(root.join("file"))?, b"accepted");
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn quota_rechecks_issued_upload_before_publish_and_keeps_download() -> anyhow::Result<()>
    {
        use gsm_plugin_file_manager::quota::Quota;
        use gsm_plugin_sdk::{Call, TaskContext};
        use serde_json::json;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("game");
        let node = Uuid::new_v4();
        let access = Access::for_node(&node.to_string())?;
        let generation = access.generation()?;
        let scope = access.bind_directory(root.to_str().unwrap(), &generation, true, false)?;
        let quota = Quota::open(temp.path())?;
        rusqlite::Connection::open(temp.path().join("file-manager/storage-quota/index.sqlite"))?
            .execute("UPDATE settings SET enabled=1", [])?;
        let manager = Arc::new(Manager::new(access, node).with_quota(quota.clone()));
        let transfers = Transfers::new(manager.clone());
        let bound = instance::open(&transfers.access, &scope)?;
        let id = Uuid::new_v4();
        let call = |action: &str, input: serde_json::Value| Call {
            request_id: Uuid::new_v4().to_string(),
            action: action.into(),
            input: input.as_object().unwrap().clone(),
        };
        let mut input = json!({"scope":scope,"provider":"process.native","instanceId":id,"revision":"1","quotaBytes":"1"});
        quota
            .clone()
            .handle(
                &manager,
                call("file.storageQuota.configure", input.clone()),
                TaskContext::cancellation_signal_for_test().0,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        assert!(check_upload(&bound, &generation, "file", None).is_err());
        input.as_object_mut().unwrap().remove("quotaBytes");
        quota
            .handle(
                &manager,
                call("file.storageQuota.scan", input),
                TaskContext::cancellation_signal_for_test().0,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let mut pending = Vec::new();
        for path in ["direct", "proxy"] {
            check_upload(&bound, &generation, path, None)?;
            let spec = ScopedPath {
                path: path.into(),
                scope: scope.clone(),
                max_bytes: None,
                expires_at: None,
                revision: None,
            };
            let grant = transfers
                .issue(
                    path.into(),
                    generation.clone(),
                    wire::Direction::Upload,
                    false,
                    None,
                    None,
                    Some(spec),
                    None,
                )
                .unwrap();
            let ticket = transfers.find(&grant.id).unwrap();
            let active = ticket
                .claim(&grant.ticket, wire::Direction::Upload)
                .unwrap();
            let mut w = ticket.access(&transfers.access)?.begin_write(
                path,
                &generation,
                WriteMode::CreateNew,
            )?;
            w.write_all(b"ok")?;
            pending.push((active, w));
        }
        for (i, (mut active, w)) in pending.into_iter().enumerate() {
            let result = w.commit_before(active.ticket.begin_publish()?);
            if i == 0 {
                result?;
                active.complete();
            } else {
                let cause = result.unwrap_err();
                assert_eq!(cause.kind(), io::ErrorKind::QuotaExceeded);
                let error = io_stream(cause);
                assert!(matches!(error.code, StreamCode::ResourceExhausted));
                active.fail(&error.message);
                assert!(matches!(active.ticket.snapshot().state, wire::State::Failed));
                assert!(active.ticket.snapshot().error.contains("磁盘限额"));
            }
        }
        assert!(bound.open_read("direct", &generation).is_ok());
        assert!(!root.join("proxy").exists());
        Ok(())
    }

    #[test]
    fn instance_ticket_renewal_is_bounded_and_revocation_is_irreversible() {
        let access = Access::for_node(&Uuid::nil().to_string()).unwrap();
        let transfers = Transfers::new(Arc::new(Manager::new(access, Uuid::new_v4())));
        let expiry = (SystemTime::now() + Duration::from_secs(5))
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let payload = serde_json::json!({"scope":{"filePath":"/game","hostPath":"/data/game","generation":"g","proof":{"identity":"i","birth":"b"},"canRemove":true},"path":"a/file","expiresAt":expiry});
        let envelope = |value: &serde_json::Value| {
            format!(
                "{}{}",
                instance::TRANSFER_PREFIX,
                URL_SAFE_NO_PAD.encode(value.to_string())
            )
        };
        assert!(decode_path("/ordinary").unwrap().is_none());
        assert!(decode_path(instance::TRANSFER_PREFIX).is_err());
        let mut outside = payload.clone();
        outside["path"] = serde_json::json!("../secret");
        assert!(decode_path(&envelope(&outside)).is_err());
        let mut replacement = payload.clone();
        replacement["revision"] = serde_json::json!("r");
        assert_eq!(
            decode_path(&envelope(&replacement))
                .unwrap()
                .unwrap()
                .revision
                .as_deref(),
            Some("r")
        );
        replacement["revision"] = serde_json::json!("a".repeat(257));
        assert!(decode_path(&envelope(&replacement)).is_err());
        let spec = decode_path(&envelope(&payload)).unwrap().unwrap();
        let grant = transfers
            .issue(
                "a/file".into(),
                "g".into(),
                wire::Direction::Upload,
                false,
                None,
                None,
                Some(spec),
                None,
            )
            .unwrap();
        assert_eq!(grant.expires_at_unix_seconds, expiry);
        let params = serde_json::json!({"transferId":grant.id})
            .as_object()
            .unwrap()
            .clone();
        let t = transfers.find(&grant.id).unwrap();
        let _active = t.claim(&grant.ticket, wire::Direction::Upload).unwrap();
        assert!(transfers.control(instance::RENEW, &params).is_ok());
        assert_eq!(t.state.lock().unwrap().lease, t.deadline);
        t.live().unwrap();
        assert!(transfers.control(instance::REVOKE, &params).is_ok());
        assert!(transfers.control(instance::REVOKE, &params).is_ok());
        assert!(transfers.control(instance::RENEW, &params).is_err());
        assert!(t.live().is_err());
        assert!(t.begin_publish().is_err());
        assert!(t.snapshot().state == wire::State::Failed);

        let expired = decode_path(&envelope(&payload)).unwrap().unwrap();
        let grant = transfers
            .issue(
                "a/file".into(),
                "g".into(),
                wire::Direction::Upload,
                false,
                None,
                None,
                Some(expired),
                None,
            )
            .unwrap();
        let t = transfers.find(&grant.id).unwrap();
        let _active = t.claim(&grant.ticket, wire::Direction::Upload).unwrap();
        t.state.lock().unwrap().lease = Some(Instant::now());
        assert!(t.begin_publish().is_err());
        assert!(t.snapshot().state == wire::State::Expired);
    }

    #[test]
    fn save_upload_enforces_ticket_and_hard_limit() {
        let path = ".gsm-mc-saves/txn/id/in.zip";
        assert_eq!(upload_limit(path, None), Some(8 << 30));
        assert_eq!(upload_limit(path, Some(u64::MAX)), Some(8 << 30));
        let mut t = ticket(Instant::now() + TICKET_TTL);
        Arc::get_mut(&mut t).unwrap().max_bytes = upload_limit(path, Some(9));
        assert!(t.check_size(9).is_ok());
        assert!(t.check_size(10).is_err());
        assert!(upload_limit("large.iso", None).is_none());
    }
    #[test]
    fn rates_have_independent_clocks_and_bounded_quanta() {
        let mut a = Pacer::new(NonZeroU64::new(1));
        let mut b = Pacer::new(NonZeroU64::new(u64::MAX));
        assert_eq!(a.chunk(), 1);
        assert_eq!(b.chunk(), wire::CHUNK_BYTES);
        let before = Instant::now();
        let first = a.deadline(1);
        assert!(first.duration_since(before) >= Duration::from_secs(1));
        assert!(a.deadline(1).duration_since(first) >= Duration::from_secs(1));
        assert!(b.deadline(b.chunk()) < first);
    }
}
