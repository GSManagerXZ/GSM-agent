use super::*;
use crate::{
    install::{Catalog, Image},
    release::Release,
};
use std::collections::BTreeSet;

type Groups = Vec<(Target, Vec<Tunnel>)>;
impl Service {
    pub(super) async fn client_status(&self) -> Result<Value> {
        let catalog = Catalog::load(&self.root)?;
        let ok = match &catalog.active {
            Some(a) => a.available(&self.root).await?,
            None => false,
        };
        ensure!(
            Catalog::load(&self.root)?.active.map(|a| a.instance)
                == catalog.active.as_ref().map(|a| a.instance.clone()),
            "客户端正在切换，请重新读取状态"
        );
        Ok(catalog.receipt(ok))
    }
    fn groups(&self) -> Result<(String, Groups)> {
        self.with(|s| {
            Ok((
                s.node().into(),
                s.targets
                    .keys()
                    .map(|key| Ok((s.target(key)?.1.clone(), s.group(key))))
                    .collect::<Result<_>>()?,
            ))
        })
    }
    async fn uninstall(
        &self,
        mut catalog: Catalog,
        expected: &str,
        ctx: &TaskContext,
    ) -> Result<Value, CallError> {
        if catalog.active.is_none() || expected != catalog.version() {
            return Err(CallError::invalid("卸载基线已变化，请刷新客户端版本"));
        }
        let (_, groups) = self.groups().map_err(failure)?;
        let mut blocked = vec![];
        for (target, rows) in groups {
            let key = &target.target_id;
            let slot = self.slot(key);
            let mut run = slot.lock().await;
            if rows.iter().any(|r| r.enabled || r.deleting) || run.is_some() {
                blocked.extend(
                    rows.iter()
                        .filter(|r| r.enabled || r.deleting)
                        .map(|r| r.mapping.tunnel_id.clone()),
                );
                if run.is_some() {
                    blocked.push(format!("服务端 {key} 仍在运行"));
                }
                continue;
            }
            self.observe(key, &mut run, false, None)
                .await
                .map_err(failure)?;
        }
        if !blocked.is_empty() {
            return Err(CallError::invalid(format!(
                "卸载前请先关闭并核对以下 FRP 隧道或运行项：{}",
                blocked.join("、")
            )));
        }
        if ctx.is_cancellation_requested() {
            return Err(ctx.complete_cancelled());
        }
        let active = catalog.active.take().unwrap();
        catalog.garbage.push(active.instance);
        catalog.last_check = None;
        // 先留下可核对的清理意图，文件未消失时不能把卸载当作完成。
        catalog.save(&self.root).map_err(failure)?;
        catalog.clean(&self.root).map_err(unknown)?;
        Ok(catalog.receipt(false))
    }
    pub(super) async fn maintenance(
        &self,
        action: &str,
        args: &Object,
        ctx: &TaskContext,
    ) -> Result<Value, CallError> {
        let _driver = tokio::select! {biased;_=ctx.cancelled()=>return Err(ctx.complete_cancelled()),g=self.driver.write()=>g};
        self.with(|_| Ok(())).map_err(failure)?;
        let mut catalog = Catalog::load(&self.root).map_err(failure)?;
        catalog.clean(&self.root).map_err(failure)?;
        let available = install::available(&self.root).await.map_err(failure)?;
        let expected = args
            .get("expectedVersion")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match action {
            "tunnel.client.uninstall" => return self.uninstall(catalog, expected, ctx).await,
            "tunnel.client.install" if available => return Ok(catalog.receipt(true)),
            "tunnel.client.install" if catalog.active.is_some() => {
                return Err(failure(anyhow::anyhow!(
                    "已安装的客户端缺失或摘要不符，请先关闭并核对所有隧道，再卸载重装；不会隐式升级"
                )));
            }
            "tunnel.client.update" if !available || catalog.version() != expected => {
                return Err(CallError::invalid(
                    "已安装程序不可用或基线变化，请先核对版本",
                ));
            }
            _ => {}
        }
        let release = tokio::select! {biased;_=ctx.cancelled()=>return Err(ctx.complete_cancelled()),r=Release::latest(ctx)=>r.map_err(failure)?};
        let candidate = catalog.candidate(release.clone()).map_err(failure)?;
        if action == "tunnel.client.checkUpdate" {
            catalog.last_check = Some(candidate);
            catalog.save(&self.root).map_err(failure)?;
            return Ok(catalog.receipt(available));
        }
        if action == "tunnel.client.update" {
            catalog
                .last_check
                .as_ref()
                .ok_or_else(|| CallError::invalid("请先检查更新"))?
                .confirm(args["candidateId"].as_str().unwrap(), expected, &candidate)
                .map_err(invalid)?;
        }
        let bytes = tokio::select! {biased;_=ctx.cancelled()=>return Err(ctx.complete_cancelled()),r=install::download(ctx,&release)=>r.context("下载或校验 frpc 失败，未切换版本").map_err(failure)?};
        let root = self.root.clone();
        let (image, tmp) =
            tokio::task::spawn_blocking(move || install::stage(&root, &bytes, release))
                .await
                .context("解包任务中断")
                .map_err(failure)?
                .context("发行包校验或解包失败")
                .map_err(failure)?;
        self.publish(ctx, catalog, image, tmp).await
    }
    pub(super) async fn publish(
        &self,
        ctx: &TaskContext,
        mut catalog: Catalog,
        image: Image,
        tmp: tempfile::NamedTempFile,
    ) -> Result<Value, CallError> {
        let (node, groups) = self.groups().map_err(failure)?;
        if ctx.is_cancellation_requested() {
            tmp.close().context("清理临时程序失败").map_err(failure)?;
            return Err(ctx.complete_cancelled());
        }
        let path = image.path(&self.root).map_err(failure)?;
        // 切换成功前持久指针始终指向原版本。崩溃时只恢复原版本，旁路程序不被自动激活。
        catalog.garbage.push(image.instance.clone());
        catalog.save(&self.root).map_err(failure)?;
        drop(
            tmp.persist_noclobber(path)
                .map_err(|e| failure(e.error.into()))?,
        );
        let ready = frp::preflight(&self.root, &image, &node, &groups).await;
        if ready.is_err() || ctx.is_cancellation_requested() {
            let cleanup = catalog.clean(&self.root);
            if let Err(e) = ready {
                return Err(failure(match cleanup {
                    Ok(()) => e,
                    Err(clean) => e.context(format!("候选清理也失败：{clean:#}")),
                }));
            }
            cleanup.map_err(failure)?;
            return Err(ctx.complete_cancelled());
        }
        let mut online = self
            .with(|s| {
                Ok(s.observations
                    .iter()
                    .filter(|(_, o)| o.state == "online")
                    .map(|(k, _)| k.clone())
                    .collect::<BTreeSet<_>>())
            })
            .map_err(failure)?;
        // 下载期间 frpc 可自行重连。切换前重新读取，不能漏掉刚恢复的代理。
        if catalog.active.is_some() {
            for (t, rows) in &groups {
                let slot = self.slot(&t.target_id);
                let mut run = slot.lock().await;
                if let Some(client) = run.as_mut()
                    && !client.exited().map_err(failure)?
                {
                    let snap = client.snapshot(&node, t, rows).await.map_err(failure)?;
                    online.extend(
                        snap.rows
                            .into_iter()
                            .filter(|(_, o)| o.state == "online")
                            .map(|(id, _)| id),
                    );
                }
            }
        }
        if ctx.is_cancellation_requested() {
            catalog.clean(&self.root).map_err(failure)?;
            return Err(ctx.complete_cancelled());
        }
        let mut next = Catalog {
            active: Some(image.clone()),
            last_check: None,
            garbage: catalog.active.iter().map(|a| a.instance.clone()).collect(),
        };
        let running = groups
            .iter()
            .any(|(_, rows)| rows.iter().any(|r| r.enabled));
        let switch = async {
            if running {
                self.restart(&image, &node, &groups, &online).await?;
            }
            next.save(&self.root)
        }
        .await;
        if let Err(err) = switch {
            let recovery = async {
                if running {
                    if let Some(old) = &catalog.active {
                        self.restart(old, &node, &groups, &online).await?;
                    } else {
                        self.stop_groups(&groups).await?;
                    }
                }
                catalog.clean(&self.root)
            }
            .await;
            return match recovery {
                Ok(()) => Err(failure(err.context("候选未通过，已恢复原版本与原运行意图"))),
                Err(e) => Err(unknown(anyhow::anyhow!(
                    "切换失败：{err:#}；恢复未确认：{e:#}"
                ))),
            };
        }
        next.clean(&self.root).map_err(unknown)?;
        Ok(next.receipt(true))
    }
    async fn stop_groups(&self, groups: &Groups) -> Result<()> {
        for (t, _) in groups {
            let slot = self.slot(&t.target_id);
            let mut run = slot.lock().await;
            if let Some(client) = run.as_mut() {
                client.stop().await?;
            }
            *run = None;
        }
        Ok(())
    }
    async fn restart(
        &self,
        image: &Image,
        node: &str,
        groups: &Groups,
        online: &BTreeSet<String>,
    ) -> Result<()> {
        self.stop_groups(groups).await?;
        self.with(|s| {
            for (t, rows) in groups {
                if rows.iter().any(|r| r.enabled) {
                    s.targets
                        .insert(t.target_id.clone(), Observation::pending());
                }
                for r in rows.iter().filter(|r| r.enabled) {
                    s.observations
                        .insert(r.mapping.tunnel_id.clone(), Observation::pending());
                }
            }
            Ok(())
        })?;
        for (t, rows) in groups
            .iter()
            .filter(|(_, rows)| rows.iter().any(|r| r.enabled))
        {
            let slot = self.slot(&t.target_id);
            let mut run = slot.lock().await;
            *run = Some(Client::start(&self.root, node, t, rows, image).await?);
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let mut ready = true;
            for (t, rows) in groups
                .iter()
                .filter(|(_, rows)| rows.iter().any(|r| r.enabled))
            {
                let slot = self.slot(&t.target_id);
                let mut run = slot.lock().await;
                let client = run.as_mut().context("切换时客户端丢失")?;
                let snap = client.snapshot(node, t, rows).await?;
                if snap.target.state == "pending"
                    || snap
                        .rows
                        .iter()
                        .any(|(id, obs)| online.contains(id) && obs.state != "online")
                {
                    ready = false;
                }
                ensure!(
                    snap.target.state != "error"
                        || rows.iter().all(|r| !online.contains(&r.mapping.tunnel_id)),
                    "候选客户端无法重新登录原在线服务端"
                );
                self.with(|s| {
                    s.targets.insert(t.target_id.clone(), snap.target);
                    s.observations.extend(snap.rows);
                    Ok(())
                })?;
            }
            if ready {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "客户端初始化或原在线隧道恢复超时"
            );
            sleep(Duration::from_millis(150)).await;
        }
    }
}
