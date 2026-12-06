use super::Runtime;
use crate::store::valid_identifier;
use crate::tasks::{Claimed, Target, TaskStore, error};
use crate::worker::InvokeError;
use gsm_plugin_sdk::{Object, TaskError, TaskErrorCode, TaskSnapshot};
use std::collections::BTreeSet;
use tokio::sync::oneshot;

impl Runtime {
    pub(crate) fn task_store(&self) -> &TaskStore {
        &self.task_store
    }

    pub(crate) async fn task_notification(&self) {
        tokio::select! {
            _ = self.task_wake.notified() => (),
            _ = self.routing_changed.notified() => (),
        }
    }

    pub(crate) fn log_task_error(&self, operation: &str, failure: &TaskError) {
        self.log.error(format!(
            "任务存储或调度失败（{operation}）：{}",
            failure.message
        ));
    }

    pub(crate) async fn submit_if_async(
        &self,
        plugin: &str,
        action: &str,
        request_id: &str,
        input: &Object,
    ) -> Result<Option<TaskSnapshot>, TaskError> {
        self.submit_task_inner(plugin, action, request_id, input, None)
            .await
    }

    pub(crate) async fn submit_task(
        &self,
        plugin: &str,
        action: &str,
        request_id: &str,
        input: &Object,
        generation: u64,
    ) -> Result<TaskSnapshot, TaskError> {
        self.submit_task_inner(plugin, action, request_id, input, Some(generation))
            .await?
            .ok_or_else(|| error(TaskErrorCode::InvalidArgument, "动作未声明为异步任务"))
    }

    async fn submit_task_inner(
        &self,
        plugin: &str,
        action: &str,
        request_id: &str,
        input: &Object,
        caller: Option<u64>,
    ) -> Result<Option<TaskSnapshot>, TaskError> {
        if ![plugin, action, request_id]
            .into_iter()
            .all(valid_identifier)
        {
            return Err(error(
                TaskErrorCode::InvalidArgument,
                "插件、动作或请求 ID 格式无效",
            ));
        }
        let _submit = self.task_submit.lock().await;
        if let Some(task) = self
            .task_store
            .replay(plugin, action, request_id, input)
            .await?
        {
            return Ok(Some(task));
        }
        let target = {
            let shown = self.visible.read().unwrap();
            if shown.shutting_down {
                return Err(error(
                    TaskErrorCode::Unavailable,
                    "Agent 正在停止，未受理新任务",
                ));
            }
            let active = shown.current.get(plugin).filter(|_| shown.is_ready(plugin));
            if let Some(expected) = caller
                && active.is_none_or(|entry| entry.number != expected)
            {
                return Err(error(
                    TaskErrorCode::Unavailable,
                    "插件代次已退出路由，未受理新任务",
                ));
            }
            active
                .filter(|entry| entry.worker.async_actions.contains(action))
                .map(|entry| {
                    let package = &shown.snapshot.plugins[plugin].active;
                    Target {
                        plugin_id: plugin.into(),
                        digest: package.digest.clone(),
                        version: package.manifest.version.clone(),
                        generation: entry.number,
                        actions: vec![action.into()],
                        cooperative_actions: vec![],
                    }
                })
        };
        let Some(target) = target else {
            return Ok(None);
        };
        let result = self
            .task_store
            .submit(target, action.into(), request_id.into(), input.clone())
            .await?;
        self.task_wake.notify_one();
        Ok(Some(result))
    }

    pub(crate) fn task_targets(&self, busy: &BTreeSet<String>) -> Vec<Target> {
        let shown = self.visible.read().unwrap();
        if shown.shutting_down {
            return Vec::new();
        }
        shown
            .ready_ids()
            .into_iter()
            .filter_map(|id| {
                let entry = shown.current.get(&id)?;
                if busy.contains(&id) || entry.worker.async_actions.is_empty() {
                    return None;
                }
                let package = &shown.snapshot.plugins[&id].active;
                Some(Target {
                    digest: package.digest.clone(),
                    version: package.manifest.version.clone(),
                    plugin_id: id,
                    generation: entry.number,
                    actions: entry.worker.async_actions.iter().cloned().collect(),
                    cooperative_actions: entry.worker.cooperative_actions.iter().cloned().collect(),
                })
            })
            .collect()
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn enqueue_claimed(
        &self,
        task: Claimed,
    ) -> Result<oneshot::Receiver<Result<Object, InvokeError>>, InvokeError> {
        // 数据库事务完成后复核当前路由；不把旧包任务转发到新代次。
        let shown = self.visible.read().unwrap();
        let id = &task.target.plugin_id;
        let entry = shown
            .current
            .get(id)
            .filter(|entry| {
                !shown.shutting_down
                    && entry.number == task.target.generation
                    && shown.is_ready(id)
                    && shown.snapshot.plugins[id].active.digest == task.target.digest
                    && entry.worker.async_actions.contains(&task.snapshot.action)
            })
            .ok_or(InvokeError::Unavailable)?;
        entry.worker.enqueue_task(
            task.snapshot.request_id,
            task.snapshot.action,
            task.input,
            task.snapshot.task_id,
            task.cancellation,
        )
    }
}
