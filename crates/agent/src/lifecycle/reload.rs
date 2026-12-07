use super::{Change, Runtime, Status, dependencies};
use crate::store::check_compatibility;
use anyhow::{Context, Result, ensure};
use std::sync::Arc;

impl Runtime {
    pub(super) async fn reload_plugin(
        self: &Arc<Self>,
        id: &str,
        private_config: bool,
    ) -> Result<Status> {
        let custom = {
            let mut visible = self.visible.write().unwrap();
            let item = visible
                .snapshot
                .plugins
                .get(id)
                .with_context(|| format!("插件 {id} 未安装"))?;
            ensure!(!item.uninstall_pending, "插件 {id} 待卸载，不能重载");
            ensure!(item.enabled, "插件 {id} 已禁用；请先启用");
            check_compatibility(&item.active.manifest)?;
            let graph = dependencies::graph(&visible.snapshot);
            dependencies::edges(&graph, graph[id])?;
            dependencies::require_ready(graph[id], |dep| visible.is_ready(dep))?;
            let custom = visible
                .current
                .get(id)
                .filter(|entry| entry.worker.is_alive() && entry.worker.supports_reload())
                .cloned();
            if custom.is_none() {
                // 在撤路由前完成原有的启用前置校验。依赖方保持原代次。
                dependencies::validate(&graph)?;
                visible.retire(id);
            }
            custom
        };
        if let Some(entry) = custom {
            entry.worker.run_reload().await?;
            self.log.info(format!(
                "plugin={id} generation={} reloaded in place",
                entry.number
            ));
            return Ok(self.status());
        }

        self.routing_changed.notify_waiters();
        if let Err(error) = self.stop_interactive(id).await {
            let error = error.context(format!("插件 {id} 的旧 Worker 未正常停止，未启动新代次"));
            self.set_problem(id, &error);
            return Err(error);
        }
        match self
            .apply_change(
                Change::SetEnabled {
                    id: id.to_owned(),
                    enabled: true,
                },
                private_config,
            )
            .await
        {
            Ok(status) => Ok(status),
            Err(error) => {
                let error = error.context(format!("插件 {id} 已无旧 Worker，但未能重新就绪"));
                self.set_problem(id, &error);
                Err(error)
            }
        }
    }
}
