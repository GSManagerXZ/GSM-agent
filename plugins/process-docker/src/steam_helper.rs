use crate::{
    engine::{
        ContainerInspect, Engine,
        steam::{self, Container},
    },
    reconcile::{Service, start_time},
    store::{atomic, directory, read_json, secure_open},
};
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::{BridgeError, BridgeMessage, BridgeStream, Object};
use gsm_steam_maintenance::{
    Scope, Store,
    protocol::{DirectoryLayout, HelperControl, HelperEvent, RunRequest, Stage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

const NONCE: &str = "io.gsm.steam.helper";
const NODE: &str = "io.gsm.steam.node";

#[path = "minecraft_helper.rs"]
pub(crate) mod minecraft;

pub(crate) async fn bridge(
    service: &Service,
    operation: &str,
    input: Object,
    mut stream: BridgeStream,
) -> Result<(), BridgeError> {
    let result = match operation {
        "preflight" if input.is_empty() => preflight(service, &mut stream).await,
        "accountIdle" => match serde_json::from_value::<AccountRef>(Value::Object(input)) {
            Ok(input) if !input.account_id.is_nil() => {
                let safe = matches!(
                    has_unfinished(service.store.node_state(), Some(input.account_id)),
                    Ok(false)
                );
                send(
                    &mut stream,
                    &json!({"safe":safe,"disableSteamcmdSelfUpdate":true}),
                )
                .await
            }
            _ => return Err(BridgeError::new("invalidArgument", "Steam 账号标识无效")),
        },
        "run" => match serde_json::from_value::<RunRequest>(Value::Object(input)) {
            Ok(request) if request.validate() => run(service, request, &mut stream).await,
            _ => {
                return Err(BridgeError::new(
                    "invalidArgument",
                    "Steam helper 请求格式无效",
                ));
            }
        },
        "taskReconcile" => match serde_json::from_value::<OriginalTask>(Value::Object(input)) {
            Ok(input) if !input.task_id.is_nil() => {
                match task_reconcile(service, input.task_id).await {
                    Ok(()) => send(&mut stream, &HelperEvent::Cleaned).await,
                    Err(error) => Err(error),
                }
            }
            _ => return Err(BridgeError::new("invalidArgument", "原 Steam 任务标识无效")),
        },
        "reconcile" => match serde_json::from_value::<Reconcile>(Value::Object(input)) {
            Ok(input) if !input.nonce.is_nil() => match reconcile(service, input.nonce).await {
                Ok(()) => send(&mut stream, &HelperEvent::Cleaned).await,
                Err(error) => Err(error),
            },
            _ => {
                return Err(BridgeError::new(
                    "invalidArgument",
                    "原 Steam helper 标识无效",
                ));
            }
        },
        _ => {
            return Err(BridgeError::new(
                "invalidArgument",
                "未知 Steam helper 桥接动作",
            ));
        }
    };
    result.map_err(|failure| {
        BridgeError::new(
            "steamHelper",
            format!("{failure:#}").chars().take(512).collect::<String>(),
        )
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reconcile {
    nonce: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OriginalTask {
    task_id: Uuid,
}

async fn task_reconcile(service: &Service, task: Uuid) -> Result<()> {
    let root = service.store.node_state().join("steam-docker-helpers");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut nonces = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let journal: Journal =
                read_json(&path, 8192)?.context("Steam helper 原记录在检查时改变")?;
            if journal.task_id == task {
                ensure!(
                    journal.node == service.node
                        && !journal.minecraft
                        && !journal.nonce.is_nil()
                        && path == root.join(format!("{}.json", journal.nonce)),
                    "原 Steam helper 台账归属不符，未释放占用"
                );
                if journal.phase != Phase::Cleaned {
                    nonces.push(journal.nonce);
                }
            }
        }
    }
    for nonce in nonces {
        reconcile(service, nonce).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountRef {
    account_id: Uuid,
}

pub(crate) fn has_unfinished(node_state: &Path, account: Option<Uuid>) -> Result<bool> {
    has_record(node_state, |record| {
        record.phase != Phase::Cleaned && (account.is_none() || record.account_id == account)
    })
}

// 调用方持实例 Store 锁，helper 也持同一锁发布 Creating 后才调用 Engine。
pub(crate) fn image_creating(node_state: &Path, engine_id: &str, image_id: &str) -> Result<bool> {
    has_record(node_state, |record| {
        record.phase == Phase::Creating && record.engine_id == engine_id && record.image == image_id
    })
}

fn has_record(node_state: &Path, matches: impl Fn(&Journal) -> bool) -> Result<bool> {
    has_record_in(node_state, "steam-docker-helpers", matches)
}

fn has_record_in(
    node_state: &Path,
    namespace: &str,
    matches: impl Fn(&Journal) -> bool,
) -> Result<bool> {
    let root = node_state.join(namespace);
    let records = match fs::read_dir(root) {
        Ok(records) => records,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for path in records {
        let path = path?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let record: Journal =
                read_json(&path, 8192)?.context("Steam helper 原记录在检查时改变")?;
            if matches(&record) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn engine(service: &Service) -> Result<(Engine, String)> {
    let data = service
        .store
        .snapshot()
        .map_err(|error| anyhow::anyhow!(error.message))?;
    ensure!(!data.retiring, "Docker 插件正在退役，未派发 Steam helper");
    service
        .engine(&data)
        .await
        .map_err(|error| anyhow::anyhow!(error.message))
}

async fn preflight(service: &Service, stream: &mut BridgeStream) -> Result<()> {
    let reply = preflight_reply(service).await?;
    send(stream, &reply).await
}

/// 镜像检查和能力位一起返回；部署插件据此决定是否开放分支查询与指定分支下载。
async fn preflight_reply(service: &Service) -> Result<Value> {
    let (engine, _) = engine(service).await?;
    let image_id = engine.steam_image().await?;
    Ok(
        json!({"imageId":image_id,"image":steam::IMAGE,"prefetchAppInfo":true,"betaBranch":true,"inspectAppInfo":true,"rootLayout":true,"disableSteamcmdSelfUpdate":true}),
    )
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Phase {
    Creating,
    Created,
    Starting,
    Started,
    Stopping,
    Removing,
    Cleaned,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    node: Uuid,
    task_id: Uuid,
    nonce: Uuid,
    account_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "is_steam")]
    minecraft: bool,
    engine_id: String,
    image: String,
    container: Option<String>,
    started_at: Option<String>,
    phase: Phase,
    stop_attempted: bool,
}

fn is_steam(minecraft: &bool) -> bool {
    !*minecraft
}

impl Journal {
    fn keys(&self) -> (&'static str, &'static str) {
        if self.minecraft {
            (minecraft::NODE, minecraft::NONCE)
        } else {
            (NODE, NONCE)
        }
    }
}

struct Record {
    root: PathBuf,
    path: PathBuf,
    _lock: File,
}

impl Record {
    fn new(service: &Service, nonce: Uuid) -> Result<Self> {
        Self::new_in(service, nonce, "steam-docker-helpers")
    }

    fn new_in(service: &Service, nonce: Uuid, namespace: &str) -> Result<Self> {
        let root = service.store.node_state().join(namespace);
        directory(&root)?;
        let lock = secure_open(&root.join(format!("{nonce}.lock")), true)?;
        lock.try_lock()
            .context("原 Steam helper 仍由另一调用持有，请查询原任务")?;
        let path = root.join(format!("{nonce}.json"));
        Ok(Self {
            root,
            path,
            _lock: lock,
        })
    }

    fn load(&self) -> Result<Option<Journal>> {
        read_json(&self.path, 8192)
    }

    fn save(&self, journal: &Journal) -> Result<()> {
        atomic(&self.root, &self.path, &serde_json::to_vec(journal)?)
    }

    fn phase(&self, journal: &mut Journal, phase: Phase) -> Result<()> {
        journal.phase = phase;
        self.save(journal)
    }
}

fn runtime(service: &Service, request: &RunRequest) -> Result<(PathBuf, fs::Metadata)> {
    let state = service.store.node_state().join("steam-deployment-data");
    let root = match request.account_id {
        Some(account) => state.join("accounts").join(account.to_string()),
        None => state.join("transient").join(request.nonce.to_string()),
    };
    let meta = fs::symlink_metadata(&root).context("Steam helper 的私有运行目录尚未就绪")?;
    let state_meta = fs::symlink_metadata(service.store.node_state())?;
    ensure!(
        meta.is_dir() && meta.uid() == state_meta.uid() && meta.mode() & 0o077 == 0,
        "Steam helper 的缓存目录所有者或权限不符"
    );
    ensure!(
        fs::canonicalize(&root)? == root,
        "Steam helper 缓存目录被符号链接重定向"
    );
    Ok((root, meta))
}

fn directory_for(service: &Service, request: &RunRequest) -> Result<Option<PathBuf>> {
    let Stage::Download {
        directory_layout, ..
    } = request.stage
    else {
        return Ok(None);
    };
    let maintenance = Store::new(service.store.node_state());
    let guard = maintenance.lock()?;
    let lease = guard
        .get(request.task_id)
        .context("Steam 下载没有已认领的原目录")?;
    let scope = Scope::capture(lease.scope.path())?;
    ensure!(
        lease.scope.matches_directory(&scope),
        "Steam helper 目标目录身份已改变"
    );
    if directory_layout == DirectoryLayout::Root {
        // 宿主根即安装目标，游戏自己的 server 条目不参与布局判定。
        return Ok(Some(scope.path().to_owned()));
    }
    let server = scope.path().join("server");
    match fs::symlink_metadata(server) {
        Ok(meta) => ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "Steam helper 的 server 路径不是普通目录"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("无法检查 Steam helper 的 server 路径"),
    }
    Ok(Some(scope.path().to_owned()))
}

// 登录与下载使用固定目录；探测和应用元数据检查不挂载任何游戏目录。
fn install_dir(stage: &Stage, work_dir: Option<&Path>) -> Option<&'static Path> {
    match stage {
        Stage::Login | Stage::VerifyLogin => Some(Path::new("/var/lib/gsm-steam")),
        Stage::Download {
            directory_layout, ..
        } => work_dir.map(|_| directory_layout.install_dir()),
        Stage::Probe | Stage::InspectAppInfo { .. } => None,
    }
}

async fn run(service: &Service, request: RunRequest, stream: &mut BridgeStream) -> Result<()> {
    let (engine, id) = engine(service).await?;
    let image = engine
        .steam_image()
        .await?
        .context("本节点未找到所需的 Steam 镜像；请手动拉取后重新检查")?;
    let (profile, meta) = runtime(service, &request)?;
    let work_dir = directory_for(service, &request)?;
    let record = Record::new(service, request.nonce)?;
    ensure!(
        record.load()?.is_none(),
        "同一 Steam helper 已有原记录，不能重新创建"
    );
    // 应用元数据检查与探测一样不认领工作目录，也不挂载游戏目录。
    let install_dir = install_dir(&request.stage, work_dir.as_deref());
    let args = request
        .stage
        .args(install_dir, request.login_name.as_deref())
        .context("不能构造 SteamCMD 参数")?;
    let mut journal = Journal {
        node: service.node,
        task_id: request.task_id,
        nonce: request.nonce,
        account_id: request.account_id,
        minecraft: false,
        engine_id: id,
        image,
        container: None,
        started_at: None,
        phase: Phase::Creating,
        stop_attempted: false,
    };
    {
        let guard = service.store.lock()?;
        let current = guard.read()?;
        ensure!(
            !current.retiring
                && current
                    .engine
                    .as_ref()
                    .is_none_or(|binding| binding.id == journal.engine_id
                        && binding.socket_path == service.socket),
            "Docker 插件运行环境已改变，未启动 Steam helper"
        );
        service.store.ensure_marker()?;
        // 探测与元数据检查只接受匿名请求，不会进入账号冲突检查。
        if let Some(account) = request.account_id {
            ensure!(
                !has_unfinished(service.store.node_state(), Some(account))?,
                "该 Steam 账号仍有原 helper 待核查"
            );
        }
        record.save(&journal)?;
    }
    let labels = BTreeMap::from([
        (NODE.into(), journal.node.to_string()),
        (NONCE.into(), journal.nonce.to_string()),
    ]);
    let interactive = request.stage == Stage::Login;
    let container = Container {
        image: &journal.image,
        runtime: &profile,
        work_dir: work_dir.as_deref(),
        command_args: &args,
        disable_self_update: request.disable_steamcmd_self_update,
        labels: &labels,
        interactive,
        uid: meta.uid(),
        gid: meta.gid(),
    };
    let created = engine
        .create_steam(&format!("gsm-steam-{}", journal.nonce), &container)
        .await
        .context("创建 Steam helper 失败")?;
    journal.container = Some(created.id);
    record.phase(&mut journal, Phase::Created)?;
    let container = inspect(&engine, &journal).await?;
    let attach = engine
        .attach(&container.id, interactive)
        .await
        .context("打开 Steam helper 私有流失败")?;
    record.phase(&mut journal, Phase::Starting)?;
    engine
        .start(&container.id)
        .await
        .context("启动 Steam helper 未确认")?;
    let container = inspect(&engine, &journal).await?;
    journal.started_at = start_time(&container.state.started_at)
        .map_err(|failure| anyhow::anyhow!(failure.message))?;
    ensure!(
        journal.started_at.is_some(),
        "Steam helper 没有已确认的启动代次"
    );
    record.phase(&mut journal, Phase::Started)?;
    send(stream, &HelperEvent::Started).await?;
    let stopped = pump_with_input(attach, interactive, stream).await?;
    if stopped {
        stop_if_live(&engine, &record, &mut journal).await?;
    }
    let terminal = confirmed_exit(&engine, &journal).await?;
    let exit = i32::try_from(terminal.state.exit_code).context("Steam helper 的退出码无效")?;
    remove(&engine, &record, &mut journal, &terminal).await?;
    send(stream, &HelperEvent::Exited { code: exit }).await?;
    send(stream, &HelperEvent::Cleaned).await
}

trait HelperStream {
    async fn output(&mut self, data: Vec<u8>) -> Result<()>;
    async fn incoming(&mut self) -> Result<Option<BridgeMessage>>;
}

impl HelperStream for BridgeStream {
    async fn output(&mut self, data: Vec<u8>) -> Result<()> {
        self.send_data(data).await.map_err(Into::into)
    }
    async fn incoming(&mut self) -> Result<Option<BridgeMessage>> {
        self.recv().await.map_err(Into::into)
    }
}

async fn pump_with_input(
    mut attach: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    interactive: bool,
    stream: &mut impl HelperStream,
) -> Result<bool> {
    let mut raw = Zeroizing::new([0u8; 8192]);
    loop {
        tokio::select! {
            read = attach.read(&mut *raw) => {
                let n = read.context("Steam helper 输出中断")?;
                if n == 0 { return Ok(false) }
                let bytes = raw[..n].to_vec();
                raw[..n].zeroize();
                stream.output(bytes).await?;
            }
            incoming = stream.incoming() => {
                match incoming? {
                    Some(BridgeMessage::Data(data)) if interactive => {
                        let data = Zeroizing::new(data);
                        let valid = data.strip_suffix(b"\n").is_some_and(|text| {
                            !text.is_empty() && text.len() <= 1024 && std::str::from_utf8(text).is_ok_and(|text| !text.chars().any(char::is_control))
                        });
                        ensure!(valid, "Steam helper 拒绝无效的挑战应答数据");
                        tokio::time::timeout(Duration::from_secs(3), attach.write_all(&data)).await.context("Steam helper 输入超时；不能重发")??;
                    }
                    Some(BridgeMessage::Event(event)) => {
                        let HelperControl::Cancel = serde_json::from_value(Value::Object(event)).context("Steam helper 控制消息类型不符")?;
                        return Ok(true);
                    }
                    _ => anyhow::bail!("Steam helper 收到错误阶段的事件或失去原调用方"),
                }
            }
        }
    }
}

#[cfg(test)]
mod pump_tests {
    use super::*;
    use tokio::sync::mpsc;

    struct FakeBridge {
        input: mpsc::Receiver<BridgeMessage>,
        output: mpsc::Sender<Vec<u8>>,
    }
    impl HelperStream for FakeBridge {
        async fn output(&mut self, data: Vec<u8>) -> Result<()> {
            self.output.send(data).await.map_err(Into::into)
        }
        async fn incoming(&mut self) -> Result<Option<BridgeMessage>> {
            Ok(self.input.recv().await)
        }
    }

    #[tokio::test]
    async fn tty_forwards_fragmented_prompt_and_one_lf_input_without_logs() -> Result<()> {
        let (attach, mut tty) = tokio::io::duplex(1024);
        let (input, receive) = mpsc::channel(4);
        let (output, mut output_receive) = mpsc::channel(4);
        let run = tokio::spawn(async move {
            pump_with_input(
                attach,
                true,
                &mut FakeBridge {
                    input: receive,
                    output,
                },
            )
            .await
        });
        tty.write_all(b"Pass").await?;
        assert_eq!(output_receive.recv().await.unwrap(), b"Pass");
        tty.write_all(b"word:").await?;
        assert_eq!(output_receive.recv().await.unwrap(), b"word:");
        input
            .send(BridgeMessage::Data(b"fixture-password\n".to_vec()))
            .await?;
        let mut value = [0u8; 17];
        tty.read_exact(&mut value).await?;
        assert_eq!(&value, b"fixture-password\n");
        tty.write_all(b"Two-factor code:").await?;
        assert_eq!(output_receive.recv().await.unwrap(), b"Two-factor code:");
        tty.shutdown().await?;
        assert!(!run.await??);
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_and_noninteractive_input_do_not_claim_success() -> Result<()> {
        for interactive in [true, false] {
            let (attach, _tty) = tokio::io::duplex(64);
            let (input, receive) = mpsc::channel(1);
            let (output, _output_receive) = mpsc::channel(1);
            if !interactive {
                input
                    .send(BridgeMessage::Data(b"fixture\n".to_vec()))
                    .await?;
            }
            drop(input);
            assert!(
                pump_with_input(
                    attach,
                    interactive,
                    &mut FakeBridge {
                        input: receive,
                        output
                    }
                )
                .await
                .is_err()
            );
        }
        Ok(())
    }
}

async fn inspect(engine: &Engine, journal: &Journal) -> Result<ContainerInspect> {
    engine.check_identity().await?;
    let result = engine
        .inspect(
            journal
                .container
                .as_deref()
                .context("Steam helper 容器 ID 尚未确认")?,
        )
        .await?;
    let (node_key, nonce_key) = journal.keys();
    ensure!(
        result.labels.get(node_key) == Some(&journal.node.to_string())
            && result.labels.get(nonce_key) == Some(&journal.nonce.to_string())
            && (!journal.minecraft
                || result.labels.get(minecraft::TASK) == Some(&journal.task_id.to_string()))
            && result.image == journal.image
            && !result.auto_remove
            && result.tty,
        "Steam helper 容器标签、镜像或运行属性已改变"
    );
    if let Some(expected) = &journal.started_at {
        let actual = start_time(&result.state.started_at)
            .map_err(|failure| anyhow::anyhow!(failure.message))?;
        ensure!(
            actual.as_ref() == Some(expected),
            "Steam helper 已不是原启动代次"
        );
    }
    Ok(result)
}

async fn confirmed_exit(engine: &Engine, journal: &Journal) -> Result<ContainerInspect> {
    for _ in 0..20 {
        let state = inspect(engine, journal).await?;
        if !state.state.running && state.state.status == "exited" && !state.state.restarting {
            return Ok(state);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("原 Steam helper 退出状态未确认")
}

async fn stop_if_live(engine: &Engine, record: &Record, journal: &mut Journal) -> Result<()> {
    let state = inspect(engine, journal).await?;
    if state.state.running {
        ensure!(
            journal.started_at.is_some() && !journal.stop_attempted,
            "只有核对原启动代次后才能停止一次；请核对原任务"
        );
        journal.stop_attempted = true;
        record.phase(journal, Phase::Stopping)?;
        engine
            .stop(&state.id, 5)
            .await
            .context("原 Steam helper 的停止结果未知")?;
    }
    Ok(())
}

async fn remove(
    engine: &Engine,
    record: &Record,
    journal: &mut Journal,
    container: &ContainerInspect,
) -> Result<()> {
    ensure!(
        journal.phase != Phase::Removing && !container.state.running && !container.state.restarting,
        "原 Steam helper 尚未确认停止或其删除结果未知"
    );
    record.phase(journal, Phase::Removing)?;
    // 助手是一次性容器，只带显式绑定挂载；连同匿名卷一起回收，镜像声明的 VOLUME 不会残留。
    engine
        .delete_helper(&container.id)
        .await
        .context("删除原 Steam helper 的结果未知")?;
    ensure!(
        matches!(engine.inspect(&container.id).await, Err(ref error) if error.is_not_found()),
        "没有确认原 Steam helper 容器已清理"
    );
    record.phase(journal, Phase::Cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::steam::IMAGE, model::Settings};
    use std::num::NonZeroU32;
    use std::os::unix::fs::PermissionsExt;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
        time::timeout,
    };

    const APP: NonZeroU32 = NonZeroU32::new(896660).unwrap();

    fn service() -> (tempfile::TempDir, Service, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let node_file = root.path().join("node-identity.json");
        fs::write(&node_file, json!({"nodeId":Uuid::new_v4()}).to_string()).unwrap();
        fs::set_permissions(&node_file, fs::Permissions::from_mode(0o600)).unwrap();
        let socket = root.path().join("engine.sock");
        let service = Service::new(
            root.path(),
            &Settings {
                socket_path: socket.clone(),
            },
        )
        .unwrap();
        (root, service, socket)
    }

    fn inspect() -> RunRequest {
        RunRequest {
            task_id: Uuid::new_v4(),
            nonce: Uuid::new_v4(),
            account_id: None,
            login_name: None,
            disable_steamcmd_self_update: false,
            stage: Stage::InspectAppInfo { app_id: APP },
        }
    }

    // 每个请求各占一条连接：读出请求行后按给定内容应答。
    async fn answer(listener: &UnixListener, status: &str, headers: &str, body: String) -> String {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let path = line.split_whitespace().nth(1).unwrap().to_owned();
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line.trim().is_empty() {
                break;
            }
        }
        let wire = format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(wire.as_bytes()).await.unwrap();
        path
    }

    #[test]
    fn app_info_inspection_claims_no_directory_and_mounts_no_game() {
        let stage = Stage::InspectAppInfo { app_id: APP };
        let game = Path::new("/srv/game");
        for work_dir in [None, Some(game)] {
            assert!(install_dir(&stage, work_dir).is_none());
            assert!(stage.args(work_dir, None).is_some());
        }
        let download = Stage::Download {
            app_id: APP,
            validate: true,
            prefetch_app_info: true,
            branch: Some("beta".into()),
            directory_layout: DirectoryLayout::Legacy,
        };
        assert_eq!(
            install_dir(&download, Some(game)),
            Some(Path::new("/data/server"))
        );
        assert!(install_dir(&download, None).is_none());
        for login in [Stage::Login, Stage::VerifyLogin] {
            assert_eq!(
                install_dir(&login, None),
                Some(Path::new("/var/lib/gsm-steam"))
            );
        }
        assert!(install_dir(&Stage::Probe, Some(game)).is_none());

        let (_root, service, _socket) = service();
        assert!(directory_for(&service, &inspect()).unwrap().is_none());
        let mut orphan = inspect();
        orphan.stage = download;
        assert!(directory_for(&service, &orphan).is_err());
    }

    #[test]
    fn steam_layout_uses_the_claimed_root_and_never_guesses_from_server() -> Result<()> {
        let (root, service, _) = service();
        let game = root.path().join("game");
        fs::create_dir(&game)?;
        let mut req = inspect();
        let store = Store::new(root.path());
        let scope = Scope::capture(&game)?;
        store.lock()?.claim(gsm_steam_maintenance::Lease {
            task: req.task_id,
            instance: None,
            scope: scope.clone(),
        })?;
        let legacy = json!({"stage":"download","appId":896660,"validate":true});
        req.stage = serde_json::from_value(legacy.clone())?;
        assert_eq!(directory_for(&service, &req)?.as_ref(), Some(&game));
        assert!(!game.join("server").exists());
        fs::write(game.join("server"), "游戏文件")?;
        assert!(directory_for(&service, &req).is_err());
        let mut direct = legacy;
        direct["directoryLayout"] = json!("root");
        req.stage = serde_json::from_value(direct)?;
        let host = directory_for(&service, &req)?;
        assert_eq!(host.as_ref(), Some(&game));
        let args = req
            .stage
            .args(install_dir(&req.stage, host.as_deref()), None)
            .unwrap();
        assert_eq!(args[5], "/data");
        fs::rename(&game, root.path().join("moved"))?;
        fs::create_dir(&game)?;
        assert!(directory_for(&service, &req).is_err());
        store.lock()?.release(req.task_id, &scope)?;
        assert!(directory_for(&service, &req).is_err());
        Ok(())
    }

    async fn probe_engine(listener: &UnixListener) {
        assert_eq!(
            answer(listener, "200 OK", "API-Version: 1.44\r\n", "OK".into()).await,
            "/_ping"
        );
        assert_eq!(
            answer(
                listener,
                "200 OK",
                "",
                json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"})
                    .to_string()
            )
            .await,
            "/version"
        );
        assert_eq!(
            answer(
                listener,
                "200 OK",
                "",
                json!({"ID":"fixture-engine","OSType":"linux","ServerVersion":"fixture"})
                    .to_string()
            )
            .await,
            "/v1.44/info"
        );
    }

    #[tokio::test]
    async fn steam_starting_recovery_requires_zero_generation_and_deletes_once() -> Result<()> {
        let (_root, service, socket) = service();
        let listener = UnixListener::bind(&socket)?;
        let nonce = Uuid::new_v4();
        let task = Uuid::new_v4();
        let node = service.node;
        let id = "a".repeat(64);
        let image = format!("sha256:{}", "b".repeat(64));
        Record::new(&service, nonce)?.save(&Journal {
            node,
            nonce,
            task_id: task,
            account_id: None,
            minecraft: false,
            engine_id: "fixture-engine".into(),
            image: image.clone(),
            container: Some(id.clone()),
            started_at: None,
            phase: Phase::Starting,
            stop_attempted: false,
        })?;
        let server = tokio::spawn(async move {
            for raw in ["", "0001-01-01T00:00:00Z"] {
                probe_engine(&listener).await;
                assert_eq!(
                    answer(
                        &listener,
                        "200 OK",
                        "",
                        json!({"ID":"fixture-engine","OSType":"linux","ServerVersion":"fixture"})
                            .to_string()
                    )
                    .await,
                    "/v1.44/info"
                );
                let body = json!({"Id":id,"Image":image,"Config":{"Labels":{(NODE):node,(NONCE):nonce},"Tty":true,"OpenStdin":false,"StdinOnce":false},"HostConfig":{"AutoRemove":false},
                    "State":{"Status":"created","Running":false,"Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"StartedAt":raw,"FinishedAt":"","Error":"","ExitCode":128}});
                assert_eq!(
                    answer(&listener, "200 OK", "", body.to_string()).await,
                    format!("/v1.44/containers/{id}/json")
                );
            }
            // 助手容器连同匿名卷一起回收（v=true）；镜像声明的 VOLUME 不会在宿主残留。
            assert_eq!(
                answer(&listener, "204 No Content", "", String::new()).await,
                format!("/v1.44/containers/{id}?force=false&v=true")
            );
            assert_eq!(
                answer(
                    &listener,
                    "404 Not Found",
                    "",
                    json!({"message":"not found"}).to_string()
                )
                .await,
                format!("/v1.44/containers/{id}/json")
            );
        });
        assert!(task_reconcile(&service, task).await.is_err());
        assert!(has_unfinished(service.store.node_state(), None)?);
        task_reconcile(&service, task).await?;
        server.await?;
        task_reconcile(&service, task).await?;
        assert!(!has_unfinished(service.store.node_state(), None)?);
        Ok(())
    }

    #[tokio::test]
    async fn preflight_reports_the_local_image_and_branch_capabilities() {
        let (_root, service, socket) = service();
        let listener = UnixListener::bind(&socket).unwrap();
        let image = format!("sha256:{}", "a".repeat(64));
        let server = tokio::spawn(async move {
            probe_engine(&listener).await;
            assert_eq!(
                answer(
                    &listener,
                    "200 OK",
                    "",
                    json!([{"Id":image,"RepoTags":["xiaozhu674/game_container:steam-games-latest"]}])
                        .to_string()
                )
                .await,
                "/v1.44/images/json"
            );
            let digest = "a".repeat(64);
            assert_eq!(
                answer(
                    &listener,
                    "200 OK",
                    "",
                    json!({"Id":image,"Os":"linux","Architecture":"amd64"}).to_string()
                )
                .await,
                format!("/v1.44/images/sha256%3A{digest}/json")
            );
        });
        let limit = Duration::from_secs(5);
        let reply = timeout(limit, preflight_reply(&service))
            .await
            .unwrap()
            .unwrap();
        timeout(limit, server).await.unwrap().unwrap();
        assert_eq!(
            reply["imageId"],
            json!(format!("sha256:{}", "a".repeat(64)))
        );
        assert_eq!(reply["image"], json!(IMAGE));
        for capability in [
            "prefetchAppInfo",
            "betaBranch",
            "inspectAppInfo",
            "rootLayout",
            "disableSteamcmdSelfUpdate",
        ] {
            assert_eq!(reply[capability], Value::Bool(true), "{capability}");
        }
        assert_eq!(reply.as_object().unwrap().len(), 7);
    }

    #[tokio::test]
    async fn preflight_without_local_image_still_reports_capabilities() {
        let (_root, service, socket) = service();
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            probe_engine(&listener).await;
            assert_eq!(
                answer(
                    &listener,
                    "200 OK",
                    "",
                    json!([{"Id":format!("sha256:{}","b".repeat(64)),"RepoTags":["busybox:latest"]}])
                        .to_string()
                )
                .await,
                "/v1.44/images/json"
            );
        });
        let limit = Duration::from_secs(5);
        let reply = timeout(limit, preflight_reply(&service))
            .await
            .unwrap()
            .unwrap();
        timeout(limit, server).await.unwrap().unwrap();
        assert!(reply["imageId"].is_null());
        assert_eq!(reply["inspectAppInfo"], Value::Bool(true));
        assert_eq!(reply["betaBranch"], Value::Bool(true));
    }
}

async fn reconcile(service: &Service, nonce: Uuid) -> Result<()> {
    let record = Record::new(service, nonce)?;
    reconcile_record(service, record, nonce, false).await
}

async fn reconcile_record(
    service: &Service,
    record: Record,
    nonce: Uuid,
    minecraft: bool,
) -> Result<()> {
    let Some(mut journal) = record.load()? else {
        return Ok(());
    };
    ensure!(
        journal.nonce == nonce && journal.node == service.node && journal.minecraft == minecraft,
        "部署 helper 台账不属于此节点或原操作"
    );
    if journal.phase != Phase::Cleaned {
        let (engine, id) = engine(service).await?;
        ensure!(
            journal.engine_id == id,
            "当前 Docker Engine 不是原 Steam helper 所在 Engine"
        );
        if journal.container.is_none() {
            ensure!(
                journal.phase != Phase::Starting,
                "原启动缺少准确容器 ID，拒绝按标签推断"
            );
            let ids = engine
                .find_by_label(journal.keys().1, &nonce.to_string())
                .await?;
            ensure!(
                ids.len() == 1,
                "原 Steam helper 创建回执不确定，不能重放或释放目录"
            );
            journal.container = ids.into_iter().next();
            record.save(&journal)?;
        }
        if journal.phase == Phase::Removing {
            let container = journal.container.as_deref().context("原容器 ID 缺失")?;
            match engine.inspect(container).await {
                Err(error) if error.is_not_found() => record.phase(&mut journal, Phase::Cleaned)?,
                _ => anyhow::bail!("原 Steam helper 删除状态未知，未重发删除"),
            }
        } else {
            let container = inspect(&engine, &journal).await?;
            if journal.phase == Phase::Starting {
                if container.state.status == "created" {
                    if minecraft {
                        minecraft::verify_never_started(
                            service.store.node_state(),
                            &journal,
                            &container,
                        )?;
                    } else {
                        // inspect 已核对原 Engine、节点、nonce、镜像和容器属性；未启动时没有启动代次。
                        ensure!(
                            journal.container.as_ref() == Some(&container.id)
                                && !journal.stop_attempted
                                && journal.started_at.is_none()
                                && !container.state.running
                                && !container.state.paused
                                && !container.state.restarting
                                && !container.state.dead
                                && container.state.started_at == "0001-01-01T00:00:00Z",
                            "未证实原 Steam helper 从未启动；请核对原任务，未删除容器"
                        );
                    }
                    return remove(&engine, &record, &mut journal, &container).await;
                }
                journal.started_at = start_time(&container.state.started_at)
                    .map_err(|failure| anyhow::anyhow!(failure.message))?;
                ensure!(
                    journal.started_at.is_some(),
                    "原 Steam helper 的启动是否生效尚不能确定"
                );
                record.phase(&mut journal, Phase::Started)?;
            }
            stop_if_live(&engine, &record, &mut journal).await?;
            let container = inspect(&engine, &journal).await?;
            ensure!(
                matches!(container.state.status.as_str(), "exited" | "created"),
                "原 Steam helper 状态不能安全清理"
            );
            remove(&engine, &record, &mut journal, &container).await?;
        }
    }
    Ok(())
}

async fn send(stream: &mut BridgeStream, payload: &impl Serialize) -> Result<()> {
    let Value::Object(value) = serde_json::to_value(payload)? else {
        anyhow::bail!("Steam helper 事件不是对象")
    };
    stream.send_event(value).await?;
    Ok(())
}
