pub mod stream;

use crate::store::{Manifest, Store, valid_identifier};
use crate::tasks::WorkerTasks;
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::{
    Action, CallCode, EncodedFrame, HostFrame, IPC_MAJOR, MAX_ACTIVE_CALLS, Object,
    STREAM_PROTOCOL, StreamError, StreamMethod, TASK_PROTOCOL, TaskError, TaskSnapshot,
    WorkerFrame, read_frame, write_frame,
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
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
const WRITE_LIMIT: Duration = Duration::from_secs(2);
const DRAIN_LIMIT: Duration = Duration::from_secs(12);
const EXIT_LIMIT: Duration = Duration::from_secs(3);
const MAX_TASK_REQUESTS: usize = 16;

#[derive(Clone)]
pub struct Worker {
    pub actions: Arc<Vec<Action>>,
    pub async_actions: Arc<BTreeSet<String>>,
    pub streaming_methods: Arc<Vec<StreamMethod>>,
    sender: mpsc::Sender<CommandToWorker>,
    stream_queue: stream::Queue,
    stream_retired: watch::Sender<bool>,
    alive: Arc<AtomicBool>,
    force: watch::Sender<u64>,
    drain: watch::Sender<Option<Instant>>,
    stopped: watch::Receiver<StopProgress>,
}

#[derive(Clone, Debug)]
enum StopProgress {
    Running,
    Failed(String),
    Exited(StopOutcome),
}

#[derive(Clone, Debug)]
pub enum StopOutcome {
    Graceful,
    Forced,
    Failed(String),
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

struct CommandToWorker {
    request_id: String,
    action: String,
    input: Object,
    task_id: Option<String>,
    reply: oneshot::Sender<Reply>,
}

impl Worker {
    pub async fn launch(
        binary: &Path,
        manifest: &Manifest,
        generation: u64,
        log: Log,
        store: &Store,
        tasks: WorkerTasks,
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
                .env_clear()
                .env("GSM_NODE_STATE_DIRECTORY", store.state_directory());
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
                "GSM_TERMINAL_ACTIVATION",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command
        };
        let guard = store.guard_worker(&manifest.plugin_id, generation)?;
        let started = create().current_dir(dir).spawn();
        #[cfg(windows)]
        let started = match started {
            // CreateProcess 的 cwd 参数有独立的 MAX_PATH 边界。错误 267 表示尚未创建子进程，此时才改用继承的启动目录。
            Err(error) if error.raw_os_error() == Some(267) && dir.is_dir() => {
                create().env("GSM_WORKER_DIRECTORY", dir).spawn()
            }
            result => result,
        };
        let mut child = match started {
            Ok(child) => child,
            Err(error) => {
                if let Err(cleanup) = guard.confirm_exit() {
                    log.warn(format!(
                        "{source} could not clear launch guard: {cleanup:#}"
                    ));
                }
                return Err(error).with_context(|| format!("start {source}"));
            }
        };
        let mut writer = child.stdin.take().context("missing worker stdin")?;
        let mut reader = child.stdout.take().context("missing worker stdout")?;
        let stderr = child.stderr.take().context("missing worker stderr")?;
        let stderr_task = tokio::spawn(forward_stderr(stderr, log.clone(), source.clone()));
        let handshake = timeout(HANDSHAKE_LIMIT, async {
            write_frame(
                &mut writer,
                &HostFrame::Hello {
                    ipc_major: IPC_MAJOR,
                    task_protocol: TASK_PROTOCOL,
                    stream_protocol: STREAM_PROTOCOL,
                },
            )
            .await?;
            match read_frame(&mut reader).await? {
                Some(WorkerFrame::Ready {
                    ipc_major,
                    plugin_id,
                    version,
                    actions,
                    async_actions,
                    streaming_methods,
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
                    let async_names: BTreeSet<_> = async_actions.iter().cloned().collect();
                    ensure!(
                        async_names.len() == async_actions.len()
                            && async_names.iter().all(|name| names.contains(name.as_str())),
                        "插件异步动作必须是动作目录中不重复的子集"
                    );
                    let stream_paths: BTreeSet<_> = streaming_methods
                        .iter()
                        .map(|method| method.path())
                        .collect();
                    ensure!(
                        stream_paths.len() == streaming_methods.len(),
                        "插件重复声明流方法"
                    );
                    Ok((actions, async_names, streaming_methods))
                }
                Some(WorkerFrame::StartupFailed { message }) => {
                    bail!("worker on_start failed: {message}")
                }
                _ => bail!("worker did not send ready"),
            }
        })
        .await
        .context("worker handshake timed out")
        .and_then(|result| result);
        let (actions, async_actions, streaming_methods) = match handshake {
            Ok(actions) => actions,
            Err(error) => {
                let killed = timeout(EXIT_LIMIT, child.kill()).await;
                stderr_task.abort();
                if killed.is_ok_and(|result| result.is_ok()) {
                    log.warn(format!("{source} failed candidate reclaimed; graceful hook completion not confirmed"));
                    if let Err(cleanup) = guard.confirm_exit() {
                        log.warn(format!(
                            "{source} could not clear launch guard: {cleanup:#}"
                        ));
                    }
                } else {
                    return Err(error).with_context(|| {
                        format!("handshake {source}; candidate exit not confirmed")
                    });
                }
                return Err(error).with_context(|| format!("handshake {source}"));
            }
        };
        let (sender, commands) = mpsc::channel(MAX_ACTIVE_CALLS);
        let (stream_queue, stream_commands) = stream::Queue::channel();
        let (stream_retired, stream_retirement) = watch::channel(false);
        let (completion, stopped) = watch::channel(StopProgress::Running);
        let (force, forcing) = watch::channel(0);
        let (drain, draining) = watch::channel(None);
        let alive = Arc::new(AtomicBool::new(true));
        let actor_alive = alive.clone();
        let log_cleanup = log.clone();
        let source_cleanup = source.clone();
        tokio::spawn(async move {
            let (tx, frames) = mpsc::channel(MAX_ACTIVE_CALLS);
            let read_task = tokio::spawn(read_replies(reader, tx));
            let outcome = Actor {
                child,
                writer,
                commands,
                frames,
                streams: stream::Streams::default(),
                stream_commands,
                log,
                source,
                pending: BTreeMap::new(),
                tasks,
            }
            .run(
                forcing,
                draining,
                stream_retirement,
                &completion,
                &actor_alive,
            )
            .await;
            read_task.abort();
            stderr_task.abort();
            if let Some(outcome) = outcome {
                if let Err(cleanup) = guard.confirm_exit() {
                    log_cleanup.warn(format!(
                        "{source_cleanup} could not clear launch guard: {cleanup:#}"
                    ));
                }
                let _ = completion.send(StopProgress::Exited(outcome));
            }
        });
        Ok(Self {
            actions: Arc::new(actions),
            async_actions: Arc::new(async_actions),
            streaming_methods: Arc::new(streaming_methods),
            stream_queue,
            stream_retired,
            sender,
            alive,
            force,
            drain,
            stopped,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.sender.is_closed()
    }

    pub fn open_stream(
        &self,
        method: StreamMethod,
        payload: Vec<u8>,
    ) -> std::result::Result<stream::PendingOpen, StreamError> {
        if !self.is_alive()
            || *self.stream_retired.borrow()
            || !self.streaming_methods.contains(&method)
        {
            return Err(stream::unavailable());
        }
        self.stream_queue.open(method, payload)
    }

    pub fn retire_streams(&self) {
        self.stream_retired
            .send_if_modified(|retired| !std::mem::replace(retired, true));
    }

    pub fn enqueue(
        &self,
        request_id: String,
        action: String,
        input: Object,
    ) -> std::result::Result<oneshot::Receiver<Reply>, InvokeError> {
        self.enqueue_call(request_id, action, input, None)
    }

    pub fn enqueue_task(
        &self,
        request_id: String,
        action: String,
        input: Object,
        task_id: String,
    ) -> std::result::Result<oneshot::Receiver<Reply>, InvokeError> {
        self.enqueue_call(request_id, action, input, Some(task_id))
    }

    fn enqueue_call(
        &self,
        request_id: String,
        action: String,
        input: Object,
        task_id: Option<String>,
    ) -> std::result::Result<oneshot::Receiver<Reply>, InvokeError> {
        if !self.is_alive() {
            return Err(InvokeError::Unavailable);
        }
        let (reply, receiver) = oneshot::channel();
        self.sender
            .try_send(CommandToWorker {
                request_id,
                action,
                input,
                task_id,
                reply,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => InvokeError::Busy,
                mpsc::error::TrySendError::Closed(_) => InvokeError::Unavailable,
            })?;
        Ok(receiver)
    }

    pub fn exited(&self) -> bool {
        matches!(*self.stopped.borrow(), StopProgress::Exited(_))
    }

    pub fn problem(&self) -> Option<String> {
        match &*self.stopped.borrow() {
            StopProgress::Failed(error) | StopProgress::Exited(StopOutcome::Failed(error)) => {
                Some(error.clone())
            }
            _ => None,
        }
    }

    pub async fn drain(&self) -> Result<StopOutcome> {
        self.retire_streams();
        let mut stopped = self.stopped.clone();
        // 撤路由后启动排空时钟；不让已满调用队列推迟该时钟。
        self.drain.send_if_modified(|deadline| {
            if deadline.is_some() {
                return false;
            }
            *deadline = Some(Instant::now() + DRAIN_LIMIT);
            true
        });
        let progress = stopped
            .wait_for(|status| !matches!(status, StopProgress::Running))
            .await
            .context("worker supervisor vanished without confirming exit")?;
        match &*progress {
            StopProgress::Exited(StopOutcome::Failed(error)) | StopProgress::Failed(error) => {
                bail!("{error}")
            }
            StopProgress::Exited(outcome) => Ok(outcome.clone()),
            StopProgress::Running => unreachable!(),
        }
    }

    pub async fn wait_for_exit(&self) -> Result<StopOutcome> {
        let mut stopped = self.stopped.clone();
        let progress = stopped
            .wait_for(|status| matches!(status, StopProgress::Exited(_)))
            .await
            .context("worker supervisor vanished without confirming exit")?;
        match &*progress {
            StopProgress::Exited(outcome) => Ok(outcome.clone()),
            _ => unreachable!(),
        }
    }

    pub async fn force_stop(&self) -> Result<StopOutcome> {
        self.force
            .send_modify(|request| *request = request.wrapping_add(1));
        timeout(EXIT_LIMIT, self.wait_for_exit())
            .await
            .context("forced stop has not confirmed worker exit")?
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
    streams: stream::Streams,
    stream_commands: mpsc::Receiver<stream::Command>,
    log: Log,
    source: String,
    pending: BTreeMap<u64, Pending>,
    tasks: WorkerTasks,
}

impl Actor {
    async fn run(
        mut self,
        mut force: watch::Receiver<u64>,
        draining: watch::Receiver<Option<Instant>>,
        stream_retirement: watch::Receiver<bool>,
        progress: &watch::Sender<StopProgress>,
        alive: &AtomicBool,
    ) -> Option<StopOutcome> {
        // 独立信号可抢占排空、写入及钩子等待；只操作本 Actor 所拥有的子进程。
        let result = tokio::select! {
            biased;
            _ = force.changed() => None,
            result = self.dispatch(draining, stream_retirement) => Some(result),
        };
        alive.store(false, Ordering::Release);
        self.streams = stream::Streams::default();
        self.stream_commands.close();
        while self.stream_commands.try_recv().is_ok() {}
        for (_, pending) in std::mem::take(&mut self.pending) {
            let _ = pending.reply.send(Err(InvokeError::Unknown));
        }
        // 队列里未写给 Worker 的调用确定没有执行。
        self.commands.close();
        while let Ok(CommandToWorker { reply, .. }) = self.commands.try_recv() {
            let _ = reply.send(Err(InvokeError::Unavailable));
        }
        let mut wants_force = result.is_none();
        let mut error = match result {
            Some(Ok(())) => return Some(StopOutcome::Graceful),
            Some(Err(error)) => format!("{error:#}"),
            None => "forced stop was requested".into(),
        };
        loop {
            if wants_force {
                match self.child.start_kill() {
                    Ok(()) => match timeout(EXIT_LIMIT, self.child.wait()).await {
                        Ok(Ok(_)) => {
                            self.log
                                .warn(format!("{} forced stop confirmed", self.source));
                            return Some(StopOutcome::Forced);
                        }
                        Ok(Err(failure)) => {
                            error = format!("forced stop could not confirm exit: {failure}")
                        }
                        Err(_) => error = "forced stop timed out waiting for exit".into(),
                    },
                    Err(failure) => error = format!("could not terminate worker: {failure}"),
                }
            }
            if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                return Some(StopOutcome::Failed(error));
            }
            self.log
                .warn(format!("{} stopping not confirmed: {error}", self.source));
            let _ = progress.send(StopProgress::Failed(error.clone()));
            match tokio::select! {
                request = force.changed() => Some(request),
                status = self.child.wait() => {
                    if status.is_ok() { return Some(StopOutcome::Failed(error)); }
                    // 保留所有权，等待后续强停；不把 IO 错误当成进程已退出。
                    Some(force.changed().await)
                }
            } {
                Some(Ok(())) => wants_force = true,
                _ => {
                    // 所有控制句柄均已销毁时只做有界兜底回收。
                    return if timeout(EXIT_LIMIT, self.child.kill())
                        .await
                        .is_ok_and(|r| r.is_ok())
                    {
                        Some(StopOutcome::Forced)
                    } else {
                        // Child 仍保留 kill_on_drop，但未观察到退出，不能清除持久守卫。
                        None
                    };
                }
            }
        }
    }

    async fn wait_for_shutdown(&mut self) -> Result<()> {
        let mut failure = None;
        // 即使 wait 先返回也读取尾帧，避免短生命周期被误报为钩子成功。
        let (status, ()) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(self.child.wait().await?) },
            async {
                while let Some(frame) = self.frames.recv().await {
                    if let WorkerFrame::ShutdownFailed { message } = frame? {
                        failure = Some(message);
                    }
                }
                Ok::<_, anyhow::Error>(())
            }
        )?;
        if let Some(message) = failure {
            bail!("worker on_stop failed: {message}");
        }
        ensure!(status.success(), "worker shutdown exited with {status}");
        Ok(())
    }

    async fn send_task_reply(
        &mut self,
        sequence: u64,
        result: std::result::Result<TaskSnapshot, TaskError>,
    ) -> Result<()> {
        timeout(
            WRITE_LIMIT,
            write_frame(&mut self.writer, &HostFrame::TaskReply { sequence, result }),
        )
        .await
        .context("发送任务 IPC 回执超时")??;
        Ok(())
    }

    async fn dispatch(
        &mut self,
        mut draining: watch::Receiver<Option<Instant>>,
        mut stream_retirement: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut sequence: u64 = 0;
        let mut last_task_request = 0;
        let mut task_replies: JoinSet<(u64, std::result::Result<TaskSnapshot, TaskError>)> =
            JoinSet::new();
        let mut drain_until = None;
        let mut queue_empty = false;
        let mut streams_closed = false;
        let mut prune = tokio::time::interval(Duration::from_millis(100));
        prune.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if !streams_closed && *stream_retirement.borrow_and_update() {
                streams_closed = true;
                self.stream_commands.close();
                while self.stream_commands.try_recv().is_ok() {}
                self.streams.retire(&mut self.writer).await?;
            }
            if drain_until.is_none() {
                drain_until = *draining.borrow_and_update();
            }
            if let Some(deadline) = drain_until {
                self.commands.close();
                ensure!(
                    Instant::now() < deadline,
                    "in-flight worker calls exceeded drain limit; result unknown"
                );
            }
            if drain_until.is_some()
                && queue_empty
                && self.pending.is_empty()
                && task_replies.is_empty()
            {
                timeout(
                    WRITE_LIMIT,
                    write_frame(&mut self.writer, &HostFrame::Shutdown),
                )
                .await
                .context("sending worker shutdown timed out")?
                .context("send worker shutdown")?;
                timeout(EXIT_LIMIT, self.wait_for_shutdown())
                    .await
                    .context("worker shutdown/on_stop timed out")??;
                self.log.debug(format!("{} worker drained", self.source));
                return Ok(());
            }
            tokio::select! {
                status = self.child.wait() => bail!("worker exited before shutdown ({})", status?),
                frame = self.frames.recv() => {
                    let result = frame.context("worker response stream closed")??;
                    match result {
                        WorkerFrame::StreamEvent { stream_id, payload } => {
                            self.streams.output(&mut self.writer, stream_id, payload).await?;
                        }
                        WorkerFrame::StreamClosed { stream_id, error } => {
                            self.streams.finish(stream_id, error);
                        }
                        WorkerFrame::TaskRequest { sequence, request } => {
                            ensure!(sequence > last_task_request, "插件任务 IPC 请求序号重复或回退");
                            last_task_request = sequence;
                            if task_replies.len() >= MAX_TASK_REQUESTS {
                                self.send_task_reply(sequence, Err(crate::tasks::error(
                                    gsm_plugin_sdk::TaskErrorCode::ResourceExhausted, "并发任务状态请求已达上限"
                                ))).await?;
                            } else {
                                let tasks = self.tasks.clone();
                                task_replies.spawn(async move { (sequence, tasks.handle(request).await) });
                            }
                        }
                        other => if !resolve(&mut self.pending, other) {
                            self.log.warn(format!("{} discarded mismatched or duplicate worker reply", self.source));
                        },
                    }
                }
                finished = task_replies.join_next(), if !task_replies.is_empty() => {
                    let (sequence, result) = finished.context("missing task IPC result")??;
                    self.send_task_reply(sequence, result).await?;
                }
                _ = draining.changed(), if drain_until.is_none() => (),
                _ = stream_retirement.changed(), if !streams_closed => (),
                _ = prune.tick(), if !streams_closed && !self.streams.is_empty() => {
                    self.streams.prune(&mut self.writer).await?;
                }
                command = self.stream_commands.recv(), if !streams_closed => match command {
                    Some(command) if !*stream_retirement.borrow() => {
                        self.streams.dispatch(&mut self.writer, command).await?;
                    }
                    Some(_) => (),
                    None => {
                        streams_closed = true;
                        self.streams.retire(&mut self.writer).await?;
                    }
                },
                command = self.commands.recv(), if !queue_empty => match command {
                    Some(CommandToWorker { request_id, action, input, task_id, reply }) => {
                        if reply.is_closed() { continue; }
                        if self.pending.len() >= MAX_ACTIVE_CALLS {
                            let _ = reply.send(Err(InvokeError::Busy));
                            continue;
                        }
                        sequence = sequence.checked_add(1).context("worker sequence exhausted")?;
                        let frame = HostFrame::Call {sequence, request_id: request_id.clone(), action, input, task_id};
                        let Ok(frame) = EncodedFrame::new(&frame) else {
                            let _ = reply.send(Err(InvokeError::Worker(CallCode::ResourceExhausted, "input exceeds IPC frame limit; call not dispatched".into())));
                            continue;
                        };
                        self.log.debug(format!("{} request_id={request_id} dispatch", self.source));
                        self.pending.insert(sequence, Pending {request_id, reply});
                        timeout(WRITE_LIMIT, frame.write(&mut self.writer)).await.context("worker IPC write timed out")??;
                    }
                    None => {
                        queue_empty = true;
                        drain_until.get_or_insert_with(|| Instant::now() + DRAIN_LIMIT);
                    },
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
        WorkerFrame::Ready { .. }
        | WorkerFrame::StartupFailed { .. }
        | WorkerFrame::ShutdownFailed { .. }
        | WorkerFrame::StreamEvent { .. }
        | WorkerFrame::StreamClosed { .. }
        | WorkerFrame::TaskRequest { .. } => return false,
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
