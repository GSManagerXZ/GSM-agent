use crate::store::{Manifest, valid_identifier};
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::{
    Action, CallCode, EncodedFrame, HostFrame, IPC_MAJOR, MAX_ACTIVE_CALLS, Object, WorkerFrame,
    read_frame, write_frame,
};
use gsm_runtime_log::{Level, Log};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
const WRITE_LIMIT: Duration = Duration::from_secs(2);
const DRAIN_LIMIT: Duration = Duration::from_secs(12);
const EXIT_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct Worker {
    pub actions: Arc<Vec<Action>>,
    sender: mpsc::Sender<CommandToWorker>,
    alive: Arc<AtomicBool>,
    stopped: watch::Receiver<Option<std::result::Result<(), String>>>,
}

pub enum InvokeError {
    Worker(CallCode, String),
    Unavailable,
    Busy,
    Unknown,
}

type Reply = std::result::Result<Object, InvokeError>;
struct Pending {
    request_id: String,
    reply: oneshot::Sender<Reply>,
}

enum CommandToWorker {
    Call {
        request_id: String,
        action: String,
        input: Object,
        reply: oneshot::Sender<Reply>,
    },
    Drain,
}

impl Worker {
    pub async fn launch(
        binary: &Path,
        manifest: &Manifest,
        generation: u64,
        log: Log,
    ) -> Result<Self> {
        let source = format!("plugin={} generation={generation}", manifest.plugin_id);
        let dir = binary.parent().context("worker directory missing")?;
        let create = || {
            let mut command = Command::new(binary);
            // Worker 的三个标准流都走 IPC 管道，不需要交互控制台。无控制台的宿主启动
            // 控制台子程序时，Windows 默认可能为每个 Worker 单独打开一个窗口。
            #[cfg(windows)]
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .env_clear();
            for key in [
                "SystemRoot",
                "WINDIR",
                "TEMP",
                "TMP",
                "TMPDIR",
                "PATH",
                "LANG",
                "LC_ALL",
                "TZ",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command
        };
        let started = create().current_dir(dir).spawn();
        #[cfg(windows)]
        let started = match started {
            // CreateProcess 的 cwd 参数有独立的 MAX_PATH 边界。错误 267 表示尚未创建子进程，此时才改用继承的启动目录。
            Err(error) if error.raw_os_error() == Some(267) && dir.is_dir() => {
                create().env("GSM_WORKER_DIRECTORY", dir).spawn()
            }
            result => result,
        };
        let mut child = started.with_context(|| format!("start {source}"))?;
        let mut writer = child.stdin.take().context("missing worker stdin")?;
        let mut reader = child.stdout.take().context("missing worker stdout")?;
        let stderr = child.stderr.take().context("missing worker stderr")?;
        let stderr_task = tokio::spawn(forward_stderr(stderr, log.clone(), source.clone()));
        let handshake = timeout(HANDSHAKE_LIMIT, async {
            write_frame(
                &mut writer,
                &HostFrame::Hello {
                    ipc_major: IPC_MAJOR,
                },
            )
            .await?;
            match read_frame(&mut reader).await? {
                Some(WorkerFrame::Ready {
                    ipc_major,
                    plugin_id,
                    version,
                    actions,
                }) => {
                    ensure!(
                        ipc_major == IPC_MAJOR
                            && plugin_id == manifest.plugin_id
                            && version == manifest.version,
                        "worker identity or IPC version does not match package"
                    );
                    let names: BTreeSet<_> =
                        actions.iter().map(|action| action.name.as_str()).collect();
                    ensure!(
                        !actions.is_empty()
                            && actions.len() <= 256
                            && names.len() == actions.len()
                            && names.iter().all(|name| valid_identifier(name)),
                        "invalid worker action catalog"
                    );
                    Ok(actions)
                }
                _ => bail!("worker did not send ready"),
            }
        })
        .await
        .context("worker handshake timed out")
        .and_then(|result| result);
        let actions = match handshake {
            Ok(actions) => actions,
            Err(error) => {
                let _ = child.kill().await;
                stderr_task.abort();
                return Err(error).with_context(|| format!("handshake {source}"));
            }
        };
        let (sender, commands) = mpsc::channel(MAX_ACTIVE_CALLS);
        let (completion, stopped) = watch::channel(None);
        let alive = Arc::new(AtomicBool::new(true));
        let actor_alive = alive.clone();
        tokio::spawn(async move {
            let (tx, frames) = mpsc::channel(MAX_ACTIVE_CALLS);
            let read_task = tokio::spawn(read_replies(reader, tx));
            let result = Actor {
                child,
                writer,
                commands,
                frames,
                log,
                source,
                pending: BTreeMap::new(),
            }
            .run()
            .await;
            actor_alive.store(false, Ordering::Release);
            read_task.abort();
            stderr_task.abort();
            let _ = completion.send(Some(result.map_err(|error| error.to_string())));
        });
        Ok(Self {
            actions: Arc::new(actions),
            sender,
            alive,
            stopped,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.sender.is_closed()
    }

    pub fn enqueue(
        &self,
        request_id: String,
        action: String,
        input: Object,
    ) -> std::result::Result<oneshot::Receiver<Reply>, InvokeError> {
        if !self.is_alive() {
            return Err(InvokeError::Unavailable);
        }
        let (reply, receiver) = oneshot::channel();
        self.sender
            .try_send(CommandToWorker::Call {
                request_id,
                action,
                input,
                reply,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => InvokeError::Busy,
                mpsc::error::TrySendError::Closed(_) => InvokeError::Unavailable,
            })?;
        Ok(receiver)
    }

    pub async fn drain(&self) -> Result<()> {
        let mut stopped = self.stopped.clone();
        let _ = self.sender.send(CommandToWorker::Drain).await;
        stopped
            .wait_for(|result| result.is_some())
            .await
            .context("worker supervisor vanished")?
            .as_ref()
            .expect("completed worker")
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    }
}

async fn read_replies(mut reader: ChildStdout, tx: mpsc::Sender<Result<WorkerFrame>>) {
    loop {
        let result = match read_frame(&mut reader).await {
            Ok(Some(frame)) => Ok(frame),
            Ok(None) => return,
            Err(error) => {
                let _ = tx.send(Err(error)).await;
                return;
            }
        };
        if tx.send(result).await.is_err() {
            return;
        }
    }
}

struct Actor {
    child: Child,
    writer: ChildStdin,
    commands: mpsc::Receiver<CommandToWorker>,
    frames: mpsc::Receiver<Result<WorkerFrame>>,
    log: Log,
    source: String,
    pending: BTreeMap<u64, Pending>,
}

impl Actor {
    async fn run(mut self) -> Result<()> {
        let result = self.dispatch().await;
        if let Err(error) = &result {
            self.log
                .warn(format!("{} worker stopped: {error:#}", self.source));
            if let Err(error) = self.child.kill().await {
                self.log.error(format!(
                    "{} cleanup could not confirm exit: {error}",
                    self.source
                ));
            }
        }
        for (_, pending) in std::mem::take(&mut self.pending) {
            let _ = pending.reply.send(Err(InvokeError::Unknown));
        }
        // 队列里未写给 Worker 的调用确定没有执行。
        self.commands.close();
        while let Ok(command) = self.commands.try_recv() {
            if let CommandToWorker::Call { reply, .. } = command {
                let _ = reply.send(Err(InvokeError::Unavailable));
            }
        }
        result
    }

    async fn dispatch(&mut self) -> Result<()> {
        let mut sequence: u64 = 0;
        let mut drain_until = None;
        loop {
            if drain_until.is_some() && self.pending.is_empty() {
                timeout(
                    WRITE_LIMIT,
                    write_frame(&mut self.writer, &HostFrame::Shutdown),
                )
                .await??;
                let status = timeout(EXIT_LIMIT, self.child.wait())
                    .await
                    .context("worker shutdown timed out")??;
                ensure!(status.success(), "worker shutdown exited with {status}");
                self.log.debug(format!("{} worker drained", self.source));
                return Ok(());
            }
            tokio::select! {
                status = self.child.wait() => bail!("worker exited before shutdown ({})", status?),
                frame = self.frames.recv() => {
                    let result = frame.context("worker response stream closed")??;
                    if !resolve(&mut self.pending, result) {
                        self.log.warn(format!("{} discarded mismatched or duplicate worker reply", self.source));
                    }
                }
                command = self.commands.recv(), if drain_until.is_none() => match command {
                    Some(CommandToWorker::Call { request_id, action, input, reply }) => {
                        if reply.is_closed() { continue; }
                        if self.pending.len() >= MAX_ACTIVE_CALLS {
                            let _ = reply.send(Err(InvokeError::Busy));
                            continue;
                        }
                        sequence = sequence.checked_add(1).context("worker sequence exhausted")?;
                        let frame = HostFrame::Call {sequence, request_id: request_id.clone(), action, input};
                        let Ok(frame) = EncodedFrame::new(&frame) else {
                            let _ = reply.send(Err(InvokeError::Worker(CallCode::ResourceExhausted, "input exceeds IPC frame limit; call not dispatched".into())));
                            continue;
                        };
                        self.log.debug(format!("{} request_id={request_id} dispatch", self.source));
                        self.pending.insert(sequence, Pending {request_id, reply});
                        timeout(WRITE_LIMIT, frame.write(&mut self.writer)).await.context("worker IPC write timed out")??;
                    }
                    Some(CommandToWorker::Drain) | None => drain_until = Some(Instant::now() + DRAIN_LIMIT),
                },
                () = wait_until(drain_until), if drain_until.is_some() => bail!("in-flight worker calls exceeded drain limit; result unknown"),
            }
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    }
}

fn resolve(pending: &mut BTreeMap<u64, Pending>, frame: WorkerFrame) -> bool {
    let (sequence, request_id, result) = match frame {
        WorkerFrame::Result {
            sequence,
            request_id,
            output,
        } => (sequence, request_id, Ok(output)),
        WorkerFrame::Error {
            sequence,
            request_id,
            code,
            message,
        } => (
            sequence,
            request_id,
            Err(InvokeError::Worker(code, message)),
        ),
        WorkerFrame::Ready { .. } => return false,
    };
    if pending
        .get(&sequence)
        .is_none_or(|entry| entry.request_id != request_id)
    {
        return false;
    }
    let entry = pending
        .remove(&sequence)
        .expect("validated worker sequence");
    let _ = entry.reply.send(result);
    true
}

async fn forward_stderr(mut reader: ChildStderr, log: Log, source: String) {
    let mut block = [0; 1024];
    let mut line = Vec::new();
    let mut truncated = false;
    while let Ok(n @ 1..) = reader.read(&mut block).await {
        for &byte in &block[..n] {
            if byte == b'\n' {
                log_worker_line(&log, &source, &line, truncated);
                line.clear();
                truncated = false;
            } else if line.len() < 4096 {
                line.push(byte);
            } else {
                truncated = true;
            }
        }
    }
    if !line.is_empty() {
        log_worker_line(&log, &source, &line, truncated);
    }
}

fn log_worker_line(log: &Log, source: &str, bytes: &[u8], truncated: bool) {
    let line = String::from_utf8_lossy(bytes);
    let msg = line.trim_end_matches('\r');
    let (level, msg) = msg
        .split_once(' ')
        .and_then(|(level, message)| level.parse().ok().map(|level| (level, message)))
        .unwrap_or((Level::Info, msg));
    log.event(
        level,
        format!(
            "{source} {msg}{}",
            if truncated { " [truncated]" } else { "" }
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wrong_request_id_does_not_complete_another_call_and_duplicates_are_ignored() {
        let (reply, mut receiver) = oneshot::channel();
        let mut pending = BTreeMap::from([(
            7,
            Pending {
                request_id: "new".into(),
                reply,
            },
        )]);
        let response = |request_id: &str| WorkerFrame::Result {
            sequence: 7,
            request_id: request_id.into(),
            output: Object::new(),
        };
        assert!(!resolve(&mut pending, response("old")));
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(resolve(&mut pending, response("new")));
        assert!(!resolve(&mut pending, response("new")));
        assert!(matches!(receiver.await, Ok(Ok(_))));
    }
}
