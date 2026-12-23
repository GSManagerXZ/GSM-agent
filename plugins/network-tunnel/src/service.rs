use crate::{
    frp::{self, Client, Snapshot},
    install,
    model::*,
    process, schema,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::{Call, CallCode, CallError, Object, TaskContext};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::Mutex as Gate,
    task::JoinHandle,
    time::{Instant, sleep},
};
mod maintenance;
#[cfg(test)]
mod tests;
use tokio::sync::RwLock;

pub fn failure(e: anyhow::Error) -> CallError {
    CallError {
        code: CallCode::Unavailable,
        message: format!("穿透操作失败：{e:#}。请核对状态后再试"),
    }
}
fn unknown(e: anyhow::Error) -> CallError {
    CallError {
        code: CallCode::OutcomeUnknown,
        message: format!(
            "已持久化期望状态，实际结果待核对：{e:#}。请按原任务和对象编号查询，不要重新提交"
        ),
    }
}
fn invalid(e: anyhow::Error) -> CallError {
    if e.downcast_ref::<std::io::Error>().is_some() {
        failure(e)
    } else {
        CallError::invalid(e.to_string())
    }
}
type Slot = Arc<Gate<Option<Client>>>;
pub struct Service {
    root: PathBuf,
    store: Mutex<Option<Store>>,
    slots: Mutex<BTreeMap<String, Slot>>,
    driver: RwLock<()>,
    monitor: Mutex<Option<JoinHandle<()>>>,
}
impl Service {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            store: Mutex::default(),
            slots: Mutex::default(),
            driver: RwLock::new(()),
            monitor: Mutex::default(),
        }
    }
    fn slot(&self, key: &str) -> Slot {
        self.slots
            .lock()
            .unwrap()
            .entry(key.into())
            .or_default()
            .clone()
    }
    // 先拿单目标门闩，再短暂锁账本；网络、进程和任务进度都不持账本锁。
    fn with<T>(&self, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        let mut store = self.store.lock().unwrap();
        f(store
            .as_mut()
            .context("正在等待前任 Worker 交接，请稍后按原号核对")?)
    }
    pub fn start(self: Arc<Self>) -> Result<()> {
        *self.store.lock().unwrap() = Store::open(&self.root)?;
        let service = self.clone();
        *self.monitor.lock().unwrap() = Some(tokio::spawn(async move {
            loop {
                if let Err(e) = service.maintain().await {
                    eprintln!("穿透运行状态核对失败，稍后继续：{e:#}");
                }
                sleep(Duration::from_secs(2)).await;
            }
        }));
        Ok(())
    }
    pub async fn stop(&self) -> Result<()> {
        let monitor = self.monitor.lock().unwrap().take();
        if let Some(m) = monitor {
            m.abort();
            let _ = m.await;
        }
        let slots = std::mem::take(&mut *self.slots.lock().unwrap());
        for slot in slots.into_values() {
            let mut guard = slot.lock().await;
            if let Some(client) = guard.as_mut() {
                client.stop().await?;
            }
            *guard = None;
        }
        self.store.lock().unwrap().take();
        Ok(())
    }
    async fn maintain(&self) -> Result<()> {
        let _driver = self.driver.read().await;
        {
            let mut store = self.store.lock().unwrap();
            // 热更新时新旧 Worker 可同时就绪；取得独占锁后才重新读盘，不能复用交接前快照。
            if store.is_none() {
                *store = Store::open(&self.root)?;
                if store.is_none() {
                    return Ok(());
                }
            }
        }
        let keys = self.with(|s| Ok(s.targets.keys().cloned().collect::<Vec<_>>()))?;
        for key in keys {
            let slot = self.slot(&key);
            let Ok(mut run) = slot.try_lock() else {
                continue;
            };
            if run.is_none()
                && !self.with(|s| {
                    Ok(s.group(&key).iter().any(|r| {
                        r.enabled
                            || r.deleting
                            || s.observations[&r.mapping.tunnel_id].state != "disabled"
                    }))
                })?
            {
                continue;
            }
            if let Err(e) = self.observe(&key, &mut run, false, None).await {
                // 执行失败也要能从只读列表查证，尤其是删除已撤销但最终回执未写盘时。
                self.with(|s| {
                    let obs =
                        Observation::new("unknown", format!("对账失败：{e:#}，请按原号核对"), "");
                    s.targets.insert(key.clone(), obs.clone());
                    for row in s.group(&key) {
                        s.observations.insert(row.mapping.tunnel_id, obs.clone());
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }
    async fn reconcile(
        &self,
        run: &mut Option<Client>,
        node: &str,
        t: &Target,
        rows: &[Tunnel],
        verify: bool,
    ) -> Result<Snapshot> {
        if let Some(client) = run
            && client.exited()?
        {
            *run = None;
        }
        if !verify && !rows.iter().any(|r| r.enabled) {
            let generation = if let Some(client) = run {
                let g = client.stop().await?;
                *run = None;
                g
            } else {
                String::new()
            };
            let _proof = process::lease(&frp::lease_path(&self.root, &t.target_id))?;
            return Ok(Snapshot::stopped(rows, &generation));
        }
        if run.is_none() {
            let image = install::Catalog::load(&self.root)?
                .active
                .context("请先安装 frpc")?;
            *run = Some(Client::start(&self.root, node, t, rows, &image).await?);
        }
        run.as_mut().unwrap().snapshot(node, t, rows).await
    }
    async fn observe(
        &self,
        key: &str,
        run: &mut Option<Client>,
        verify: bool,
        selected: Option<&str>,
    ) -> Result<Value> {
        let (node, (revision, t), rows) =
            self.with(|s| Ok((s.node().to_owned(), s.target(key)?.clone(), s.group(key))))?;
        let snap = match self.reconcile(run, &node, &t, &rows, verify).await {
            Ok(snap) => snap,
            Err(e) => {
                let obs = Observation::new(
                    "unknown",
                    format!("运行状态未核实：{e:#}，请按原号查询"),
                    "",
                );
                self.with(|s| {
                    s.targets.insert(key.into(), obs.clone());
                    for row in rows {
                        s.observations.insert(row.mapping.tunnel_id, obs.clone());
                    }
                    Ok(())
                })?;
                return Err(e);
            }
        };
        self.with(|s| {
            let mut output = t.view(&revision, &snap.target);
            s.targets.insert(key.into(), snap.target);
            for (k, obs) in snap.rows {
                let receipt = s.confirm(&k, obs)?;
                if selected == Some(&k) {
                    output = receipt;
                }
            }
            Ok(output)
        })
    }
    async fn wait(
        &self,
        key: &str,
        run: &mut Option<Client>,
        selected: Option<&str>,
    ) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let result = self.observe(key, run, selected.is_none(), selected).await?;
            if result["state"] != "pending" {
                return Ok(result);
            }
            ensure!(Instant::now() < deadline, "尚未收到登录或代理变更回执");
            sleep(Duration::from_millis(100)).await;
        }
    }
    async fn verify(&self, key: &str, rev: &str) -> Result<Value, CallError> {
        let _driver = self.driver.read().await;
        let slot = self.slot(key);
        let mut run = slot.lock().await;
        let temporary = self
            .with(|s| {
                ensure!(s.target(key)?.0 == rev, "验证修订过期，请刷新服务端配置");
                Ok(!s.group(key).iter().any(|r| r.enabled))
            })
            .map_err(invalid)?;
        let result = self.wait(key, &mut run, None).await;
        if temporary && let Some(client) = run.as_mut() {
            client.stop().await.map_err(failure)?;
            *run = None;
            if let Ok(v) = &result
                && v["state"] == "online"
            {
                self.with(|s| {
                    s.targets.insert(
                        key.into(),
                        Observation::new(
                            "offline",
                            "最近验证登录成功，无启用隧道，验证进程已退出",
                            v["generation"].as_str().unwrap_or_default(),
                        ),
                    );
                    Ok(())
                })
                .map_err(failure)?;
            }
        }
        result.map_err(failure)
    }
    async fn change(&self, request: &str, c: Change) -> Result<Value, CallError> {
        let _driver = self.driver.read().await;
        let key = self.with(|s| s.key(&c)).map_err(invalid)?;
        let tunnel = c.tunnel_id().to_owned();
        let slot = self.slot(&key);
        let mut run = slot.lock().await;
        if matches!(c, Change::Create(_) | Change::Switch(_, _, true))
            && run.is_none()
            && !install::available(&self.root).await.map_err(failure)?
        {
            return Err(failure(anyhow::anyhow!("请先安装已校验的 frpc")));
        }
        self.with(|s| s.change(request, c)).map_err(invalid)?;
        let result = self
            .wait(&key, &mut run, Some(&tunnel))
            .await
            .map_err(unknown)?;
        if result["state"] == "unknown"
            || result["deleting"] == true
            || (result["enabled"] == false && result["state"] != "disabled")
        {
            return Err(unknown(anyhow::anyhow!("本地代理变更尚未确认")));
        }
        Ok(result)
    }
    pub async fn handle(&self, mut call: Call, ctx: TaskContext) -> Result<Object, CallError> {
        let args = schema::input(&mut call)?;
        if schema::TASKS.contains(&call.action.as_str()) != ctx.is_running_task() {
            return Err(CallError::invalid("请按能力表的同步或持久任务方式调用"));
        }
        let arg = |k: &str| args.get(k).and_then(Value::as_str);
        let field = |k: &str| arg(k).unwrap();
        let request = &call.request_id;
        if request.is_empty() {
            return Err(CallError::invalid("请提供稳定请求号"));
        }
        let v = match call.action.as_str() {
            "tunnel.providers.list" => json!({"providers":[frp::capabilities()]}),
            "tunnel.client.get" => self.client_status().await.map_err(failure)?,
            action if schema::CLIENT_TASKS.contains(&action) => {
                self.maintenance(action, &args, &ctx).await?
            }
            "tunnel.targets.list" => self.with(|s| Ok(s.target_views())).map_err(failure)?,
            "tunnel.target.save" => {
                let _driver = self
                    .driver
                    .try_read()
                    .map_err(|_| failure(anyhow::anyhow!("客户端正在维护，请稍后重试")))?;
                let slot = self.slot(field("targetId"));
                let _guard = slot
                    .try_lock()
                    .map_err(|_| failure(anyhow::anyhow!("服务端正在核对，请稍后重试")))?;
                let t = serde_json::from_value(Value::Object(args))
                    .map_err(|_| CallError::invalid("服务端参数不兼容，请刷新能力表"))?;
                self.with(|s| s.save(request, t)).map_err(invalid)?
            }
            "tunnel.target.verify" => {
                self.verify(field("targetId"), field("targetRevision"))
                    .await?
            }
            "tunnel.list" => self
                .with(|s| Ok(s.list(arg("targetId"), arg("tunnelId"))))
                .map_err(failure)?,
            "tunnel.create" => {
                self.change(
                    request,
                    Change::Create(
                        serde_json::from_value(Value::Object(args))
                            .map_err(|_| CallError::invalid("隧道参数不兼容，请刷新能力表"))?,
                    ),
                )
                .await?
            }
            "tunnel.setEnabled" => {
                self.change(
                    request,
                    Change::Switch(
                        field("tunnelId").into(),
                        field("expectedRevision").into(),
                        args["enabled"] == true,
                    ),
                )
                .await?
            }
            "tunnel.delete" => {
                self.change(
                    request,
                    Change::Delete(field("tunnelId").into(), field("expectedRevision").into()),
                )
                .await?
            }
            _ => return Err(CallError::unknown_action()),
        };
        Ok(v.as_object().unwrap().clone())
    }
}
