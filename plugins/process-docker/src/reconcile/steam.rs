use super::{Service, get, unavailable, writable};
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

/// 受管发布要求的身份：助手只能使用原容器当前的镜像，并以原容器自身的运行用户发布
/// （发布身份就是目标加载器目录的属主）。
#[derive(Clone, Copy)]
pub(crate) struct WriterIdentity<'a> {
    pub(crate) image: &'a str,
    pub(crate) user: &'a str,
}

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

    /// 受管发布的身份：助手只能使用原容器当前的镜像，并以原容器自身的运行用户发布。
    pub(crate) async fn check_mounts(
        &self,
        request: CheckRequest,
        writer: Option<WriterIdentity<'_>>,
    ) -> Result<(), Fault> {
        self.check_layout(request, writer, DirectoryLayout::Legacy)
            .await
    }

    async fn check_layout(
        &self,
        request: CheckRequest,
        writer: Option<WriterIdentity<'_>>,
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
        let folder = request
            .minecraft
            .as_ref()
            .and_then(|mc| mc.folder.as_deref());
        // 没有部署记录的实例还没有容器时查看不到实际挂载，改为核对镜像的 VOLUME 声明。
        let mut uncreated: Option<(String, String)> = None;
        if let Some(id) = request.instance_id {
            let entry = get(&data, id)?;
            if writer.is_some() && (entry.binding.is_none() || request.minecraft.is_none()) {
                return Err(Fault::unavailable("未确认原容器，不能以目录所属身份发布"));
            }
            if let Some(folder) = folder.filter(|_| entry.binding.is_none()) {
                uncreated = Some((entry.instance.config.image.clone(), folder.to_owned()));
            }
            if let Some(mc) = &request.minecraft {
                let cfg = &entry.instance.config;
                let mut data = cfg.mounts.iter().filter(|m| m.target == "/data");
                // 没有部署记录的实例也必须以 /data 为工作目录并恰好可写地绑定一个 /data 挂载。
                if mc.partial()
                    || mc.mode != "docker"
                    || cfg.working_dir.as_deref() != Some("/data")
                    || data.next().is_none_or(|m| m.read_only)
                    || data.next().is_some()
                {
                    return Err(Fault::unavailable(
                        "Docker 实例没有以 /data 为工作目录并唯一可写地绑定 /data；请核对原实例",
                    ));
                }
                // 镜像与启动参数只来自部署记录；手工实例只要求即将写入的加载器目录不被其他挂载占用。
                if let Some((program, args)) = mc.launch() {
                    if mc.engine_id.is_none()
                        || mc.environment_id.is_some()
                        || cfg.image != crate::steam_helper::minecraft::IMAGE
                        || cfg.args.first().map(String::as_str) != Some(program)
                        || cfg.args[1..] != *args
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
                } else if let Some(folder) = folder
                    && cfg
                        .mounts
                        .iter()
                        .filter(|m| m.target != "/data")
                        .any(|m| covers(&m.target, folder))
                {
                    return Err(Fault::unavailable(format!(
                        "Docker 实例的其他挂载占用了容器内的 /data/{folder}；请核对原实例挂载"
                    )));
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
        let engine = if expected.is_some()
            || data.instances.values().any(|entry| entry.binding.is_some())
            || writer.is_some()
            || uncreated.is_some()
        {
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
        // 受管发布：助手容器会以原镜像创建，先按元数据核对 ABI 与 VOLUME 声明，并留下镜像默认运行用户。
        let helper_image = match writer {
            Some(identity) => {
                let metadata = engine
                    .as_ref()
                    .ok_or_else(|| Fault::unavailable("无法连接 Docker Engine 核对助手镜像"))?
                    .image_metadata(identity.image)
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| Fault::unavailable(crate::steam_helper::minecraft::CHANGED))?;
                crate::image::helper_policy(&metadata, identity.image)
                    .map_err(Fault::unavailable)?;
                Some(metadata)
            }
            None => None,
        };
        // 实例还没有容器时查看不到实际挂载：镜像 VOLUME 若遮蔽加载器目录，首次启动生成的匿名卷
        // 就会让游戏看不到装进宿主目录的文件。
        if let Some((reference, folder)) = uncreated {
            let metadata = engine
                .as_ref()
                .ok_or_else(|| Fault::unavailable("无法连接 Docker Engine 核对实例镜像"))?
                .image_metadata(&reference)
                .await
                .map_err(unavailable)?
                .ok_or_else(|| {
                    Fault::unavailable(format!(
                        "找不到实例镜像 {reference}，无法核对其 VOLUME 声明；请先拉取镜像"
                    ))
                })?;
            // /data 已由实例显式绑定，不会生成匿名卷；其余声明按加载器目录核对。
            if let Some(path) = metadata
                .config
                .volumes_matching(|path| path != "/data" && covers(path, &folder))
            {
                return Err(Fault::unavailable(format!(
                    "镜像 {reference} 声明了 VOLUME {path}，会遮蔽容器内的 /data/{folder}；未安装"
                )));
            }
        }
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
                        // 带部署记录只允许一个触及 /data 的挂载；手工实例先核对 /data 本身，
                        // 其余实际挂载对加载器目录的遮蔽在下面单独核对。
                        let recorded = request
                            .minecraft
                            .as_ref()
                            .is_some_and(|mc| mc.launch().is_some());
                        let mut data_mounts = mounts.iter().filter(|m| {
                            if recorded {
                                touches_data(&m.destination)
                            } else {
                                m.destination == "/data"
                            }
                        });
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
                            || writer.is_some_and(|identity| {
                                identity.image != actual.image || Path::new(source) != scope.path()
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
                        // 实例定义之外的实际挂载（例如镜像 VOLUME 生成的匿名卷）同样不能遮蔽加载器目录。
                        if let Some(folder) = folder
                            && mounts
                                .iter()
                                .filter(|m| m.destination != "/data")
                                .any(|m| covers(&m.destination, folder))
                        {
                            return Err(Fault::unavailable(format!(
                                "容器实际挂载占用了容器内的 /data/{folder}（可能是镜像声明的 VOLUME）；请核对原镜像与实例"
                            )));
                        }
                        // 没有部署记录的实例镜像不受插件控制：助手只能以原容器自己的运行用户执行镜像内程序，
                        // 而助手身份是目标目录属主，两者必须一致，否则拒绝代写。
                        if let Some(identity) = writer
                            && request
                                .minecraft
                                .as_ref()
                                .is_some_and(|mc| mc.launch().is_none())
                        {
                            let image = helper_image
                                .as_ref()
                                .expect("受管发布已核对助手镜像")
                                .config
                                .clone();
                            let original =
                                crate::image::original_user(actual.user.as_deref(), &image);
                            match crate::image::numeric_user(original) {
                                Some((uid, gid)) if format!("{uid}:{gid}") == identity.user => (),
                                Some(_) => {
                                    return Err(Fault::unavailable(format!(
                                        "原容器运行用户 {original} 与目标目录属主 {} 不一致；未代写，请统一实例运行用户或目录属主",
                                        identity.user
                                    )));
                                }
                                None => {
                                    return Err(Fault::unavailable(format!(
                                        "无法核实原容器运行用户 {original:?} 的 uid:gid；未代写"
                                    )));
                                }
                            }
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
    json!({"safe":true,"prefetchAppInfo":true,"betaBranch":true,"inspectAppInfo":true,"rootLayout":true,"disableSteamcmdSelfUpdate":true})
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

    #[tokio::test]
    async fn standalone_minecraft_check_binds_mode_and_writable_data_without_a_record()
    -> anyhow::Result<()> {
        use crate::model::State;
        use gsm_steam_maintenance::protocol::MinecraftCheck;
        use std::{fs, os::unix::fs::PermissionsExt};
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };
        let tmp = tempfile::tempdir()?;
        let state = tmp.path();
        let identity = state.join("node-identity.json");
        fs::write(&identity, json!({"nodeId":Uuid::new_v4()}).to_string())?;
        fs::set_permissions(identity, fs::Permissions::from_mode(0o600))?;
        let socket = state.join("fixture.sock");
        let service = Service::new(
            state,
            &crate::model::Settings {
                socket_path: socket.clone(),
            },
        )?;
        // 实例还没有容器，镜像元数据是唯一能核对的来源：只应答身份探测和镜像查询（amd64、无 VOLUME、root）。
        let listener = UnixListener::bind(&socket)?;
        let server = tokio::spawn(async move {
            loop {
                let (io, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(io);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((key, len)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = len.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; length]).await.unwrap();
                let (status, api, body) = match path.as_str() {
                    "/_ping" => ("200 OK", "API-Version: 1.44\r\n", "OK".into()),
                    "/version" => ("200 OK", "", json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string()),
                    "/v1.44/info" => ("200 OK", "", json!({"ID":"fixture-engine","OSType":"linux","ServerVersion":"fixture"}).to_string()),
                    s if s.starts_with("/v1.44/images/") && s.ends_with("/json") => ("200 OK", "",
                        json!({"Id":format!("sha256:{}","a".repeat(64)),"Os":"linux","Architecture":"amd64","Config":{"User":"","Volumes":{}}}).to_string()),
                    _ => panic!("unexpected mock HTTP path {path}"),
                };
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\n{api}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let game = state.join("game");
        let other = state.join("other");
        fs::create_dir(&game)?;
        fs::create_dir(&other)?;
        let id = Uuid::new_v4();
        let task = Uuid::new_v4();
        // 手工实例：任意镜像和启动参数，没有本节点部署记录。
        let definition = json!({"mode":"docker","image":"ghcr.io/example/minecraft:latest",
            "args":["java","-jar","paper.jar"],"workingDir":"/data",
            "mounts":[{"source":game,"target":"/data","readOnly":false}]});
        service.save(serde_json::from_value(
            json!({"name":"standalone","createId":id,"config":definition}),
        )?)?;
        let configure = |config: Value, running: bool| {
            let guard = service.store.lock().unwrap();
            let mut data = guard.read().unwrap();
            let entry = data.instances.get_mut(&id).unwrap();
            entry.instance.config = serde_json::from_value(config).unwrap();
            entry.instance.state = if running {
                State::Running
            } else {
                State::Stopped
            };
            guard.write(&data).unwrap();
        };
        let scope = Scope::capture(&game)?;
        Store::new(state)
            .lock()?
            .claim(gsm_steam_maintenance::Lease {
                task,
                instance: Some(id),
                scope: scope.clone(),
            })?;
        let mut request = CheckRequest {
            task_id: task,
            instance_id: Some(id),
            revision: Some("1".into()),
            minecraft: Some(MinecraftCheck::mode_only("docker", "mods")),
        };
        // 不核对镜像与启动参数，但运行方式、工作目录、停止状态、修订号和 /data 绑定照常核对。
        service.steam_check(request.clone()).await?;
        for (pointer, value) in [
            ("/workingDir", json!("/other")),
            ("/workingDir", json!(null)),
            ("/mounts/0/readOnly", json!(true)),
            ("/mounts/0/target", json!("/data/server")),
            (
                "/mounts",
                json!([{"source":game,"target":"/data"},{"source":other,"target":"/data","readOnly":true}]),
            ),
            ("/mounts", json!([])),
        ] {
            let mut config = definition.clone();
            *config.pointer_mut(pointer).unwrap() = value.clone();
            configure(config, false);
            assert!(
                service.steam_check(request.clone()).await.is_err(),
                "{pointer} = {value}"
            );
        }
        configure(definition.clone(), true);
        assert!(service.steam_check(request.clone()).await.is_err());
        configure(definition.clone(), false);
        request.revision = Some("2".into());
        assert!(service.steam_check(request.clone()).await.is_err());
        request.revision = Some("1".into());
        // 只拒绝占用本次加载器目录的其他挂载，不限制无关的子目录挂载。
        for (target, mods, plugins) in [
            ("/data/mods/extra", false, true),
            ("/data/mods", false, true),
            // 含 `..` 的目标无法可靠比较，任何加载器目录都视为被占用。
            ("/data/mods/../mods", false, false),
            ("/", false, false),
            ("/data/plugins", true, false),
            ("/data/world", true, true),
        ] {
            let mut config = definition.clone();
            config["mounts"]
                .as_array_mut()
                .unwrap()
                .push(json!({"source":other,"target":target}));
            configure(config, false);
            for (folder, allowed) in [("mods", mods), ("plugins", plugins)] {
                request.minecraft = Some(MinecraftCheck::mode_only("docker", folder));
                assert_eq!(
                    service.steam_check(request.clone()).await.is_ok(),
                    allowed,
                    "{target} → {folder}"
                );
            }
        }
        configure(definition.clone(), false);
        for (mode, program, args, engine) in [
            ("native", None, None, None),
            ("docker", Some("java"), None, None),
            ("docker", None, Some(vec!["-jar"]), None),
            ("docker", Some("java"), Some(vec!["-jar"]), Some("engine")),
            ("docker", Some("java"), Some(vec!["-jar"]), None),
        ] {
            request.minecraft = Some(MinecraftCheck {
                mode: mode.into(),
                program: program.map(str::to_owned),
                args: args
                    .as_ref()
                    .map(|a| a.iter().map(|s| s.to_string()).collect()),
                environment_id: None,
                engine_id: engine.map(str::to_owned),
                folder: None,
            });
            assert!(
                service.steam_check(request.clone()).await.is_err(),
                "{mode} {program:?} {args:?} {engine:?}"
            );
        }
        // 维护任务绑定到另一个目录时，不能借用这个实例的停止状态。
        let elsewhere = Scope::capture(&other)?;
        Store::new(state).lock()?.release(task, &scope)?;
        Store::new(state)
            .lock()?
            .claim(gsm_steam_maintenance::Lease {
                task,
                instance: Some(id),
                scope: elsewhere.clone(),
            })?;
        request.minecraft = Some(MinecraftCheck::mode_only("docker", "mods"));
        assert!(service.steam_check(request).await.is_err());
        Store::new(state).lock()?.release(task, &elsewhere)?;
        server.abort();
        Ok(())
    }

    #[test]
    fn check_advertises_app_info_and_branch_capabilities() {
        let reply = check_reply();
        assert_eq!(reply.len(), 6);
        for capability in [
            "safe",
            "disableSteamcmdSelfUpdate",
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

/// 挂载目标是否占用或遮住容器内的 `/data/<folder>`：等于它、位于其下或是它的上级；
/// 含 `.`、`..` 等非普通片段的目标无法可靠比较，一律视为占用。
fn covers(target: &str, folder: &str) -> bool {
    let inner = Path::new("/data").join(folder);
    let target = Path::new(target);
    target.components().any(|c| {
        !matches!(
            c,
            std::path::Component::RootDir | std::path::Component::Normal(_)
        )
    }) || target == inner
        || target.starts_with(&inner)
        || inner.starts_with(target)
}

fn shared() -> Fault {
    Fault::unavailable("目标目录与另一个 Docker 实例的数据挂载重叠；未运行 SteamCMD")
}

fn fault(error: anyhow::Error) -> Fault {
    Fault::unavailable(format!("{error:#}"))
}
