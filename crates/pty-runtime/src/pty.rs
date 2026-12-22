use crate::model::{CreateSpec, ExitInfo, OutputBuffer, RunInfo, RunRef, RunState};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[cfg(unix)]
#[path = "pty/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "pty/windows.rs"]
mod platform;

const MAX_INPUT_CACHE: usize = 2048;

pub(super) struct PlatformSession {
    pub pid: u32,
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub control: Arc<dyn PlatformControl>,
    pub wait: Box<dyn FnOnce() -> Result<ExitInfo> + Send>,
}

pub(super) trait PlatformControl: Send + Sync {
    fn resize(&self, cols: u16, rows: u16) -> Result<(u16, u16)>;
    fn kill(&self) -> Result<()>;
    #[cfg(unix)]
    fn notify_stop(&self) -> Result<()>;
    fn kill_now(&self) -> Result<()>;
}

/// 私有短时会话；不进入游戏会话注册表，也不保存或转发终端内容。
#[cfg(any(windows, target_os = "linux"))]
pub struct PrivateSession {
    reader: Option<Box<dyn Read + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    control: Arc<dyn PlatformControl>,
    wait: Option<Box<dyn FnOnce() -> Result<ExitInfo> + Send>>,
}

#[cfg(any(windows, target_os = "linux"))]
impl PrivateSession {
    pub fn spawn(
        spec: &CreateSpec,
        environment: &std::collections::BTreeMap<String, std::ffi::OsString>,
    ) -> Result<Self> {
        let platform = platform::spawn_private(spec, environment)?;
        Ok(Self {
            reader: Some(platform.reader),
            writer: Some(platform.writer),
            control: platform.control,
            wait: Some(platform.wait),
        })
    }

    pub fn take_reader(&mut self) -> Option<Box<dyn Read + Send>> {
        self.reader.take()
    }

    pub fn take_writer(&mut self) -> Option<Box<dyn Write + Send>> {
        self.writer.take()
    }

    pub fn take_waiter(&mut self) -> Option<Box<dyn FnOnce() -> Result<ExitInfo> + Send>> {
        self.wait.take()
    }

    pub fn terminate(&self) -> Result<()> {
        self.control.kill_now()
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Drop for PrivateSession {
    fn drop(&mut self) {
        // 等待方可能仍持有 Job；必须主动终止，不能仅靠最后一个句柄析构。
        let _ = self.terminate();
        self.writer.take();
        self.reader.take();
    }
}

pub struct Session {
    info: Mutex<RunInfo>,
    pid: u32,
    wait_error: Mutex<Option<String>>,
    output: Mutex<OutputBuffer>,
    writer: SyncSender<Vec<u8>>,
    control: Arc<dyn PlatformControl>,
    accepted_inputs: Mutex<HashMap<Uuid, ([u8; 32], usize)>>,
    input_order: Mutex<VecDeque<Uuid>>,
    subscriptions: Mutex<HashMap<Uuid, (Instant, Option<(u16, u16)>)>>,
    resize_gate: Mutex<()>,
    output_closed: AtomicBool,
    output_drain_unavailable: AtomicBool,
    writer_error: Arc<Mutex<Option<String>>>,
}

impl Session {
    pub fn spawn(spec: &CreateSpec) -> Result<Arc<Self>> {
        Self::spawn_bound(spec, RunRef::new(Uuid::new_v4()))
    }

    /// 使用调用方已分配的运行标识，不重写提供方、实例或代次。
    pub fn spawn_bound(spec: &CreateSpec, run: RunRef) -> Result<Arc<Self>> {
        Self::spawn_bound_with_env(spec, run, &[])
    }

    #[cfg(windows)]
    pub fn inherited_environment(
        overrides: &[(&str, &std::ffi::OsStr)],
    ) -> Result<Option<Vec<u16>>> {
        platform::inherited_environment(overrides)
    }

    /// 只覆盖本次子进程的环境；不改变 Runner 或其它会话的变量。
    pub fn spawn_bound_with_env(
        spec: &CreateSpec,
        run: RunRef,
        overrides: &[(&str, &std::ffi::OsStr)],
    ) -> Result<Arc<Self>> {
        Self::start(spec, run, || platform::spawn(spec, overrides))
    }

    /// 仅用于短命测试子进程：沿用私有 ConPTY 继承外层测试 Job，不模拟独立 Runner。
    #[cfg(all(windows, feature = "test-util"))]
    pub fn spawn_test_child(spec: &CreateSpec, run: RunRef) -> Result<Arc<Self>> {
        Self::start(spec, run, || {
            platform::spawn_private(spec, &Default::default())
        })
    }

    fn start(
        spec: &CreateSpec,
        run: RunRef,
        spawn: impl FnOnce() -> Result<PlatformSession>,
    ) -> Result<Arc<Self>> {
        spec.validate()?;
        let started_at_unix_ms =
            u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
                .context("PTY 启动时间超出可表示范围")?;
        let platform = spawn()?;
        let (write_tx, write_rx) = mpsc::sync_channel(64);
        let info = RunInfo {
            run,
            operation_key: spec.operation_key,
            program: spec.program.clone(),
            started_at_unix_ms,
            cols: spec.cols,
            rows: spec.rows,
            state: RunState::Running,
            exit: None,
        };
        let session = Arc::new(Self {
            info: Mutex::new(info),
            pid: platform.pid,
            wait_error: Mutex::new(None),
            output: Mutex::new(OutputBuffer::default()),
            writer: write_tx,
            control: Arc::clone(&platform.control),
            accepted_inputs: Mutex::new(HashMap::new()),
            input_order: Mutex::new(VecDeque::new()),
            subscriptions: Mutex::new(HashMap::new()),
            resize_gate: Mutex::new(()),
            output_closed: AtomicBool::new(false),
            output_drain_unavailable: AtomicBool::new(false),
            writer_error: Arc::new(Mutex::new(None)),
        });
        Self::start_pumps(
            &session,
            platform.reader,
            write_rx,
            platform.writer,
            platform.wait,
        );
        Ok(session)
    }

    fn start_pumps(
        session: &Arc<Self>,
        mut reader: Box<dyn Read + Send>,
        write_rx: mpsc::Receiver<Vec<u8>>,
        mut writer: Box<dyn Write + Send>,
        wait: Box<dyn FnOnce() -> Result<ExitInfo> + Send>,
    ) {
        let writer_error = Arc::clone(&session.writer_error);
        thread::Builder::new()
            .name("pty-input-pump".into())
            .spawn(move || {
                while let Ok(bytes) = write_rx.recv() {
                    if let Err(error) = writer.write_all(&bytes).and_then(|_| writer.flush()) {
                        *writer_error
                            .lock()
                            .unwrap_or_else(|failure| failure.into_inner()) =
                            Some(error.to_string());
                        break;
                    }
                }
            })
            .expect("failed to create PTY input thread");

        let read_session = Arc::clone(session);
        thread::Builder::new()
            .name("pty-output-pump".into())
            .spawn(move || {
                let mut buffer = vec![0; crate::model::OUTPUT_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            read_session
                                .output
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .append(buffer[..count].to_vec());
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_error) => {
                            read_session
                                .output_drain_unavailable
                                .store(true, Ordering::Release);
                            break;
                        }
                    }
                }
                if read_session
                    .output_drain_unavailable
                    .load(Ordering::Acquire)
                {
                    return;
                }
                read_session.output_closed.store(true, Ordering::Release);
            })
            .expect("failed to create PTY reader thread");

        let wait_session = Arc::clone(session);
        thread::Builder::new()
            .name("pty-child-watch".into())
            .spawn(move || {
                let result = wait();
                {
                    let mut info = wait_session
                        .info
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let stopped = info.state == RunState::Stopping;
                    info.state = if stopped {
                        RunState::Stopped
                    } else {
                        RunState::Exited
                    };
                    info.exit = Some(match result {
                        Ok(exit) => ExitInfo { stopped, ..exit },
                        Err(error) => {
                            eprintln!("ERROR terminal-pty session wait failed: {error:#}");
                            *wait_session
                                .wait_error
                                .lock()
                                .unwrap_or_else(|failure| failure.into_inner()) =
                                Some(format!("{error:#}"));
                            ExitInfo {
                                code: None,
                                signal: None,
                                stopped,
                            }
                        }
                    });
                }
                let drain_deadline = Instant::now() + Duration::from_secs(5);
                while !wait_session.output_closed.load(Ordering::Acquire)
                    && !wait_session
                        .output_drain_unavailable
                        .load(Ordering::Acquire)
                    && Instant::now() < drain_deadline
                {
                    thread::sleep(Duration::from_millis(2));
                }
                if !wait_session.output_closed.load(Ordering::Acquire) {
                    wait_session
                        .output_drain_unavailable
                        .store(true, Ordering::Release);
                }
            })
            .expect("failed to create PTY watcher thread");
    }

    pub fn info(&self) -> RunInfo {
        self.info
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 返回启动时取得的真实子进程 PID，仅用于观测，不用于认领或停止进程。
    pub fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    /// 返回系统等待或清理失败的原因；读取终态后调用可区分正常退出和结果未知。
    pub fn wait_error(&self) -> Option<String> {
        self.wait_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn is_live(&self) -> bool {
        self.info().state.is_live() || (!self.output_drained() && !self.output_drain_unavailable())
    }

    pub fn output_after(
        &self,
        after_seq: u64,
        max_bytes: usize,
    ) -> (u64, u64, bool, Vec<crate::model::OutputChunk>) {
        self.output
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .read_after(after_seq, max_bytes)
    }

    pub fn subscribe(&self, subscription_id: Uuid, after_seq: u64) -> Result<(u64, u64, bool)> {
        if self.info().state != RunState::Running && self.output_drained() {
            bail!("run is not active");
        }
        Ok(self.subscribe_retained(subscription_id, after_seq))
    }

    /// 仅供允许回看已结束运行的调用方使用；订阅本身不授予控制权限。
    pub fn subscribe_retained(&self, subscription_id: Uuid, after_seq: u64) -> (u64, u64, bool) {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Self::expire_subscriptions(&mut subscriptions);
        subscriptions
            .entry(subscription_id)
            .or_insert((Instant::now(), None))
            .0 = Instant::now();
        let (first, next, gap, _) = self.output_after(after_seq, 0);
        (first, next, gap)
    }

    pub fn keep_alive(&self, subscription_id: Uuid) -> Result<()> {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Self::expire_subscriptions(&mut subscriptions);
        let entry = subscriptions
            .get_mut(&subscription_id)
            .context("subscription is missing or expired")?;
        entry.0 = Instant::now();
        Ok(())
    }

    pub fn detach(&self, subscription_id: Uuid) -> Result<()> {
        let _gate = self
            .resize_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let effective_size = {
            let mut subscriptions = self
                .subscriptions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            Self::expire_subscriptions(&mut subscriptions);
            if subscriptions.remove(&subscription_id).is_none() {
                bail!("subscription is missing or expired");
            }
            subscriptions
                .values()
                .filter_map(|(_, size)| *size)
                .reduce(|left, right| (left.0.min(right.0), left.1.min(right.1)))
        };
        if let Some((cols, rows)) = effective_size
            && self.info().state.is_live()
        {
            self.resize(cols, rows)?;
        }
        Ok(())
    }

    pub fn write_input(
        &self,
        subscription_id: Uuid,
        input_id: Uuid,
        bytes: &[u8],
    ) -> Result<usize> {
        if bytes.len() > 64 * 1024 {
            bail!("input exceeds 64 KiB");
        }
        self.keep_alive(subscription_id)?;
        let fingerprint: [u8; 32] = Sha256::digest(bytes).into();
        let mut accepted = self
            .accepted_inputs
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((previous, count)) = accepted.get(&input_id) {
            if previous != &fingerprint {
                bail!("input_id reused with different bytes");
            }
            return Ok(*count);
        }
        if self.info().state != RunState::Running {
            bail!("run is not active");
        }
        if let Some(error) = self
            .writer_error
            .lock()
            .unwrap_or_else(|failure| failure.into_inner())
            .clone()
        {
            bail!("PTY input writer failed: {error}");
        }
        match self.writer.try_send(bytes.to_vec()) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => bail!("PTY input queue is full"),
            Err(TrySendError::Disconnected(_)) => bail!("PTY input writer is unavailable"),
        }
        accepted.insert(input_id, (fingerprint, bytes.len()));
        let mut order = self
            .input_order
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        order.push_back(input_id);
        while order.len() > MAX_INPUT_CACHE {
            if let Some(expired) = order.pop_front() {
                accepted.remove(&expired);
            }
        }
        Ok(bytes.len())
    }

    fn expire_subscriptions(subscriptions: &mut HashMap<Uuid, (Instant, Option<(u16, u16)>)>) {
        subscriptions.retain(|_, (last_seen, _)| {
            last_seen.elapsed() <= Duration::from_secs(crate::model::SUBSCRIPTION_TTL_SECS)
        });
    }

    pub fn has_subscription(&self, subscription_id: Uuid) -> bool {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Self::expire_subscriptions(&mut subscriptions);
        subscriptions.contains_key(&subscription_id)
    }

    pub fn resize_for_subscription(
        &self,
        subscription_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<(u16, u16)> {
        let _gate = self
            .resize_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.keep_alive(subscription_id)?;
        let (effective_cols, effective_rows) = {
            let mut subscriptions = self
                .subscriptions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let entry = subscriptions
                .get_mut(&subscription_id)
                .context("subscription is missing or expired")?;
            entry.1 = Some((cols, rows));
            subscriptions
                .values()
                .filter_map(|(_, size)| *size)
                .reduce(|left, right| (left.0.min(right.0), left.1.min(right.1)))
                .unwrap_or((cols, rows))
        };
        self.resize(effective_cols, effective_rows)
    }

    pub fn output_drained(&self) -> bool {
        self.output_closed.load(Ordering::Acquire)
    }

    pub fn output_drain_unavailable(&self) -> bool {
        self.output_drain_unavailable.load(Ordering::Acquire)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(u16, u16)> {
        if cols == 0 || cols > crate::model::MAX_COLS || rows == 0 || rows > crate::model::MAX_ROWS
        {
            bail!("terminal dimensions are outside the supported range");
        }
        let (cols, rows) = self.control.resize(cols, rows)?;
        let mut info = self.info.lock().unwrap_or_else(|error| error.into_inner());
        info.cols = cols;
        info.rows = rows;
        Ok((cols, rows))
    }

    /// 仅通知应用退出；不等同于退出，也不在请求线程等待。
    pub fn begin_graceful_stop(&self, input: Option<&[u8]>) -> Result<bool> {
        let mut info = self.info.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(info.state, RunState::Running | RunState::Stopping) {
            return Ok(false);
        }
        if let Some(input) = input {
            anyhow::ensure!(
                !input.is_empty() && input.len() <= 4096,
                "正常退出输入须为 1 到 4096 字节"
            );
            self.writer
                .try_send(input.to_vec())
                .map_err(|_| anyhow::anyhow!("原 PTY 输入队列不可用，未送入退出输入"))?;
        } else {
            #[cfg(unix)]
            self.control.notify_stop()?;
            #[cfg(windows)]
            self.writer
                .try_send(vec![3])
                .map_err(|_| anyhow::anyhow!("原 ConPTY 输入队列不可用，未送入 Ctrl+C"))?;
        }
        info.state = RunState::Stopping;
        Ok(true)
    }

    /// 只对该 Session 自己持有的原运行发出强停，由原观察器核实退出。
    pub fn force_stop(&self) -> Result<bool> {
        let mut info = self.info.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(info.state, RunState::Running | RunState::Stopping) {
            return Ok(false);
        }
        self.control.kill_now()?;
        info.state = RunState::Stopping;
        Ok(true)
    }

    pub fn stop(&self) -> Result<bool> {
        let mut info = self.info.lock().unwrap_or_else(|error| error.into_inner());
        if info.state != RunState::Running {
            return Ok(false);
        }
        info.state = RunState::Stopping;
        drop(info);
        self.control.kill()?;
        Ok(true)
    }
}
