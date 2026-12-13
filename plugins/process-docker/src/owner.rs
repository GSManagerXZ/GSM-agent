use crate::{
    PLUGIN_ID,
    model::{Fault, Settings},
    reconcile::{Service, active},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};
use tokio::time::timeout;

pub async fn run(mode: &str, state: &Path) -> Result<()> {
    ensure!(
        matches!(mode, "check" | "retire"),
        "owner 需要 check 或 retire"
    );
    let store = Store::new(state)?;
    let guard = store.lock()?;
    ensure!(
        !crate::steam_helper::has_unfinished(state, None)?,
        "仍有 Steam helper 运行或待核查；请先核对相应原任务再退役 Docker 插件"
    );
    ensure!(
        !crate::steam_helper::minecraft::has_unfinished(state)?,
        "仍有 Minecraft helper 运行或待核查；请先核对相应原任务再退役 Docker 插件"
    );
    let mut data = guard.read()?;
    ensure!(
        data.operations.values().all(|op| op.phase.is_none()),
        "还有未确认的 Engine 操作，不能核对退役"
    );
    if data.engine.is_none() {
        ensure!(
            data.instances.values().all(|e| e.binding.is_none()),
            "Docker 所有者缺少已绑定 Engine"
        );
        if mode == "retire" {
            data.retiring = true;
            guard.write(&data)?;
        }
        return Ok(());
    }
    let engine = Service::maintenance_engine(&data)?;
    let binding = data.engine.as_ref().context("缺少 Engine 绑定")?;
    let cfg_path = state
        .join("plugin-config")
        .join(format!("{}.json", hex::encode(Sha256::digest(PLUGIN_ID))));
    let cfg = settings(&cfg_path)?;
    cfg.validate()?;
    ensure!(
        cfg.socket_path == binding.socket_path,
        "当前配置与已绑定 Engine 的地址不同；请恢复原配置后退役"
    );
    let service = Service::new(state, &cfg)?;
    timeout(Duration::from_secs(8), async {
        Service::verify_engine(&engine, &data).await?;
        service.verify_inventory(&engine, &data).await?;
        let mut removable = Vec::new();
        for id in data.instances.keys().copied() {
            let observed = service.observe(&engine, &data, id).await?;
            if let Some(c) = observed {
                ensure!(
                    !active(&c)
                        && !c.state.dead
                        && matches!(c.state.status.as_str(), "created" | "exited"),
                    "实例 {id} 未确认停止，不能退役"
                );
                removable.push((id, c.id));
            }
        }
        if mode == "check" {
            return Ok(());
        }
        data.retiring = true;
        guard.write(&data)?;
        for (id, cid) in removable {
            Service::verify_engine(&engine, &data).await?;
            if let Some(c) = service.observe(&engine, &data, id).await? {
                ensure!(
                    c.id == cid
                        && !active(&c)
                        && !c.state.dead
                        && matches!(c.state.status.as_str(), "created" | "exited"),
                    "退役前容器状态发生变化，未删除"
                );
                let reply = engine.delete(&cid).await;
                Service::verify_engine(&engine, &data).await?;
                if service.observe(&engine, &data, id).await?.is_some() {
                    return Err(Fault::unknown(match reply {
                        Ok(()) => "退役删除回执成功但容器仍存在".into(),
                        Err(error) => format!("不能确认退役删除结果：{error}"),
                    })
                    .into());
                }
            }
            data.instances
                .get_mut(&id)
                .context("退役实例状态消失")?
                .binding = None;
            guard.write(&data)?;
        }
        Service::verify_engine(&engine, &data).await?;
        service.verify_inventory(&engine, &data).await?;
        data.engine = None;
        data.instances.clear();
        data.operations.clear();
        guard.write(&data)?;
        Ok(())
    })
    .await
    .context("核对 Docker Engine 退役超时；保留持久状态，不确认卸载")?
}

fn settings(path: &Path) -> Result<Settings> {
    // 与 PluginConfig 一样接受已有常规配置文件，不把配置当作内部私有状态。
    match fs::metadata(path) {
        Ok(meta) => ensure!(meta.is_file(), "Docker 配置必须是常规文件"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(error) => return Err(error).context("读取 Docker 配置元数据失败"),
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "Docker 配置必须是常规文件");
    const LIMIT: usize = 256 * 1024;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "Docker 配置超过 256 KiB");
    serde_json::from_slice(&bytes).context("Docker 配置不是有效的 JSON")
}
