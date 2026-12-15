use super::{Service, get, writable};
use crate::engine::steam::{needs_data_parent, touches_data};
use crate::model::{Config, Fault, State};
use gsm_plugin_sdk::{BridgeError, BridgeStream, Object};
use gsm_steam_maintenance::{
    Guard as SteamGuard, Scope, Store,
    protocol::{CheckRequest, DirectoryLayout},
};
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

impl Service {
    pub(super) fn steam_allowed<'a>(
        &self,
        instance: Option<Uuid>,
        configs: impl IntoIterator<Item = &'a Config>,
    ) -> Result<SteamGuard, Fault> {
        let guard = Store::new(self.store.node_state()).lock().map_err(fault)?;
        let paths = configs
            .into_iter()
            .flat_map(|config| config.mounts.iter().map(|mount| Path::new(&mount.source)));
        guard.check(instance, paths).map_err(fault)?;
        Ok(guard)
    }

    pub(crate) async fn steam_check(&self, request: CheckRequest) -> Result<(), Fault> {
        self.check_mounts(request, None).await
    }

    pub(crate) async fn check_mounts(
        &self,
        request: CheckRequest,
        writer_image: Option<&str>,
    ) -> Result<(), Fault> {
        self.check_layout(request, writer_image, DirectoryLayout::Legacy)
            .await
    }

    async fn check_layout(
        &self,
        request: CheckRequest,
        writer_image: Option<&str>,
        layout: DirectoryLayout,
    ) -> Result<(), Fault> {
        let guard = self.store.lock()?;
        let mut data = guard.read()?;
        writable(&data)?;
        let lease = {
            let steam = Store::new(self.store.node_state()).lock().map_err(fault)?;
            steam
                .get(request.task_id)
                .cloned()
                .ok_or_else(|| Fault::unavailable("找不到原 Steam 目录占用"))?
        };
        let scope = &lease.scope;
        if let Some(id) = request.instance_id {
            let entry = get(&data, id)?;
            if writer_image.is_some() && (entry.binding.is_none() || request.minecraft.is_none()) {
                return Err(Fault::unavailable("未确认原容器，不能以目录所属身份发布"));
            }
            if let Some(mc) = &request.minecraft {
                let cfg = &entry.instance.config;
                if mc.mode != "docker"
                    || mc.engine_id.is_none()
                    || mc.environment_id.is_some()
                    || cfg.image != crate::steam_helper::minecraft::IMAGE
                    || cfg.working_dir.as_deref() != Some("/data")
                    || cfg.args.first() != Some(&mc.program)
                    || cfg.args[1..] != mc.args
                    || cfg
                        .mounts
                        .iter()
                        .filter(|m| touches_data(&m.target))
                        .count()
                        != 1
                {
                    return Err(Fault::unavailable(
                        "Docker 启动定义与部署不符或存在覆盖 /data 的挂载；请核对原实例",
                    ));
                }
            }
            if lease.instance != Some(id)
                || request.revision.as_deref() != Some(&entry.instance.revision.to_string())
                || data.pending_for(id).is_some()
            {
                return Err(Fault::unavailable("原 Docker 实例配置版本或目录占用已改变"));
            }
            let mounts = &entry.instance.config.mounts;
            let destination = layout.game_mount();
            if !layout.is_legacy() && mounts.iter().filter(|m| touches_data(&m.target)).count() != 1
            {
                return Err(Fault::unavailable(
                    "Steam 实例的 /data/server 绑定缺失或存在其他覆盖挂载；未执行维护",
                ));
            }
            let mount = mounts
                .iter()
                .find(|mount| mount.target == destination && !mount.read_only)
                .ok_or_else(|| {
                    Fault::unavailable(format!("原 Docker 实例没有可确认的 {destination} 数据挂载"))
                })?;
            if !scope.matches_directory(&Scope::capture(Path::new(&mount.source)).map_err(fault)?) {
                return Err(Fault::unavailable(
                    "原 Docker 实例的数据挂载不对应此次部署目录",
                ));
            }
        }
        let expected = request
            .minecraft
            .as_ref()
            .and_then(|mc| mc.engine_id.as_ref());
        let engine =
            if expected.is_some() || data.instances.values().any(|entry| entry.binding.is_some()) {
                let (engine, id) = self.engine(&data).await?;
                if expected.is_some_and(|value| value != &id) {
                    return Err(Fault::unavailable(
                        "Docker Engine 与部署记录不符；请核对原节点",
                    ));
                }
                Some(engine)
            } else {
                None
            };
        let ids: Vec<_> = data.instances.keys().copied().collect();
        for id in ids {
            let target = request.instance_id == Some(id);
            if !target {
                for mount in &get(&data, id)?.instance.config.mounts {
                    if overlap(scope, &mount.source)? {
                        return Err(shared());
                    }
                }
            }
            if get(&data, id)?.binding.is_some() {
                let engine = engine
                    .as_ref()
                    .ok_or_else(|| Fault::unavailable("无法核对 Docker 容器当前挂载"))?;
                let observed = self.refresh(engine, &guard, &mut data, id).await?;
                if target
                    && (request.minecraft.is_some() || !layout.is_legacy())
                    && observed.is_none()
                {
                    return Err(Fault::unavailable(
                        "原容器已无法核实，未确认 /data 实际挂载",
                    ));
                }
                if let Some(actual) = observed {
                    if target && layout == DirectoryLayout::Root {
                        let cfg = &get(&data, id)?.instance.config;
                        let source = actual.steam_root_source(needs_data_parent(cfg))?;
                        if !scope
                            .matches_directory(&Scope::capture(Path::new(source)).map_err(fault)?)
                            || actual.state.paused
                            || actual.state.restarting
                            || actual.state.dead
                            || !matches!(actual.state.status.as_str(), "created" | "exited")
                        {
                            return Err(Fault::unavailable(
                                "Steam 容器实际绑定来源或停止状态与原部署不符；未执行维护",
                            ));
                        }
                    }
                    if target && request.minecraft.is_some() {
                        let mounts = actual.mounts.as_deref().unwrap_or_default();
                        let mut data_mounts =
                            mounts.iter().filter(|m| touches_data(&m.destination));
                        let source = data_mounts
                            .next()
                            .filter(|m| {
                                m.kind == "bind"
                                    && m.destination == "/data"
                                    && m.writable == Some(true)
                            })
                            .and_then(|m| m.source.as_deref())
                            .ok_or_else(|| {
                                Fault::unavailable("无法确认容器实际可写 /data 宿主绑定")
                            })?;
                        if data_mounts.next().is_some()
                            || writer_image.is_some_and(|image| {
                                image != actual.image || Path::new(source) != scope.path()
                            })
                            || !scope.matches_directory(
                                &Scope::capture(Path::new(source)).map_err(fault)?,
                            )
                            || actual.state.paused
                            || actual.state.restarting
                            || actual.state.dead
                            || !matches!(actual.state.status.as_str(), "created" | "exited")
                        {
                            return Err(Fault::unavailable(
                                "容器实际挂载或停止状态不符；请核对原容器",
                            ));
                        }
                    }
                    if target && actual.state.running {
                        return Err(Fault::unavailable(
                            "原 Docker 实例仍在运行；未运行 SteamCMD",
                        ));
                    }
                    if !target {
                        let mounts = actual.mounts.as_ref().ok_or_else(|| {
                            Fault::unavailable("其他 Docker 容器的实际挂载不可核实")
                        })?;
                        for mount in mounts.iter().filter(|mount| mount.kind == "bind") {
                            let source = mount.source.as_deref().ok_or_else(|| {
                                Fault::unavailable("其他 Docker 容器的宿主挂载来源不可核实")
                            })?;
                            if overlap(scope, source)? {
                                return Err(shared());
                            }
                        }
                    }
                }
            }
            if target
                && (!matches!(
                    get(&data, id)?.instance.state,
                    State::Stopped | State::Exited
                ) || data.pending_for(id).is_some())
            {
                return Err(Fault::unavailable("原 Docker 实例未确认已停止且无在途操作"));
            }
        }
        Ok(())
    }

    pub(crate) async fn steam_bridge(
        &self,
        operation: &str,
        mut input: Object,
        mut stream: BridgeStream,
    ) -> Result<(), BridgeError> {
        if operation != "check" {
            return Err(BridgeError::new("invalidArgument", "未知 Docker 维护检查"));
        }
        let layout = input
            .remove("directoryLayout")
            .map(serde_json::from_value::<DirectoryLayout>)
            .transpose()
            .map_err(|_| BridgeError::new("invalidArgument", "Steam 目录布局无效"))?
            .unwrap_or_default();
        let request: CheckRequest = serde_json::from_value(Value::Object(input))
            .map_err(|_| BridgeError::new("invalidArgument", "Docker 维护检查参数格式无效"))?;
        let mut reply = check_reply();
        if request.minecraft.is_some() {
            if !layout.is_legacy() {
                return Err(BridgeError::new(
                    "invalidArgument",
                    "Minecraft 维护不能指定 Steam 目录布局",
                ));
            }
            reply.insert("minecraftChecked".into(), json!(true));
            reply.insert("modWriter".into(), json!(true));
            reply.insert("modWriterBind".into(), json!(true));
        }
        match layout {
            DirectoryLayout::Legacy => self.steam_check(request).await,
            DirectoryLayout::Root => self.check_layout(request, None, layout).await,
        }
        .map_err(|error| BridgeError::new("unavailable", error.message))?;
        stream.send_event(reply).await
    }
}

/// 安全结论与 helper 能力位一起返回；旧部署插件忽略未知字段。
fn check_reply() -> Object {
    json!({"safe":true,"prefetchAppInfo":true,"betaBranch":true,"inspectAppInfo":true,"rootLayout":true})
        .as_object()
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn steam_layout_checks_exact_source_and_blocks_racing_edits_until_release()
    -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let tmp = tempfile::tempdir()?;
        let state = tmp.path();
        let identity = state.join("node-identity.json");
        fs::write(&identity, json!({"nodeId":Uuid::new_v4()}).to_string())?;
        fs::set_permissions(identity, fs::Permissions::from_mode(0o600))?;
        let service = Service::new(
            state,
            &crate::model::Settings {
                socket_path: state.join("fixture.sock"),
            },
        )?;
        let game = state.join("game");
        fs::create_dir(&game)?;
        let id = Uuid::new_v4();
        let task = Uuid::new_v4();
        let save = |create: bool, source: &Path| {
            let mut input = json!({"name":"fixture","config":{"mode":"docker","image":"local","mounts":[{"source":source,"target":"/data/server"}]}});
            input[if create { "createId" } else { "instanceId" }] = json!(id);
            service.save(serde_json::from_value(input).unwrap())
        };
        save(true, &game).unwrap();
        let leases = Store::new(state);
        let request = CheckRequest {
            task_id: task,
            instance_id: Some(id),
            revision: Some("1".into()),
            minecraft: None,
        };
        let scope = Scope::capture(&game)?;
        let maintenance = async {
            leases
                .lock()
                .unwrap()
                .claim(gsm_steam_maintenance::Lease {
                    task,
                    instance: Some(id),
                    scope: scope.clone(),
                })
                .unwrap();
            service
                .check_layout(request.clone(), None, DirectoryLayout::Root)
                .await
                .unwrap();
            tokio::task::yield_now().await;
            assert!(service.steam_check(request.clone()).await.is_err());
            service
                .check_layout(request.clone(), None, DirectoryLayout::Root)
                .await
                .unwrap();
            leases.lock().unwrap().release(task, &scope).unwrap();
        };
        let edit = async {
            assert!(save(false, state).is_err());
            assert!(service.start_internal(id, true).await.is_err());
        };
        tokio::join!(biased; maintenance,edit);
        save(false, state).unwrap();
        leases.lock()?.claim(gsm_steam_maintenance::Lease {
            task,
            instance: Some(id),
            scope: scope.clone(),
        })?;
        let mut changed = request;
        changed.revision = Some("2".into());
        assert!(
            service
                .check_layout(changed, None, DirectoryLayout::Root)
                .await
                .is_err()
        );
        leases.lock()?.release(task, &scope)?;
        Ok(())
    }

    #[test]
    fn check_advertises_app_info_and_branch_capabilities() {
        let reply = check_reply();
        assert_eq!(reply.len(), 5);
        for capability in [
            "safe",
            "prefetchAppInfo",
            "betaBranch",
            "inspectAppInfo",
            "rootLayout",
        ] {
            assert_eq!(reply[capability], Value::Bool(true), "{capability}");
        }
    }
}

fn overlap(root: &Scope, path: &str) -> Result<bool, Fault> {
    Ok(root.overlaps(&Scope::capture(Path::new(path)).map_err(fault)?))
}

fn shared() -> Fault {
    Fault::unavailable("目标目录与另一个 Docker 实例的数据挂载重叠；未运行 SteamCMD")
}

fn fault(error: anyhow::Error) -> Fault {
    Fault::unavailable(format!("{error:#}"))
}
