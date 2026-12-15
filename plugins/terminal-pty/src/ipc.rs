use crate::{
    model::{MAX_FRAME_BYTES, PROTOCOL_VERSION, Request, Response},
    service::RunnerService,
};
use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::{fmt, io, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    task::JoinSet,
    time::{sleep, timeout},
};
use uuid::Uuid;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

const LIMIT: Duration = Duration::from_secs(3);
const MAX_PEERS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcDisposition {
    NotDispatched,
    OutcomeUnknown,
}

#[derive(Debug)]
pub struct IpcError {
    pub disposition: IpcDisposition,
    source: io::Error,
}

impl IpcError {
    pub fn as_io_kind(&self) -> Option<io::ErrorKind> {
        Some(self.source.kind())
    }
    fn before(source: io::Error) -> Self {
        Self {
            disposition: IpcDisposition::NotDispatched,
            source,
        }
    }
    fn after(source: io::Error) -> Self {
        Self {
            disposition: IpcDisposition::OutcomeUnknown,
            source,
        }
    }
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.source)
    }
}
impl std::error::Error for IpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(unix)]
type Client = tokio::net::UnixStream;
#[cfg(windows)]
type Client = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
fn resource_accept_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE) | Some(libc::ENFILE) | Some(libc::ENOMEM)
    )
}

#[cfg(windows)]
fn resource_accept_error(_error: &io::Error) -> bool {
    false
}

pub struct Listener {
    #[cfg(unix)]
    inner: unix::Listener,
    #[cfg(windows)]
    inner: windows::Listener,
}

impl Listener {
    pub fn bind(state: &Path, node_id: Uuid) -> io::Result<Self> {
        #[cfg(unix)]
        let inner = {
            let _ = node_id;
            unix::Listener::bind(&state.join("terminal-pty/runner.sock"))?
        };
        #[cfg(windows)]
        let inner =
            windows::Listener::bind(&windows::pipe_name(state, &node_id.simple().to_string())?)?;
        Ok(Self { inner })
    }

    pub async fn run(self, service: Arc<RunnerService>) -> Result<()> {
        // 只允许同一节点中已经通过平台凭据检查的连接取得请求槽。
        #[cfg(windows)]
        let mut inner = self.inner;
        #[cfg(unix)]
        let inner = self.inner;
        let mut peers = JoinSet::new();
        loop {
            tokio::select! {
                result = peers.join_next(), if !peers.is_empty() => {
                    let retire = result.context("缺少 Runner IPC 连接结果")??;
                    if retire { break; }
                }
                stream = inner.accept(), if peers.len() < MAX_PEERS => {
                    match stream {
                        Ok(stream) => {
                            let service = service.clone();
                            peers.spawn(serve_connection(stream, service));
                        }
                        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => (),
                        Err(error) if resource_accept_error(&error) => {
                            eprintln!("WARN terminal-pty IPC accept 暂时不可用，将退避重试：{error}");
                            sleep(Duration::from_millis(100)).await;
                        }
                        Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => {
                            sleep(Duration::from_millis(20)).await;
                        }
                        Err(error) => return Err(error).context("Runner 本机 IPC 监听退出"),
                    }
                }
            }
        }
        drop(inner);
        peers.shutdown().await;
        Ok(())
    }
}

async fn serve_connection<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    service: Arc<RunnerService>,
) -> bool {
    let handshake = bounded(async {
        let message = read::<Request>(&mut stream).await?;
        if !matches!(message, Request::Hello { .. }) {
            return Err(invalid("Runner IPC 首帧必须是 Hello"));
        }
        let reply = service.handle(message);
        let authorized = matches!(reply, Response::Hello { .. });
        write(&mut stream, &reply).await?;
        Ok(authorized)
    })
    .await;
    if !matches!(handshake, Ok(true)) {
        return false;
    }
    let Ok(message) = bounded(read::<Request>(&mut stream)).await else {
        return false;
    };
    if matches!(message, Request::Hello { .. }) {
        return false;
    }
    // 不在持有全局接入锁的运行时线程上等待系统进程和 PTY 调用。
    let Ok(reply) = tokio::task::spawn_blocking(move || service.handle(message)).await else {
        return false;
    };
    let retired = matches!(reply, Response::RetireResult { retired: true, .. });
    let _ = bounded(write(&mut stream, &reply)).await;
    // 即使回执丢失，Runner 仍已经原子拒绝了后续创建；客户端只由持久身份和锁判断结果。
    retired
}

async fn connect(state: &Path, node_id: Uuid) -> io::Result<Client> {
    #[cfg(unix)]
    {
        let _ = node_id;
        unix::connect(&state.join("terminal-pty/runner.sock")).await
    }
    #[cfg(windows)]
    {
        let name = windows::pipe_name(state, &node_id.simple().to_string())?;
        // 只等待尚未打开的管道实例。这个阶段还没有写 Hello，更没有派发业务请求。
        loop {
            match windows::connect(&name).await {
                Err(error) if error.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => return result,
            }
        }
    }
}

pub async fn endpoint_absent(state: &Path, node_id: Uuid) -> io::Result<bool> {
    #[cfg(windows)]
    {
        let name = windows::pipe_name(state, &node_id.simple().to_string())?;
        windows::endpoint_absent(&name)
    }
    #[cfg(unix)]
    match bounded(connect(state, node_id)).await {
        Ok(_) => Ok(false),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

async fn open(
    state: &Path,
    node_id: Uuid,
    expected_owner_id: Option<Uuid>,
) -> io::Result<(Uuid, Client)> {
    bounded(async {
        let mut stream = connect(state, node_id).await?;
        write(
            &mut stream,
            &Request::Hello {
                protocol: PROTOCOL_VERSION,
                node_id,
                expected_owner_id,
            },
        )
        .await?;
        match read(&mut stream).await? {
            Response::Hello {
                protocol,
                node_id: actual,
                owner_id,
            } if protocol == PROTOCOL_VERSION
                && actual == node_id
                && !owner_id.is_nil()
                && expected_owner_id.is_none_or(|expected| expected == owner_id) =>
            {
                Ok((owner_id, stream))
            }
            _ => Err(invalid("Runner IPC 节点、协议或所有者身份不匹配")),
        }
    })
    .await
}

pub async fn hello(
    state: &Path,
    node_id: Uuid,
    expected_owner_id: Option<Uuid>,
) -> Result<Uuid, IpcError> {
    open(state, node_id, expected_owner_id)
        .await
        .map(|(id, _)| id)
        .map_err(IpcError::before)
}

pub async fn request(
    state: &Path,
    node_id: Uuid,
    expected_owner_id: Option<Uuid>,
    request: Request,
) -> Result<Response, IpcError> {
    let mut stream = open(state, node_id, expected_owner_id)
        .await
        .map_err(IpcError::before)?
        .1;
    let id = request.request_id();
    let data = encode(&request).map_err(IpcError::before)?;
    bounded(async {
        send(&mut stream, &data).await?;
        let reply: Response = read(&mut stream).await?;
        if reply.request_id() != id || (id.is_none() && !matches!(reply, Response::Status { .. })) {
            return Err(invalid("Runner IPC 回执与原请求不匹配"));
        }
        Ok(reply)
    })
    .await
    .map_err(IpcError::after)
}

async fn bounded<T>(future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout(LIMIT, future)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Runner IPC 超时"))?
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let data = serde_json::to_vec(value).map_err(io::Error::other)?;
    if !(1..=MAX_FRAME_BYTES).contains(&data.len()) {
        return Err(invalid("Runner IPC 长度越界"));
    }
    Ok(data)
}

async fn write(stream: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> io::Result<()> {
    send(stream, &encode(value)?).await
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> io::Result<()> {
    stream.write_all(&(data.len() as u32).to_be_bytes()).await?;
    stream.write_all(data).await?;
    stream.flush().await
}

async fn read<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let len = stream.read_u32().await? as usize;
    if !(1..=MAX_FRAME_BYTES).contains(&len) {
        return Err(invalid("Runner IPC 长度越界"));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_overlong_frame_before_reading_body() {
        let (mut left, mut right) = tokio::io::duplex(8);
        left.write_u32((MAX_FRAME_BYTES + 1) as u32).await.unwrap();
        assert_eq!(
            read::<Request>(&mut right).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn waits_for_busy_windows_pipe_before_sending_hello() -> io::Result<()> {
        let state = tempfile::tempdir()?;
        let node_id = Uuid::new_v4();
        let owner_id = Uuid::new_v4();
        let name = windows::pipe_name(state.path(), &node_id.simple().to_string())?;
        let mut listener = windows::Listener::bind(&name)?;
        let occupant = windows::connect(&name).await?;
        assert_eq!(
            windows::connect(&name).await.err().unwrap().raw_os_error(),
            Some(231)
        );
        let opening = open(state.path(), node_id, Some(owner_id));
        tokio::pin!(opening);
        tokio::select! {
            biased;
            _ = &mut opening => panic!("busy pipe must wait for an instance before Hello"),
            _ = tokio::time::sleep(Duration::from_millis(35)) => (),
        }
        let occupied = listener.accept().await?;
        drop((occupant, occupied));
        let ((reported, _), ()) = bounded(async {
            tokio::try_join!(opening, async {
                let mut server = listener.accept().await?;
                assert!(matches!(
                    read::<Request>(&mut server).await?,
                    Request::Hello { node_id: actual, expected_owner_id: Some(expected), .. }
                        if actual == node_id && expected == owner_id
                ));
                write(
                    &mut server,
                    &Response::Hello {
                        protocol: PROTOCOL_VERSION,
                        node_id,
                        owner_id,
                    },
                )
                .await
            })
        })
        .await?;
        assert_eq!(reported, owner_id);
        Ok(())
    }

    #[tokio::test]
    async fn mismatched_hello_is_rejected_before_operation() {
        let node_id = Uuid::new_v4();
        let service = Arc::new(RunnerService::new(node_id, Uuid::new_v4()));
        let (mut client, server) = tokio::io::duplex(512);
        let serving = tokio::spawn(serve_connection(server, service));
        write(
            &mut client,
            &Request::Hello {
                protocol: PROTOCOL_VERSION,
                node_id,
                expected_owner_id: Some(Uuid::new_v4()),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read::<Response>(&mut client).await.unwrap(),
            Response::Error { .. }
        ));
        assert!(!serving.await.unwrap());
    }
}
