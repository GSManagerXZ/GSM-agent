use crate::{
    PROTOCOL_VERSION,
    service::Service,
    wire::{Command, Hello, RESOURCE_PROTOCOL, Reply, Request},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    task::JoinSet,
    time::timeout,
};
use uuid::Uuid;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::with_private_pipe_attributes;
#[cfg(unix)]
type Client = tokio::net::UnixStream;
#[cfg(windows)]
type Client = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(unix)]
type PlatformListener = unix::Listener;
#[cfg(windows)]
type PlatformListener = windows::Listener;

const MAX: usize = 1024 * 1024;
const IO_LIMIT: Duration = Duration::from_secs(1);

pub struct Listener(PlatformListener);
impl Listener {
    pub fn bind(state: &Path, node: Uuid) -> io::Result<Self> {
        #[cfg(unix)]
        let inner = {
            let _ = node;
            unix::Listener::bind(&state.join("process-native/runner.sock"))?
        };
        #[cfg(windows)]
        let inner =
            windows::Listener::bind(&windows::pipe_name(state, &node.simple().to_string())?)?;
        Ok(Self(inner))
    }

    pub async fn run(self, service: Arc<Service>, node: Uuid, owner: Uuid) -> io::Result<()> {
        #[cfg(unix)]
        let inner = self.0;
        #[cfg(windows)]
        let mut inner = self.0;
        let mut peers = JoinSet::new();
        loop {
            tokio::select! {
                peer = inner.accept(), if peers.len() < 64 => match peer {
                    Ok(stream) => { peers.spawn(handle(stream, service.clone(), node, owner)); }
                    Err(error) if matches!(error.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => ( ),
                    Err(error) => return Err(error),
                },
                joined = peers.join_next(), if !peers.is_empty() => {
                    if let Some(Ok(true)) = joined { break; }
                }
            }
        }
        drop(inner);
        peers.shutdown().await;
        Ok(())
    }
}

async fn handle(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    service: Arc<Service>,
    node: Uuid,
    owner: Uuid,
) -> bool {
    let auth = bounded(
        async {
            let hello: Hello = read(&mut stream).await?;
            if hello.protocol != PROTOCOL_VERSION
                || hello.node_id != node
                || hello.owner_id != owner
            {
                return Err(invalid("Runner 所有者身份不匹配"));
            }
            let peer_resource_protocol = hello.resource_protocol;
            write(
                &mut stream,
                &Hello {
                    terminal_attach: true,
                    resource_protocol: RESOURCE_PROTOCOL,
                    resource_environment: service.resource_environment(),
                    stop_control: true,
                    event_policy: true,
                    scheduled_control: true,
                    create_id: true,
                    cpu_cores: true,
                    native_interrupt: true,
                    native_console_input: cfg!(windows),
                    java_home: true,
                    jdk_guard: true,
                    resolve_save: true,
                    storage_quota_version: 1,
                    ..hello
                },
            )
            .await?;
            Ok(peer_resource_protocol == RESOURCE_PROTOCOL)
        },
        IO_LIMIT,
    )
    .await;
    let Ok(peer_resources) = auth else {
        return false;
    };
    let Ok(request) = bounded(read::<Request>(&mut stream), IO_LIMIT).await else {
        return false;
    };
    let retiring = matches!(request.command, Command::Retire);
    let result = match request.command {
        Command::WriteStdin { task_id, input } => {
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            let mut dispatch =
                tokio::task::spawn_blocking(move || service.send_command(task_id, input, &signal));
            tokio::select! {
                result = &mut dispatch => result,
                signal = stream.read_u8() => {
                    // 仅原连接上的显式取消字节可中止；IPC 断线不是取消，也不触发重发。
                    if matches!(signal, Ok(1)) {
                        cancel.store(true, Ordering::Release);
                    }
                    dispatch.await
                }
            }
        }
        command => {
            tokio::task::spawn_blocking(move || service.dispatch(command, peer_resources)).await
        }
    };
    let Ok(result) = result else {
        return false;
    };
    let retired = retiring && result.is_ok();
    let _ = bounded(
        write(
            &mut stream,
            &Reply {
                request_id: request.request_id,
                result,
            },
        ),
        IO_LIMIT,
    )
    .await;
    retired
}

async fn connect(state: &Path, node: Uuid) -> io::Result<Client> {
    #[cfg(unix)]
    {
        let _ = node;
        unix::connect(&state.join("process-native/runner.sock")).await
    }
    #[cfg(windows)]
    {
        let name = windows::pipe_name(state, &node.simple().to_string())?;
        loop {
            match windows::connect(&name).await {
                Err(error) if error.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                result => return result,
            }
        }
    }
}

pub async fn endpoint_absent(state: &Path, node: Uuid) -> io::Result<bool> {
    match bounded(connect(state, node), IO_LIMIT).await {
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

pub fn clear_absent_endpoint(state: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::remove_stale(&state.join("process-native/runner.sock"))
    }
    #[cfg(windows)]
    {
        let _ = state;
        Ok(())
    }
}

async fn open(state: &Path, node: Uuid, owner: Uuid) -> io::Result<(Client, Hello)> {
    bounded(
        async {
            let mut stream = connect(state, node).await?;
            write(
                &mut stream,
                &Hello {
                    protocol: PROTOCOL_VERSION,
                    node_id: node,
                    owner_id: owner,
                    terminal_attach: false,
                    resource_protocol: RESOURCE_PROTOCOL,
                    resource_environment: false,
                    stop_control: true,
                    event_policy: true,
                    scheduled_control: false,
                    create_id: false,
                    cpu_cores: false,
                    native_interrupt: false,
                    native_console_input: false,
                    java_home: false,
                    jdk_guard: false,
                    resolve_save: false,
                    storage_quota_version: 0,
                },
            )
            .await?;
            let reply: Hello = read(&mut stream).await?;
            if reply.protocol != PROTOCOL_VERSION
                || reply.node_id != node
                || reply.owner_id != owner
            {
                return Err(invalid("Runner 回执所含身份不匹配"));
            }
            Ok((stream, reply))
        },
        IO_LIMIT,
    )
    .await
}

pub async fn hello(state: &Path, node: Uuid, owner: Uuid) -> io::Result<Hello> {
    open(state, node, owner).await.map(|(_, hello)| hello)
}

pub struct TransportError {
    pub after_dispatch: bool,
    pub source: io::Error,
}

// 每次按同一条已核验连接的握手决定，旧 Runner 只能接收原来的保存动作。
fn negotiate_save(command: Command, supported: bool) -> io::Result<Command> {
    match command {
        Command::Edit { input, .. } if !supported => Ok(Command::Invoke {
            action: "instance.save".into(),
            input,
            task_id: None,
        }),
        Command::Invoke { ref action, .. } if action == "instance.resolveSave" && !supported => {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "原生 Runner 不支持核对保存，未封存请求；请等原运行结束后重载插件再核对",
            ))
        }
        command => Ok(command),
    }
}

#[test]
fn save_negotiation_never_sends_resolution_to_legacy_runner() {
    let resolve = || Command::Invoke {
        action: "instance.resolveSave".into(),
        input: serde_json::json!({}),
        task_id: None,
    };
    assert!(negotiate_save(resolve(), false).is_err());
    assert!(negotiate_save(resolve(), true).is_ok());
    let key = Uuid::new_v4().to_string();
    let edit = || Command::Edit {
        request_id: key.clone(),
        input: serde_json::json!({"instanceId":Uuid::new_v4()}),
    };
    assert!(
        matches!(negotiate_save(edit(), false).unwrap(), Command::Invoke { action, task_id: None, .. } if action == "instance.save")
    );
    let bytes = encode(&negotiate_save(edit(), true).unwrap()).unwrap();
    assert!(
        matches!(serde_json::from_slice(&bytes).unwrap(), Command::Edit { request_id, .. } if request_id == key)
    );
}

pub async fn request(
    state: &Path,
    node: Uuid,
    owner: Uuid,
    command: Command,
    limit: Duration,
) -> Result<crate::wire::Answer, TransportError> {
    request_with_cancel(state, node, owner, command, limit, std::future::pending()).await
}

pub async fn request_with_cancel(
    state: &Path,
    node: Uuid,
    owner: Uuid,
    command: Command,
    limit: Duration,
    cancellation: impl Future<Output = ()>,
) -> Result<crate::wire::Answer, TransportError> {
    let (mut stream, hello) = open(state, node, owner)
        .await
        .map_err(|source| TransportError {
            after_dispatch: false,
            source,
        })?;
    let command = negotiate_save(command, hello.resolve_save).map_err(|source| TransportError {
        after_dispatch: false,
        source,
    })?;
    if matches!(command, Command::ResourceSample { .. })
        && hello.resource_protocol != RESOURCE_PROTOCOL
    {
        return Err(TransportError {
            after_dispatch: false,
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "现有 Runner 不支持当前资源协议；保留其现有实例",
            ),
        });
    }
    let sends_input = matches!(command, Command::WriteStdin { .. });
    let needs_control = sends_input
        || matches!(&command, Command::Invoke { action, .. } if action == "instance.kill");
    if needs_control && !hello.scheduled_control {
        return Err(TransportError {
            after_dispatch: false,
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "现有原生 Runner 不支持定时任务终止或受管输入；排空后重新加载插件",
            ),
        });
    }
    if !hello.create_id
        && matches!(&command, Command::Invoke { action, input, .. } if action == "instance.save" && input.get("createId").is_some())
    {
        return Err(TransportError {
            after_dispatch: false,
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "现有原生 Runner 不支持指定 createId；排空后重新加载插件，未创建实例",
            ),
        });
    }
    let request_id = Uuid::new_v4();
    let body = encode(&Request {
        request_id,
        command,
    })
    .map_err(|source| TransportError {
        after_dispatch: false,
        source,
    })?;
    bounded(
        async {
            send(&mut stream, &body).await?;
            let reply: Reply = if sends_input {
                let (mut reader, mut writer) = tokio::io::split(&mut stream);
                let reply = read(&mut reader);
                tokio::pin!(reply);
                // 取消不得丢弃已读取的部分回执；无论发送是否成功都继续等原结果。
                tokio::select! {
                    biased;
                    result = &mut reply => result?,
                    _ = cancellation => {
                        let _ = bounded(async { writer.write_u8(1).await?; writer.flush().await }, IO_LIMIT).await;
                        reply.await?
                    }
                }
            } else {
                read(&mut stream).await?
            };
            if reply.request_id != request_id {
                return Err(invalid("Runner 回执与请求编号不匹配"));
            }
            Ok(reply.result)
        },
        limit,
    )
    .await
    .map_err(|source| TransportError {
        after_dispatch: true,
        source,
    })
}

async fn bounded<T>(f: impl Future<Output = io::Result<T>>, limit: Duration) -> io::Result<T> {
    timeout(limit, f)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Runner 本机 IPC 超时"))?
}
fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let data = serde_json::to_vec(value).map_err(io::Error::other)?;
    if !(1..=MAX).contains(&data.len()) {
        return Err(invalid("Runner IPC 帧长度越界"));
    }
    Ok(data)
}
async fn send(stream: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> io::Result<()> {
    stream.write_u32(data.len() as u32).await?;
    stream.write_all(data).await?;
    stream.flush().await
}
async fn write(stream: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> io::Result<()> {
    send(stream, &encode(value)?).await
}
async fn read<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let size = stream.read_u32().await? as usize;
    if !(1..=MAX).contains(&size) {
        return Err(invalid("Runner IPC 帧长度越界"));
    }
    let mut data = vec![0; size];
    stream.read_exact(&mut data).await?;
    serde_json::from_slice(&data).map_err(io::Error::other)
}
