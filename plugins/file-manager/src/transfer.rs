use gsm_file_access::{Access, EntryKind, WriteMode};
use gsm_plugin_sdk::{
    StreamCode, StreamError, StreamMethod, StreamOutput, StreamPeer, file_transfer as wire,
};
use serde::Serialize;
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
const UPLOAD_IDLE: Duration = Duration::from_secs(60);

pub struct Transfers {
    access: Access,
    tickets: Mutex<HashMap<String, Arc<Ticket>>>,
}

struct Ticket {
    secret: [u8; 32],
    path: String,
    generation: String,
    direction: wire::Direction,
    overwrite: bool,
    limit: Option<NonZeroU64>,
    expires: Instant,
    state: Mutex<Lifecycle>,
}

struct Lifecycle {
    snapshot: wire::Snapshot,
    last: Instant,
}

struct Active {
    ticket: Arc<Ticket>,
    committing: bool,
    finished: bool,
}

impl Transfers {
    pub fn new(access: Access) -> Self {
        Self {
            access,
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
                let access = self.access.clone();
                let checked = path.clone();
                let (generation, total_size) = blocking(move || {
                    let generation = access.generation()?;
                    let size = if direction == wire::Direction::Download {
                        let entry = access.stat(&checked, &generation)?;
                        if entry.kind != EntryKind::File {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "下载目标必须是普通文件",
                            ));
                        }
                        Some(entry.size)
                    } else {
                        None
                    };
                    Ok((generation, size))
                })
                .await?;
                let grant = self.issue(
                    path,
                    generation,
                    direction,
                    overwrite,
                    max_bytes_per_second,
                    total_size,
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

    fn issue(
        &self,
        path: String,
        generation: String,
        direction: wire::Direction,
        overwrite: bool,
        limit: Option<NonZeroU64>,
        total_size: Option<u64>,
    ) -> Result<wire::Grant, StreamError> {
        let now = Instant::now();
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
        let expires_at_unix_seconds = (SystemTime::now() + TICKET_TTL)
            .duration_since(UNIX_EPOCH)
            .map_err(|_| error(StreamCode::Internal, "系统时间无效"))?
            .as_secs() as i64;
        tickets.insert(
            id.clone(),
            Arc::new(Ticket {
                secret: Sha256::digest(secret.as_bytes()).into(),
                path,
                generation,
                direction,
                overwrite,
                limit,
                expires: now + TICKET_TTL,
                state: Mutex::new(Lifecycle {
                    snapshot: wire::Snapshot {
                        state: wire::State::Ready,
                        bytes_transferred: 0,
                        total_size,
                        error: String::new(),
                    },
                    last: now,
                }),
            }),
        );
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
        let mut read = blocking(move || access.open_read(&ticket.path, &ticket.generation)).await?;
        let size = read.metadata().size;
        let name = read.metadata().name.clone();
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
        let access = self.access.clone();
        let actual = blocking(move || access.generation()).await?;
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
        let mut target = blocking(move || {
            access.begin_write(
                &ticket.path,
                &ticket.generation,
                if ticket.overwrite {
                    WriteMode::Replace
                } else {
                    WriteMode::CreateNew
                },
            )
        })
        .await?;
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
            let payload = time::timeout(UPLOAD_IDLE, incoming.recv())
                .await
                .map_err(|_| error(StreamCode::Unavailable, "上传正文长时间没有进度"))?
                .ok_or_else(|| error(StreamCode::Unavailable, "上传正文已中断"))?;
            if payload.is_empty() {
                break;
            }
            count = count
                .checked_add(payload.len() as u64)
                .ok_or_else(|| error(StreamCode::ResourceExhausted, "上传正文大小溢出"))?;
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
        let committed = spawn_blocking(move || target.commit()).await;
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

impl Ticket {
    fn expire(&self, state: &mut Lifecycle, now: Instant) {
        if state.snapshot.state == wire::State::Ready && now >= self.expires {
            state.snapshot.state = wire::State::Expired;
            state.last = now;
        }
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
        current.snapshot.state = state;
        current.snapshot.error = detail.to_owned();
        current.last = Instant::now();
        self.finished = true;
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        self.fail("浏览器已断开或提供方已撤销此流");
    }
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
        io::ErrorKind::StorageFull | io::ErrorKind::OutOfMemory => StreamCode::ResourceExhausted,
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
            secret: Sha256::digest(b"00000000000000000000000000000000").into(),
            path: "/ignored".into(),
            generation: "1".into(),
            direction: wire::Direction::Upload,
            overwrite: false,
            limit: None,
            expires,
            state: Mutex::new(Lifecycle {
                snapshot: wire::Snapshot {
                    state: wire::State::Ready,
                    bytes_transferred: 0,
                    total_size: None,
                    error: String::new(),
                },
                last: Instant::now(),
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
