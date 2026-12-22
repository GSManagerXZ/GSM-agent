pub(crate) mod bridge;
pub mod stream;

use gsm_plugin_sdk::{
    BRIDGE_PROTOCOL, BridgeCapability, TASK_CANCEL_PROTOCOL, TASK_PROGRESS_PROTOCOL,
};

use crate::store::{Package, Store, valid_identifier};
use crate::tasks::{Cancellation, WorkerTasks};
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::{
    Action, CONFIG_PATH_ENV, CallCode, EncodedFrame, HostFrame, IPC_MAJOR, MAX_ACTIVE_CALLS,
    Object, RELOAD_PROTOCOL, STREAM_PROTOCOL, StreamError, StreamMethod, TASK_PROTOCOL, TaskError,
    TaskSnapshot, WorkerFrame, read_frame, write_frame,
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
    pub cooperative_actions: Arc<BTreeSet<String>>,
    pub streaming_methods: Arc<Vec<StreamMethod>>,
    pub config_path: Option<std::path::PathBuf>,
    pub(crate) bridge_endpoint: bridge::Endpoint,
    pub(crate) bridge_imports: Arc<Vec<BridgeCapability>>,
    pub(crate) bridge_exports: Arc<Vec<BridgeCapability>>,
    bridge_hub: bridge::Hub,
    reload: Option<mpsc::Sender<ReloadRequest>>,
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
    Cancelled,
    Unknown,
}

const RELOAD_LIMIT: Duration = Duration::from_secs(8);

#[derive(Debug)]
pub(crate) struct ReloadOutcomeUnknown;

impl std::fmt::Display for ReloadOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("重载结果未知；请刷新插件状态，不要自动重试")
    }
}

type ReloadRequest = oneshot::Sender<Result<()>>;

struct ReloadChannel {
    requests: mpsc::Receiver<ReloadRequest>,
    pending: Option<(u64, ReloadRequest)>,
}

impl ReloadChannel {
    fn complete(&mut self, sequence: u64, error: Option<String>) -> bool {
        if !self
            .pending
            .as_ref()
            .is_some_and(|(expected, _)| *expected == sequence)
        {
            return false;
        }
        let (_, reply) = self.pending.take().expect("matched reload sequence");
        let result = match error {
            Some(message) if message == "插件重载超时" => {
                Err(anyhow::anyhow!("插件重载超时").context(ReloadOutcomeUnknown))
            }
            Some(message) => Err(anyhow::anyhow!("插件重载失败：{message}")),
            None => Ok(()),
        };
        let _ = reply.send(result);
        true
    }
}

type Reply = std::result::Result<Object, InvokeError>;
struct Pending {
    request_id: String,
    reply: oneshot::Sender<Reply>,
    _progress: Option<crate::tasks::ProgressOwner>,
    cancellation: Option<Cancellation>,
    cancel_sent: bool,
}

struct CommandToWorker {
    request_id: String,
    action: String,
    input: Object,
    task_id: Option<String>,
    cancellation: Option<Cancellation>,
    reply: oneshot::Sender<Reply>,
}

impl Worker {
    pub async fn launch(
        binary: &Path,
        package: &Package,
        generation: u64,
        log: Log,
        store: &Store,
        tasks: WorkerTasks,
        boot_id: &str,
    ) -> Result<Self> {
        let manifest = &package.manifest;
        let source = format!("plugin={} generation={generation}", manifest.plugin_id);
        let dir = binary.parent().context("worker directory missing")?;
        let config_path = std::path::absolute(store.plugin_config_path(&manifest.plugin_id))?;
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
                .env("GSM_NODE_STATE_DIRECTORY", store.state_directory())
                .env(CONFIG_PATH_ENV, &config_path)
                .env("GSM_AGENT_BOOT_ID", boot_id);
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
            #[cfg(target_os = "linux")]
            if std::env::var("GSM_TERMINAL_ACTIVATION").as_deref() == Ok("container") {
                // 旧原生 Worker 会把陌生值当成开发模式。让它要求正式登记而非直起；
                // 新 Worker 单独识别受管容器激活，不使用 systemd。
                command
                    .env("GSM_TERMINAL_ACTIVATION", "systemd")
                    .env("GSM_CONTAINER_ACTIVATION", "1");
                for key in ["GSM_CONTAINER_JDK_ROOT", "GSM_CONTAINER_STEAMCMD_DIRECTORY"] {
                    if let Some(dir) = std::env::var_os(key) {
                        command.env(key, dir);
                    }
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
        #[cfg(target_os = "linux")]
        if let Err(error) = guard.record_identity(store, package, generation, binary, &child) {
            // 保持旧版 Worker 的启动行为；未写入有效证据时，异常退出后的退役仍拒绝清理。
            log.warn(format!("{source} 无法记录 Worker 进程身份：{error:#}"));
        }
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
                    reload_protocol: RELOAD_PROTOCOL,
                    bridge_protocol: BRIDGE_PROTOCOL,
                    task_progress_protocol: TASK_PROGRESS_PROTOCOL,
                    task_cancel_protocol: TASK_CANCEL_PROTOCOL,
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
                    cooperative_actions,
                    streaming_methods,
                    reload_protocol,
                    has_config,
                    bridge_protocol,
                    task_progress_protocol,
                    imports,
                    exports,
                }) => {
                    ensure!(
                        ipc_major == IPC_MAJOR
                            && plugin_id == manifest.plugin_id
                            && version == manifest.version,
                        "worker identity or IPC version does not match package"
                    );
                    ensure!(
                        bridge_protocol == 0 || bridge_protocol == BRIDGE_PROTOCOL,
                        "不支持的 Worker 桥接协议"
                    );
                    ensure!(
                        task_progress_protocol == 0
                            || task_progress_protocol == TASK_PROGRESS_PROTOCOL,
                        "不支持的 Worker 任务进度协议"
                    );
                    ensure!(
                        bridge_protocol != 0 || (imports.is_empty() && exports.is_empty()),
                        "Worker 未协商桥接协议却声明桥接能力"
                    );
                    bridge::validate_catalog(&imports, None)?;
                    bridge::validate_catalog(&exports, Some(&manifest.plugin_id))?;
                    let names: BTreeSet<_> =
                        actions.iter().map(|action| action.name.as_str()).collect();
                    ensure!(
                        (!actions.is_empty() || !exports.is_empty())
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
                    let cooperative_names: BTreeSet<_> =
                        cooperative_actions.iter().cloned().collect();
                    ensure!(
                        cooperative_names.len() == cooperative_actions.len()
                            && cooperative_names.is_subset(&async_names),
                        "Worker 协作取消动作必须是不重复的异步动作"
                    );
                    let stream_paths: BTreeSet<_> = streaming_methods
                        .iter()
                        .map(|method| method.path())
                        .collect();
                    ensure!(
                        stream_paths.len() == streaming_methods.len(),
                        "插件重复声明流方法"
                    );
                    ensure!(
                        reload_protocol == 0 || reload_protocol == RELOAD_PROTOCOL,
                        "unsupported Worker reload protocol {reload_protocol}"
                    );
                    Ok((
                        actions,
                        async_names,
                        cooperative_names,
                        streaming_methods,
                        reload_protocol,
                        has_config,
                        bridge_protocol,
                        task_progress_protocol,
                        imports,
                        exports,
                    ))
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
        let (
            actions,
            async_actions,
            cooperative_actions,
            streaming_methods,
            reload_protocol,
            has_config,
            bridge_protocol,
            task_progress_protocol,
            imports,
            exports,
        ) = match handshake {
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
        let (reload, reload_requests) = mpsc::channel(1);
        let (sender, commands) = mpsc::channel(MAX_ACTIVE_CALLS);
        let (stream_queue, stream_commands) = stream::Queue::channel();
        let (stream_retired, stream_retirement) = watch::channel(false);
        let (bridge_endpoint, bridge_frames, bridge_fault) = bridge::Endpoint::new(generation);
        let bridge_hub = tasks.bridge_hub().unwrap_or_default();
        let actor_bridge = bridge_endpoint.clone();
        let actor_hub = bridge_hub.clone();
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
                bridge_endpoint: actor_bridge,
                bridge_hub: actor_hub,
                bridge_frames,
                bridge_fault,
                bridge_enabled: bridge_protocol == BRIDGE_PROTOCOL,
                progress_enabled: task_progress_protocol == TASK_PROGRESS_PROTOCOL,
                log,
                source,
                pending: BTreeMap::new(),
                reload: ReloadChannel {
                    requests: reload_requests,
                    pending: None,
                },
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
            cooperative_actions: Arc::new(cooperative_actions),
            streaming_methods: Arc::new(streaming_methods),
            config_path: has_config.then_some(config_path),
            bridge_endpoint,
            bridge_imports: Arc::new(imports),
            bridge_exports: Arc::new(exports),
            bridge_hub,
            reload: (reload_protocol == RELOAD_PROTOCOL).then_some(reload),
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

    pub fn supports_reload(&self) -> bool {
        self.reload.is_some()
    }

    pub async fn run_reload(&self) -> Result<()> {
        let channel = self.reload.as_ref().context("Worker 未声明原位重载")?;
        let (reply, result) = oneshot::channel();
        channel.try_send(reply).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => anyhow::anyhow!("已有重载请求等待处理"),
            mpsc::error::TrySendError::Closed(_) => anyhow::anyhow!("Worker 已不可用，未派发重载"),
        })?;
        timeout(RELOAD_LIMIT, result)
            .await
            .context(ReloadOutcomeUnknown)?
            .context(ReloadOutcomeUnknown)??;
        if !self.is_alive() {
            return Err(
                anyhow::anyhow!("重载已应答，但 Worker 已不可用").context(ReloadOutcomeUnknown)
            );
        }
        Ok(())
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
        self.bridge_hub.retire(&self.bridge_endpoint);
        self.stream_retired
            .send_if_modified(|retired| !std::mem::replace(retired, true));
    }

    pub fn enqueue(
        &self,
        request_id: String,
        action: String,
        input: Object,
    ) -> std::result::Result<oneshot::Receiver<Reply>, InvokeError> {
        self.enqueue_call(request_id, action, input, None, None)
    }

    pub fn enqueue_task(
        &self,
        request_id: String,
        action: String,
        input: Object,
        task_id: String,
        cancellation: Option<Cancellation>,
    ) -> std::result::Result<oneshot::Receiver<Reply>, InvokeError> {
        self.enqueue_call(request_id, action, input, Some(task_id), cancellation)
    }

    fn enqueue_call(
        &self,
        request_id: String,
        action: String,
        input: Object,
        task_id: Option<String>,
        cancellation: Option<Cancellation>,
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
                cancellation,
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
    bridge_endpoint: bridge::Endpoint,
    bridge_hub: bridge::Hub,
    bridge_frames: mpsc::Receiver<HostFrame>,
    bridge_fault: watch::Receiver<bool>,
    bridge_enabled: bool,
    progress_enabled: bool,
    log: Log,
    source: String,
    pending: BTreeMap<u64, Pending>,
    reload: ReloadChannel,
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
        self.bridge_frames.close();
        self.bridge_hub.retire(&self.bridge_endpoint);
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
        drop(self.reload.pending.take());
        self.reload.requests.close();
        while let Ok(reply) = self.reload.requests.try_recv() {
            let _ = reply.send(Err(anyhow::anyhow!("Worker 已不可用，未派发重载")));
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
        let mut last_bridge_open = 0;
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
                && self.reload.pending.is_none()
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
            let waiting = self.pending.iter().find_map(|(&sequence, entry)| {
                (!entry.cancel_sent)
                    .then_some(entry.cancellation.as_ref())
                    .flatten()
                    .map(|cancel| (sequence, cancel.clone()))
            });
            tokio::select! {
                cancel = wait_for_cancellation(waiting) => {
                    let (sequence, cancel) = cancel;
                    timeout(WRITE_LIMIT, write_frame(&mut self.writer, &HostFrame::TaskCancel {
                        sequence, task_id: cancel.task_id, generation: cancel.generation,
                    })).await.context("发送任务取消信号超时")??;
                    self.pending.get_mut(&sequence).expect("pending cancellation target").cancel_sent = true;
                }
                status = self.child.wait() => bail!("worker exited before shutdown ({})", status?),
                frame = self.frames.recv() => {
                    let result = frame.context("worker response stream closed")??;
                    match result {
                        WorkerFrame::Reloaded { sequence, error } => {
                            if !self.reload.complete(sequence, error) {
                                self.log.warn(format!("{} discarded mismatched or duplicate reload reply", self.source));
                            }
                        }
                        WorkerFrame::StreamEvent { stream_id, payload } => {
                            self.streams.output(&mut self.writer, stream_id, payload).await?;
                        }
                        WorkerFrame::StreamClosed { stream_id, error } => {
                            self.streams.finish(stream_id, error);
                        }
                        WorkerFrame::BridgeOpen { stream_id, provider_id, contract, version, operation, params } => {
                            ensure!(self.bridge_enabled, "收到未协商的 Worker 桥接帧");
                            ensure!(stream_id > last_bridge_open, "Worker 桥接流 ID 重复或回退");
                            last_bridge_open = stream_id;
                            if let Err(error) = self.tasks.open_bridge(&self.bridge_endpoint, stream_id, &provider_id, &contract, version, operation, params) {
                                self.bridge_endpoint.reject(stream_id, error);
                            }
                        }
                        WorkerFrame::BridgePacket { stream_id, side, packet } => {
                            ensure!(self.bridge_enabled, "收到未协商的 Worker 桥接帧");
                            self.bridge_hub.packet(&self.bridge_endpoint, side, stream_id, packet)?;
                        }
                        WorkerFrame::TaskProgress { task_id, progress } => {
                            ensure!(self.progress_enabled, "收到未协商的 Worker 任务进度帧");
                            self.tasks.report_progress(&task_id, progress);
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
                _ = self.bridge_fault.changed(), if self.bridge_enabled => bail!("Worker 桥接发送队列超限"),
                frame = self.bridge_frames.recv(), if self.bridge_enabled => {
                    if let Some(frame) = frame && self.bridge_endpoint.may_deliver(&frame) {
                        timeout(WRITE_LIMIT, write_frame(&mut self.writer, &frame)).await.context("Worker 桥接 IPC 写入超时")??;
                    }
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
                reload = self.reload.requests.recv(), if !self.reload.requests.is_closed() || !self.reload.requests.is_empty() => {
                    if let Some(reply) = reload {
                        if reply.is_closed() { continue; }
                        if drain_until.is_some() {
                            let _ = reply.send(Err(anyhow::anyhow!("Worker 正在停止，未派发重载")));
                        } else if self.reload.pending.is_some() {
                            let _ = reply.send(Err(anyhow::anyhow!("上一次重载尚未收到回执，未执行新重载")));
                        } else {
                            sequence = sequence.checked_add(1).context("worker sequence exhausted")?;
                            self.reload.pending = Some((sequence, reply));
                            timeout(WRITE_LIMIT, write_frame(&mut self.writer, &HostFrame::Reload { sequence }))
                                .await.context("worker reload IPC write timed out")??;
                        }
                    }
                },
                command = self.commands.recv(), if !queue_empty => match command {
                    Some(CommandToWorker { request_id, action, input, task_id, cancellation, reply }) => {
                        if reply.is_closed() { continue; }
                        if cancellation.as_ref().is_some_and(Cancellation::requested) {
                            // 尚未写出调用，确认无需 Worker 清理；存储线程负责原子结束。
                            let _ = reply.send(Err(InvokeError::Unavailable));
                            continue;
                        }
                        if self.pending.len() >= MAX_ACTIVE_CALLS {
                            let _ = reply.send(Err(InvokeError::Busy));
                            continue;
                        }
                        sequence = sequence.checked_add(1).context("worker sequence exhausted")?;
                        let progress = task_id.as_deref().filter(|_| self.progress_enabled).and_then(|id| self.tasks.track_progress(id));
                        let task_generation = cancellation.as_ref().map(|cancel| cancel.generation);
                        let frame = HostFrame::Call {sequence, request_id: request_id.clone(), action, input, task_id, task_generation};
                        let Ok(frame) = EncodedFrame::new(&frame) else {
                            let _ = reply.send(Err(InvokeError::Worker(CallCode::ResourceExhausted, "input exceeds IPC frame limit; call not dispatched".into())));
                            continue;
                        };
                        self.log.debug(format!("{} request_id={request_id} dispatch", self.source));
                        self.pending.insert(sequence, Pending {request_id, reply, _progress: progress, cancellation, cancel_sent: false});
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

async fn wait_for_cancellation(waiting: Option<(u64, Cancellation)>) -> (u64, Cancellation) {
    let Some((sequence, cancel)) = waiting else {
        return std::future::pending().await;
    };
    cancel.wait().await;
    (sequence, cancel)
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
        | WorkerFrame::Reloaded { .. }
        | WorkerFrame::StartupFailed { .. }
        | WorkerFrame::ShutdownFailed { .. }
        | WorkerFrame::StreamEvent { .. }
        | WorkerFrame::StreamClosed { .. }
        | WorkerFrame::TaskRequest { .. }
        | WorkerFrame::TaskProgress { .. }
        | WorkerFrame::BridgeOpen { .. }
        | WorkerFrame::BridgePacket { .. } => return false,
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
    let result = match result {
        Err(InvokeError::Worker(CallCode::Cancelled, _)) if entry.cancel_sent => {
            Err(InvokeError::Cancelled)
        }
        Err(InvokeError::Worker(CallCode::Cancelled, _)) => Err(InvokeError::Unknown),
        other => other,
    };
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
    async fn reload_replies_require_the_pending_sequence_and_do_not_join_call_replies() -> Result<()>
    {
        let (reply, mut receiver) = oneshot::channel();
        let (_sender, requests) = mpsc::channel(1);
        let mut reload = ReloadChannel {
            requests,
            pending: Some((7, reply)),
        };
        assert!(!reload.complete(6, None));
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        let (reply, mut call_reply) = oneshot::channel();
        let mut calls = BTreeMap::from([(
            7,
            Pending {
                request_id: "call".into(),
                reply,
                _progress: None,
                cancellation: None,
                cancel_sent: false,
            },
        )]);
        assert!(!resolve(
            &mut calls,
            WorkerFrame::Reloaded {
                sequence: 7,
                error: None
            }
        ));
        assert!(reload.complete(7, Some("rejected".into())));
        assert!(!reload.complete(7, None));
        assert!(
            receiver
                .await?
                .expect_err("hook rejected")
                .to_string()
                .contains("rejected")
        );
        assert!(matches!(
            call_reply.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_confirmation_requires_the_pending_call_and_sent_signal() {
        for sent in [false, true] {
            let (reply, receiver) = oneshot::channel();
            let cancellation = Cancellation::new("task".into(), 42);
            cancellation.request();
            let mut calls = BTreeMap::from([(
                9,
                Pending {
                    request_id: "request".into(),
                    reply,
                    _progress: None,
                    cancellation: Some(cancellation),
                    cancel_sent: sent,
                },
            )]);
            let cancelled = |sequence, request: &str| WorkerFrame::Error {
                sequence,
                request_id: request.into(),
                code: CallCode::Cancelled,
                message: String::new(),
            };
            assert!(!resolve(&mut calls, cancelled(8, "request")));
            assert!(!resolve(&mut calls, cancelled(9, "another")));
            assert!(resolve(&mut calls, cancelled(9, "request")));
            assert!(!resolve(&mut calls, cancelled(9, "request")));
            assert!(match receiver.await.unwrap() {
                Err(InvokeError::Cancelled) => sent,
                Err(InvokeError::Unknown) => !sent,
                _ => false,
            });
        }
    }

    #[tokio::test]
    async fn wrong_request_id_does_not_complete_another_call_and_duplicates_are_ignored() {
        let (reply, mut receiver) = oneshot::channel();
        let mut pending = BTreeMap::from([(
            7,
            Pending {
                request_id: "new".into(),
                reply,
                _progress: None,
                cancellation: None,
                cancel_sent: false,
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
