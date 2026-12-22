use super::*;
use anyhow::{Context, ensure};

impl Service {
    pub(crate) fn container_drain(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.retiring = true;
        self.changed.notify_all();
    }

    pub(crate) fn container_stop(&self) -> Result<()> {
        // 先封住手动入口、延迟自启和崩溃重启，再等待已占位的操作交还运行句柄。
        self.container_drain();
        let inner = self.inner.lock().unwrap();
        let (inner, _) = self
            .changed
            .wait_timeout_while(inner, STOP_LIMIT, |s| !s.busy.is_empty())
            .unwrap();
        let mut failures = Vec::new();
        let mut targets = Vec::new();
        for (&id, instance) in &inner.data.instances {
            if inner.busy.contains(&id) {
                failures.push(format!("{id} 仍有在途操作，未重复停服"));
            } else if instance.state.busy() {
                match &instance.run {
                    Some(run) if run.state == State::Running => {
                        targets.push((id, run.run_id, run.mode))
                    }
                    _ => failures.push(format!("{id} 原运行未确认，不能按正常退出处理")),
                }
            }
        }
        drop(inner);
        std::thread::scope(|scope| {
            let handles: Vec<_> = targets
                .into_iter()
                .map(|(id, run_id, mode)| {
                    scope.spawn(move || -> Result<()> {
                        // 不写手动停机标记：容器重建时仍应按保存的自启策略处理。
                        let input = (mode == model::Mode::Pty).then_some("\x03");
                        self.stop(id, Lifecycle::StopGracefully, input)
                            .map_err(|e| {
                                anyhow::anyhow!("{id}/{run_id} 正常停服未确认：{}", e.message)
                            })?;
                        let inner = self.inner.lock().unwrap();
                        let run = inner.data.instances[&id]
                            .run
                            .as_ref()
                            .context("停服后缺少运行记录")?;
                        ensure!(
                            run.run_id == run_id
                                && matches!(run.state, State::Stopped | State::Exited)
                                && run.signal != Some(libc::SIGKILL)
                                && !matches!(
                                    run.signal_name.as_deref(),
                                    Some("SIGKILL" | "Killed")
                                )
                                && run.error.is_none(),
                            "{id}/{run_id} 正常退出或状态写盘未确认：{:?}",
                            run.error
                        );
                        Ok(())
                    })
                })
                .collect();
            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => (),
                    Ok(Err(e)) => failures.push(format!("{e:#}")),
                    Err(_) => failures.push("停服核对线程异常退出".into()),
                }
            }
        });
        ensure!(
            failures.is_empty(),
            "容器停服未完成，请核对原运行和存档：{}",
            failures.join("；")
        );
        Ok(())
    }
}
