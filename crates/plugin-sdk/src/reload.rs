use crate::WorkerFrame;
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::{
    task::JoinHandle,
    time::{Duration, Instant, timeout_at},
};

pub const RELOAD_PROTOCOL: u32 = 1;
const BUDGET: Duration = Duration::from_secs(3);
pub(crate) type Publish = Box<dyn FnOnce() + Send>;
pub(crate) type ReloadFuture =
    Pin<Box<dyn Future<Output = anyhow::Result<Option<Publish>>> + Send>>;
pub(crate) type ReloadHook = Arc<dyn Fn() -> ReloadFuture + Send + Sync>;

pub(crate) struct Reloads {
    hook: Option<ReloadHook>,
    active: Option<(u64, JoinHandle<Option<String>>)>,
}

impl Reloads {
    pub(crate) fn new(hook: Option<ReloadHook>) -> Self {
        Self { hook, active: None }
    }

    pub(crate) fn start(&mut self, sequence: u64) -> anyhow::Result<Option<WorkerFrame>> {
        let hook = self
            .hook
            .clone()
            .ok_or_else(|| anyhow::anyhow!("收到未协商的重载帧"))?;
        if let Some((active, _)) = &self.active {
            anyhow::ensure!(*active != sequence, "收到重复的重载序号");
            return Ok(Some(WorkerFrame::Reloaded {
                sequence,
                error: Some("插件重载正在执行".into()),
            }));
        }
        let deadline = Instant::now() + BUDGET;
        self.active = Some((
            sequence,
            tokio::spawn(async move {
                match timeout_at(deadline, async { hook().await }).await {
                    Ok(Ok(publish)) if Instant::now() < deadline => {
                        if let Some(publish) = publish {
                            publish();
                        }
                        None
                    }
                    Ok(Err(error)) if Instant::now() < deadline => Some(error.to_string()),
                    _ => Some("插件重载超时".into()),
                }
            }),
        ));
        Ok(None)
    }

    // 在 select! 中可取消，未选中时保留同一个 JoinHandle。
    pub(crate) async fn next(&mut self) -> WorkerFrame {
        let Some((sequence, work)) = self.active.as_mut() else {
            return std::future::pending().await;
        };
        let error = work
            .await
            .unwrap_or_else(|_| Some("插件重载钩子异常终止".into()));
        let sequence = *sequence;
        self.active = None;
        WorkerFrame::Reloaded { sequence, error }
    }

    pub(crate) async fn shutdown(&mut self) {
        if let Some((_, work)) = self.active.take() {
            work.abort();
            let _ = work.await;
        }
    }
}

impl Drop for Reloads {
    fn drop(&mut self) {
        if let Some((_, work)) = &self.active {
            work.abort();
        }
    }
}
