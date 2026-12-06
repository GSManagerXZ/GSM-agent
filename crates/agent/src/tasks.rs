mod cancellation;
mod progress;
pub(crate) use cancellation::Cancellation;
mod store;

pub(crate) use progress::{Owner as ProgressOwner, Progress};
pub(crate) use store::{Claimed, Target, TaskStore};

use crate::lifecycle::Runtime;
use crate::package_maintenance::{OWNER as PACKAGES, Packages};
use crate::worker::InvokeError;
use anyhow::{Context, Result};
use gsm_plugin_sdk::{TaskError, TaskErrorCode, TaskRequest, TaskSnapshot, TaskState};
use std::collections::BTreeSet;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

const CONCURRENT_TASKS: usize = 8;
const RECHECK: Duration = Duration::from_millis(250);

pub(crate) fn error(code: TaskErrorCode, message: impl Into<String>) -> TaskError {
    TaskError {
        code,
        message: message.into(),
    }
}

#[derive(Clone)]
pub(crate) struct WorkerTasks {
    runtime: Weak<Runtime>,
    plugin: String,
    generation: u64,
}

impl WorkerTasks {
    pub(crate) fn new(runtime: &Arc<Runtime>, plugin: String, generation: u64) -> Self {
        Self {
            runtime: Arc::downgrade(runtime),
            plugin,
            generation,
        }
    }

    pub(crate) fn bridge_hub(&self) -> Option<crate::worker::bridge::Hub> {
        Some(self.runtime.upgrade()?.bridge_hub())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_bridge(
        &self,
        endpoint: &crate::worker::bridge::Endpoint,
        stream_id: u64,
        provider: &str,
        contract: &str,
        version: u32,
        operation: String,
        params: gsm_plugin_sdk::Object,
    ) -> Result<(), gsm_plugin_sdk::BridgeError> {
        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(crate::worker::bridge::unavailable)?;
        runtime.open_bridge(
            &self.plugin,
            self.generation,
            endpoint,
            stream_id,
            provider,
            contract,
            version,
            operation,
            params,
        )
    }

    pub(crate) fn track_progress(&self, task_id: &str) -> Option<ProgressOwner> {
        self.runtime
            .upgrade()?
            .task_progress
            .track(self.generation, task_id)
    }

    pub(crate) fn report_progress(&self, task_id: &str, sample: gsm_plugin_sdk::TaskProgress) {
        if let Some(runtime) = self.runtime.upgrade() {
            runtime
                .task_progress
                .report(self.generation, task_id, sample);
        }
    }

    pub(crate) async fn handle(&self, request: TaskRequest) -> Result<TaskSnapshot, TaskError> {
        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(|| error(TaskErrorCode::Unavailable, "Agent 已停止"))?;
        match request {
            TaskRequest::Submit {
                action,
                request_id,
                input,
            } => {
                runtime
                    .submit_task(&self.plugin, &action, &request_id, &input, self.generation)
                    .await
            }
            TaskRequest::Get { task_id } => {
                runtime
                    .task_store()
                    .get(task_id, Some(self.plugin.clone()))
                    .await
            }
            TaskRequest::Cancel { task_id } => {
                runtime
                    .task_store()
                    .cancel(task_id, Some(self.plugin.clone()))
                    .await
            }
        }
    }
}

pub(crate) struct Dispatcher {
    stop: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

impl Dispatcher {
    pub(crate) fn start(runtime: Arc<Runtime>, packages: Option<Packages>) -> Self {
        let (stop, signal) = watch::channel(false);
        let handle = tokio::spawn(dispatch(runtime, packages, signal));
        Self { stop, handle }
    }

    pub(crate) fn stop_claiming(&self) {
        self.stop.send_replace(true);
    }

    pub(crate) async fn join(self) -> Result<()> {
        self.handle.await.context("任务调度器异常结束")
    }
}

async fn dispatch(
    runtime: Arc<Runtime>,
    packages: Option<Packages>,
    mut stop: watch::Receiver<bool>,
) {
    let mut active = BTreeSet::new();
    let mut pending = JoinSet::new();
    let mut retry = tokio::time::interval(RECHECK);
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut claim = true;
    let mut stopping = false;
    loop {
        if stopping && pending.is_empty() {
            break;
        }
        if claim && !stopping && !*stop.borrow() && active.len() < CONCURRENT_TASKS {
            let mut targets = runtime.task_targets(&active);
            if let Some(packages) = &packages
                && !active.contains(PACKAGES)
                && packages.can_claim()
            {
                targets.push(Packages::target());
            }
            match runtime.task_store().claim(targets).await {
                Ok(Some(task)) => {
                    let plugin = task.target.plugin_id.clone();
                    let task_id = task.snapshot.task_id.clone();
                    if !*stop.borrow() && plugin == PACKAGES {
                        let packages = packages.as_ref().expect("只有维护提供方可领取任务").clone();
                        active.insert(plugin.clone());
                        pending
                            .spawn(async move { (plugin, task_id, packages.execute(task).await) });
                        continue;
                    }
                    let result = if *stop.borrow() {
                        Err(InvokeError::Unavailable)
                    } else {
                        runtime.enqueue_claimed(task)
                    };
                    match result {
                        Ok(reply) => {
                            active.insert(plugin.clone());
                            pending.spawn(async move {
                                (
                                    plugin,
                                    task_id,
                                    reply.await.unwrap_or(Err(InvokeError::Unknown)).map(Some),
                                )
                            });
                            continue;
                        }
                        Err(InvokeError::Unavailable | InvokeError::Busy) => {
                            if let Err(e) = runtime.task_store().release(task_id.clone()).await {
                                runtime.log_task_error(&task_id, &e);
                            }
                        }
                        Err(_) => unreachable!("enqueue only reports saturation or missing route"),
                    }
                }
                Ok(None) => (),
                Err(e) => runtime.log_task_error("claim", &e),
            }
            claim = false;
        }
        tokio::select! {
            biased;
            changed = stop.changed(), if !stopping => { stopping = changed.is_err() || *stop.borrow(); }
            joined = pending.join_next(), if !pending.is_empty() => {
                match joined.expect("nonempty task waiter set") {
                    Ok((plugin, task_id, Err(InvokeError::Unavailable | InvokeError::Busy))) => {
                        // Worker 明确表示没有写出调用，仍可按原入队顺序派发。
                        if let Err(e) = runtime.task_store().release(task_id.clone()).await {
                            runtime.log_task_error(&task_id, &e);
                        }
                        active.remove(&plugin);
                    }
                    Ok((plugin, _, Ok(None))) => {
                        // 独立执行器跨停机继续处理；任务留在 running，由真实回执结束。
                        active.remove(&plugin);
                        claim = true;
                    }
                    Ok((plugin, task_id, result)) => {
                        let (state, output, message) = match result {
                            Ok(output) => (TaskState::Succeeded, output, None),
                            Err(InvokeError::Cancelled) => (TaskState::Cancelled, None, None),
                            Err(InvokeError::Worker(gsm_plugin_sdk::CallCode::OutcomeUnknown, message)) => {
                                (TaskState::OutcomeUnknown, None, Some(message))
                            }
                            Err(InvokeError::Worker(_, message)) => (TaskState::Failed, None, Some(message)),
                            Err(_) => (TaskState::OutcomeUnknown, None, Some("未收到 Worker 的确定回执，任务不会自动重跑".into())),
                        };
                        // 磁盘故障时不丢弃已拿到的终态，也不再向该插件派发新任务。
                        // 停机仍可退出，留给下次打开数据库保守恢复。
                        let mut result = runtime.task_store().finish(task_id.clone(), state, output.clone(), message.clone()).await;
                        while let Err(e) = result {
                            runtime.log_task_error(&task_id, &e);
                            if *stop.borrow() { break; }
                            tokio::select! {
                                _ = stop.changed() => { stopping = true; break; }
                                _ = tokio::time::sleep(Duration::from_secs(1)) => ()
                            }
                            result = runtime.task_store().finish(task_id.clone(), state, output.clone(), message.clone()).await;
                        }
                        active.remove(&plugin);
                        claim = true;
                    }
                    Err(e) => runtime.log_task_error("wait", &error(TaskErrorCode::Internal, e.to_string())),
                }
            }
            _ = runtime.task_notification(), if !stopping => { claim = true; }
            _ = retry.tick(), if !stopping => { claim = true; }
        }
    }
}
