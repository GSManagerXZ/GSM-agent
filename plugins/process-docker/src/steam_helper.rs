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
    protocol::{HelperControl, HelperEvent, RunRequest, Stage},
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
                send(&mut stream, &json!({"safe":safe})).await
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
    let entries = match fs::read_dir(root) {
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
            if journal.task_id == task && journal.phase != Phase::Cleaned {
                nonces.push(journal.nonce);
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
    let (engine, _) = engine(service).await?;
    let image_id = engine.steam_image().await?;
    send(
        stream,
        &json!({"imageId":image_id,"image":steam::IMAGE,"prefetchAppInfo":true}),
    )
    .await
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
    if !matches!(request.stage, Stage::Download { .. }) {
        return Ok(None);
    }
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
    let install_dir = match request.stage {
        Stage::Login | Stage::VerifyLogin => Some(Path::new("/var/lib/gsm-steam")),
        Stage::Download { .. } => work_dir.as_ref().map(|_| Path::new("/data/server")),
        Stage::Probe => None,
    };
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
    engine
        .delete(&container.id)
        .await
        .context("删除原 Steam helper 的结果未知")?;
    ensure!(
        matches!(engine.inspect(&container.id).await, Err(ref error) if error.is_not_found()),
        "没有确认原 Steam helper 容器已清理"
    );
    record.phase(journal, Phase::Cleaned)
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
