//! 正式包终端验收：通过独立节点的 gRPC 连真实 PTY／Docker，不操作宿主服务。

use anyhow::{Context, Result, bail, ensure};
use gsm_node_api::{AccessInfo, Connection, proto as p};
use p::{terminal_event::Frame as Event, terminal_request::Frame as Command};
use prost_types::{ListValue, Struct, Value, value::Kind};
use serde_json::{Value as Json, json};
use std::{
    env, fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Request, Streaming};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(40);
const ARGS: [&str; 3] = ["a b", "quote\"z", "left & right"];
const EXPECTED_ARGS: &str = r#"ARGS:["a b","quote\"z","left & right"]"#;

#[derive(Clone, Copy)]
enum Backend {
    Pty,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Docker,
}

impl Backend {
    fn plugin(self) -> &'static str {
        match self {
            Self::Pty => "process.native",
            Self::Docker => "process.docker",
        }
    }

    fn mode(self) -> &'static str {
        match self {
            Self::Pty => "pty",
            Self::Docker => "docker",
        }
    }
}

struct Site {
    access: PathBuf,
    endpoint: String,
    node_id: Uuid,
    backend: Backend,
    checkpoints: Vec<Checkpoint>,
}

struct Checkpoint {
    label: String,
    ready: PathBuf,
    resumed: PathBuf,
}

impl Site {
    fn read(backend: Backend) -> Result<Self> {
        ensure!(
            matches!(env::var("GSM_E2E_TERMINALS").as_deref(), Ok("isolated")),
            "必须显式设置 GSM_E2E_TERMINALS=isolated；禁止对生产节点运行"
        );
        let access = PathBuf::from(env::var_os("GSM_E2E_ACCESS").context("缺少验收接入文件")?);
        ensure!(
            access.is_absolute() && access.is_file(),
            "凭据须为现有绝对路径，只读使用"
        );
        let endpoint = AccessInfo::read(&access)?.endpoint.clone();
        let addr = endpoint
            .strip_prefix("https://")
            .or_else(|| endpoint.strip_prefix("http://"))
            .context("接入文件不是 HTTP(S)")?
            .trim_end_matches('/')
            .parse::<SocketAddr>()?;
        ensure!(
            addr.ip().is_loopback() && !matches!(addr.port(), 0 | 4941),
            "只可使用数字环回地址和非默认临时端口"
        );
        let node_id = env::var("GSM_E2E_PROCESS_NODE_ID")?.parse()?;
        let labels = env::var("GSM_E2E_TERMINALS_CHECKPOINTS").unwrap_or_default();
        let mut checkpoints = Vec::new();
        if !labels.is_empty() {
            let root = PathBuf::from(
                env::var_os("GSM_E2E_TERMINALS_CHECKPOINT_DIR")
                    .context("缺少生命周期检查点目录")?,
            );
            ensure!(
                root.is_absolute() && root.is_dir(),
                "检查点目录必须是已准备的隔离绝对目录"
            );
            for (index, label) in labels.split(',').enumerate() {
                ensure!(
                    index < 8
                        && label.len() <= 40
                        && (label.starts_with("agent-") || label.starts_with("worker-"))
                        && label.bytes().all(|c| c.is_ascii_lowercase() || c == b'-'),
                    "检查点标签须为 agent- 或 worker- 开头的小写字母和短横线（最多八个）"
                );
                let name = format!("{}-{index}-{label}", backend.mode());
                let ready = root.join(format!("{name}.ready"));
                let resumed = root.join(format!("{name}.resumed"));
                ensure!(
                    !ready.exists() && !resumed.exists(),
                    "检查点已有旧回执，请更换目录"
                );
                checkpoints.push(Checkpoint {
                    label: label.to_owned(),
                    ready,
                    resumed,
                });
            }
        }
        Ok(Self {
            access,
            endpoint,
            node_id,
            backend,
            checkpoints,
        })
    }

    async fn connect(&self) -> Result<Connection> {
        let access = AccessInfo::read(&self.access)?;
        ensure!(access.endpoint == self.endpoint, "验收端点已变，拒绝继续");
        let connection = timeout(WAIT, Connection::connect(&access)).await??;
        ensure!(
            node(&connection).await?.node_id.parse::<Uuid>()? == self.node_id,
            "实际节点身份与预期不符"
        );
        Ok(connection)
    }

    async fn generation(&self, connection: &Connection) -> Result<(String, u64)> {
        let mut client = p::plugin_management_service_client::PluginManagementServiceClient::new(
            connection.channel(),
        );
        let mut request = Request::new(());
        connection.authorize(&mut request);
        let inventory = timeout(WAIT, client.list_plugins(request))
            .await??
            .into_inner();
        ensure!(
            !inventory.installed.iter().any(|item| item
                .metadata
                .as_ref()
                .is_some_and(|meta| meta.plugin_id == "terminal.pty")),
            "独立 terminal.pty 不能安装，以证明实例终端独立可用"
        );
        let installed = inventory
            .installed
            .iter()
            .find(|item| {
                item.metadata
                    .as_ref()
                    .is_some_and(|meta| meta.plugin_id == self.backend.plugin())
            })
            .context("节点未安装目标插件")?;
        let generation = installed.worker_generation.context("目标 Worker 未就绪")?;
        println!(
            "{} 包摘要 {}，Worker 代次 {generation}",
            self.backend.plugin(),
            installed.package_digest
        );
        Ok((inventory.boot_id, generation))
    }

    async fn handoff(
        &self,
        before: &Connection,
        checkpoint: &Checkpoint,
        run: &p::RunRef,
        cursor: u64,
    ) -> Result<Connection> {
        let (boot, generation) = self.generation(before).await?;
        let mut marker = fs::File::create_new(&checkpoint.ready)?;
        writeln!(
            marker,
            "{} {boot} {generation} {} {} {cursor}",
            self.node_id, run.instance_id, run.run_id
        )?;
        println!(
            "请在隔离节点执行 {}，路由恢复后创建 {}",
            checkpoint.label,
            checkpoint.resumed.display()
        );
        timeout(Duration::from_secs(150), async {
            while !checkpoint.resumed.is_file() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("等待外层恢复确认超时")?;
        let after = self.connect().await?;
        let (new_boot, new_generation) = self.generation(&after).await?;
        if checkpoint.label.starts_with("agent-") {
            ensure!(boot != new_boot, "Agent 启动标识未变化");
        } else {
            ensure!(
                boot == new_boot && generation != new_generation,
                "Worker 未在同一 Agent 内更换代次"
            );
        }
        Ok(after)
    }
}

fn object(input: Json) -> Struct {
    let Json::Object(fields) = input else {
        unreachable!("fixture builds an object")
    };
    Struct {
        fields: fields
            .into_iter()
            .map(|(key, val)| (key, proto_value(val)))
            .collect(),
    }
}

fn proto_value(input: Json) -> Value {
    let kind = match input {
        Json::Null => Kind::NullValue(0),
        Json::Bool(v) => Kind::BoolValue(v),
        Json::Number(v) => Kind::NumberValue(v.as_f64().expect("fixture number")),
        Json::String(v) => Kind::StringValue(v),
        Json::Array(v) => Kind::ListValue(ListValue {
            values: v.into_iter().map(proto_value).collect(),
        }),
        v @ Json::Object(_) => Kind::StructValue(object(v)),
    };
    Value { kind: Some(kind) }
}

fn field<'a>(object: &'a Struct, key: &str) -> Result<&'a Kind> {
    object
        .fields
        .get(key)
        .and_then(|v| v.kind.as_ref())
        .with_context(|| format!("缺少 {key} 字段"))
}

fn text<'a>(object: &'a Struct, key: &str) -> Result<&'a str> {
    let Kind::StringValue(s) = field(object, key)? else {
        bail!("{key} 不是字符串")
    };
    Ok(s)
}

fn record<'a>(object: &'a Struct, key: &str) -> Result<&'a Struct> {
    let Kind::StructValue(s) = field(object, key)? else {
        bail!("{key} 不是对象")
    };
    Ok(s)
}

fn count(object: &Struct, key: &str) -> Result<usize> {
    let Kind::ListValue(list) = field(object, key)? else {
        bail!("{key} 不是数组")
    };
    Ok(list.values.len())
}

fn target(id: &str, run: Option<&str>) -> Json {
    match run {
        Some(run) => json!({"instanceId":id, "runId":run}),
        None => json!({"instanceId":id}),
    }
}

async fn node(conn: &Connection) -> Result<p::NodeInfo> {
    let mut client = p::node_service_client::NodeServiceClient::new(conn.channel());
    let mut request = Request::new(());
    conn.authorize(&mut request);
    Ok(timeout(WAIT, client.get_node_info(request))
        .await??
        .into_inner())
}

async fn invoke(
    conn: &Connection,
    backend: Backend,
    action: &str,
    input: Json,
) -> Result<p::InvokeReply> {
    let mut client = p::plugin_service_client::PluginServiceClient::new(conn.channel());
    let key = Uuid::new_v4().to_string();
    let mut request = Request::new(p::InvokeRequest {
        request_id: key.clone(),
        plugin_id: backend.plugin().into(),
        action: action.into(),
        input: Some(object(input)),
    });
    conn.authorize(&mut request);
    let reply = timeout(WAIT, client.invoke(request)).await??.into_inner();
    ensure!(reply.request_id == key, "{action} 回执未绑定原请求");
    Ok(reply)
}

async fn immediate(
    conn: &Connection,
    backend: Backend,
    action: &str,
    input: Json,
) -> Result<Struct> {
    let reply = invoke(conn, backend, action, input)
        .await
        .with_context(|| action.to_owned())?;
    ensure!(reply.task.is_none(), "{action} 意外返回异步任务");
    reply.output.with_context(|| format!("{action} 无输出"))
}

async fn task(
    conn: &Connection,
    backend: Backend,
    action: &str,
    input: Json,
) -> Result<p::TaskStatus> {
    let submitted = invoke(conn, backend, action, input)
        .await?
        .task
        .with_context(|| format!("{action} 没有持久任务"))?;
    ensure!(
        submitted.plugin_id == backend.plugin()
            && submitted.action == action
            && !submitted.task_id.is_empty(),
        "{action} 任务身份不符"
    );
    timeout(WAIT, async {
        let mut client = p::task_service_client::TaskServiceClient::new(conn.channel());
        loop {
            let mut request = Request::new(p::GetTaskRequest {
                lookup: Some(p::get_task_request::Lookup::TaskId(
                    submitted.task_id.clone(),
                )),
            });
            conn.authorize(&mut request);
            let status = client.get_task(request).await?.into_inner();
            ensure!(
                status.task_id == submitted.task_id
                    && status.request_id == submitted.request_id
                    && status.plugin_id == submitted.plugin_id
                    && status.action == action,
                "GetTask 返回不同任务"
            );
            match p::TaskState::try_from(status.state)? {
                p::TaskState::Queued | p::TaskState::Running => {
                    sleep(Duration::from_millis(80)).await
                }
                _ => return Ok(status),
            }
        }
    })
    .await
    .with_context(|| format!("{action} 任务不及时结束"))?
}

fn succeeded(status: p::TaskStatus) -> Result<Struct> {
    ensure!(
        p::TaskState::try_from(status.state)? == p::TaskState::Succeeded,
        "{} 任务未成功：{:?} / {:?}",
        status.action,
        p::TaskState::try_from(status.state)?,
        status.error
    );
    status.output.context("成功任务无动作输出")
}

#[derive(Debug, PartialEq)]
struct Live {
    run: p::RunRef,
    owner: String,
    started: String,
}

fn live(backend: Backend, id: &str, item: &Struct) -> Result<Live> {
    let run = record(item, "run")?;
    ensure!(
        text(item, "instanceId")? == id
            && text(item, "state")? == "running"
            && text(run, "state")? == "running"
            && text(run, "mode")? == backend.mode(),
        "没有返回指定实例的活动终端运行"
    );
    let run_id = text(run, "runId")?.parse::<Uuid>()?.to_string();
    let (owner, started) = match backend {
        Backend::Pty => {
            let Kind::NumberValue(pid) = field(run, "pid")? else {
                bail!("PTY 运行缺少真实 PID")
            };
            let Kind::NumberValue(started) = field(run, "startedAtMs")? else {
                bail!("PTY 运行缺少启动时间")
            };
            ensure!(*pid > 0.0 && *started > 0.0, "PTY 运行身份无效");
            (pid.to_string(), started.to_string())
        }
        Backend::Docker => {
            let owner = text(run, "containerId")?;
            let started = text(run, "startedAt")?;
            ensure!(
                owner.len() == 64
                    && owner.bytes().all(|b| b.is_ascii_hexdigit())
                    && !started.is_empty(),
                "Docker 运行缺少实际容器 ID 或 Engine 启动时间"
            );
            (owner.to_owned(), started.to_owned())
        }
    };
    Ok(Live {
        run: p::RunRef {
            instance_id: format!("{}:{id}", backend.plugin()),
            run_id,
        },
        owner,
        started,
    })
}

struct Terminal {
    tx: mpsc::Sender<p::TerminalRequest>,
    rx: Streaming<p::TerminalEvent>,
    cursor: u64,
    tail: Vec<u8>,
    gap_count: usize,
}

impl Terminal {
    async fn offer(conn: &Connection, run: &p::RunRef, cursor: u64) -> Result<Self> {
        let mut client = p::terminal_service_client::TerminalServiceClient::new(conn.channel());
        let (tx, requests) = mpsc::channel(4);
        tx.try_send(p::TerminalRequest {
            frame: Some(Command::Open(p::Subscription {
                run: Some(run.clone()),
                after_seq: Some(cursor),
            })),
        })?;
        let mut request = Request::new(ReceiverStream::new(requests));
        conn.authorize(&mut request);
        let rx = timeout(WAIT, client.attach(request)).await??.into_inner();
        Ok(Self {
            tx,
            rx,
            cursor,
            tail: Vec::new(),
            gap_count: 0,
        })
    }

    async fn connect(conn: &Connection, run: &p::RunRef, cursor: u64) -> Result<Self> {
        let mut terminal = Self::offer(conn, run, cursor).await?;
        ensure!(
            timeout(WAIT, terminal.next()).await?? == Event::Attached(run.clone()),
            "终端没有附着到精确运行代次"
        );
        Ok(terminal)
    }

    async fn send(&self, frame: Command) -> Result<()> {
        timeout(
            WAIT,
            self.tx.send(p::TerminalRequest { frame: Some(frame) }),
        )
        .await??;
        Ok(())
    }

    async fn next(&mut self) -> Result<Event> {
        let event = self
            .rx
            .message()
            .await?
            .and_then(|msg| msg.frame)
            .context("终端流未提供预期事件")?;
        match &event {
            Event::Output(output) => {
                ensure!(
                    !output.data.is_empty() && self.cursor.checked_add(1) == Some(output.seq),
                    "输出序号未连续推进，且未事先收到 Gap"
                );
                self.cursor = output.seq;
                self.tail.extend(&output.data);
                if self.tail.len() > 64 * 1024 {
                    self.tail.drain(..self.tail.len() - 32 * 1024);
                }
            }
            Event::Gap(gap) => {
                ensure!(
                    gap.first_available_seq > self.cursor.saturating_add(1),
                    "Gap 没有声明真正的缺失范围"
                );
                self.cursor = gap.first_available_seq - 1;
                self.tail.clear();
                self.gap_count += 1;
            }
            _ => (),
        }
        Ok(event)
    }

    fn screen(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.tail)
    }

    async fn wait_text(&mut self, marker: &str) -> Result<()> {
        timeout(WAIT, async {
            while !self.screen().contains(marker) {
                match self.next().await? {
                    Event::Output(_) | Event::Gap(_) => (),
                    other => bail!("等候探针标记 {marker} 时收到 {other:?}"),
                }
            }
            Ok(())
        })
        .await
        .with_context(|| format!("探针未输出 {marker}"))?
    }

    async fn accepted(&mut self, id: u64, command: &str) -> Result<()> {
        self.send(Command::Input(p::Input {
            id,
            data: format!("{command}\r").into_bytes(),
        }))
        .await?;
        timeout(WAIT, async {
            loop {
                match self.next().await? {
                    Event::AcceptedInputId(actual) => {
                        ensure!(actual == id, "输入回执没有对应本次输入");
                        return Ok(());
                    }
                    Event::Output(_) | Event::Gap(_) => (),
                    other => bail!("等候输入回执时收到 {other:?}"),
                }
            }
        })
        .await
        .context("未确认输入字节")?
    }

    async fn dimensions(&mut self, id: u64, cols: u32, rows: u32) -> Result<()> {
        self.send(Command::Resize(p::Resize { id, cols, rows }))
            .await?;
        timeout(WAIT, async {
            loop {
                match self.next().await? {
                    Event::Resized(reply) => {
                        ensure!(
                            reply.id == id
                                && reply.applied
                                && reply.cols == cols
                                && reply.rows == rows
                                && reply.error.is_empty(),
                            "尺寸回执失败：{reply:?}"
                        );
                        return Ok(());
                    }
                    Event::Output(_) | Event::Gap(_) => (),
                    other => bail!("等候尺寸回执时收到 {other:?}"),
                }
            }
        })
        .await
        .context("未确认实际尺寸调整")??;
        self.accepted(id + 1, "size").await?;
        self.wait_text(&format!("SIZE:{cols}x{rows}")).await
    }

    async fn interactive(&mut self, id: u64) -> Result<()> {
        let challenge = format!("challenge-{}", Uuid::new_v4().simple());
        self.accepted(id, &challenge).await?;
        self.wait_text(&format!("INPUT:{challenge}")).await
    }

    async fn exited(&mut self, forbidden_nonce: Option<&str>) -> Result<()> {
        timeout(WAIT, async {
            loop {
                match self.next().await? {
                    Event::Exited(_) => return Ok(()),
                    Event::Output(_) | Event::Gap(_) => ensure!(
                        !forbidden_nonce.is_some_and(|nonce| self.screen().contains(nonce)),
                        "旧运行流收到新代次探针输出"
                    ),
                    other => bail!("等候退出时收到 {other:?}"),
                }
            }
        })
        .await
        .context("终端未报告运行退出")?
    }
}

fn nonce(screen: &str) -> Result<String> {
    let (_, tail) = screen.split_once("READY:").context("探针未输出 READY")?;
    let nonce = tail
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect::<String>();
    ensure!(nonce.len() == 16, "探针挑战不完整");
    Ok(nonce)
}

fn state(screen: &str, nonce: &str) -> Option<u64> {
    let tag = format!("STATE:{nonce}:");
    screen
        .match_indices(&tag)
        .filter_map(|(index, _)| {
            let tail = &screen[index + tag.len()..];
            let end = tail.find(|c: char| !c.is_ascii_digit())?;
            tail[..end].parse::<u64>().ok()
        })
        .max()
}

async fn progress(terminal: &mut Terminal, nonce: &str, minimum: u64) -> Result<u64> {
    timeout(WAIT, async {
        loop {
            if let Some(current) = state(&terminal.screen(), nonce).filter(|n| *n > minimum) {
                return Ok(current);
            }
            match terminal.next().await? {
                Event::Output(_) | Event::Gap(_) => (),
                other => bail!("原探针未继续运行，返回 {other:?}"),
            }
        }
    })
    .await
    .context("原探针内存计数未继续推进")?
}

async fn reject_old_or_read_only(
    conn: &Connection,
    backend: Backend,
    run: &p::RunRef,
    new_nonce: &str,
) -> Result<()> {
    let first = async {
        let mut terminal = Terminal::offer(conn, run, 0).await?;
        let first = timeout(WAIT, terminal.next()).await??;
        Ok::<_, anyhow::Error>((terminal, first))
    }
    .await;
    match first {
        Err(error)
            if matches!(backend, Backend::Docker)
                && error
                    .downcast_ref::<tonic::Status>()
                    .is_some_and(|status| status.code() == Code::NotFound) =>
        {
            Ok(())
        }
        Err(error) => Err(error).context("旧终端必须明确拒绝或绑定旧历史"),
        Ok((mut terminal, first)) => {
            ensure!(
                first == Event::Attached(run.clone()),
                "旧运行请求被路由到新 RunRef"
            );
            terminal.exited(Some(new_nonce)).await?;
            if matches!(backend, Backend::Pty) {
                ensure!(
                    terminal.screen().contains("FLOOD:DONE"),
                    "旧 PTY 缺失已确认的输出尾部"
                );
            }
            Ok(())
        }
    }
}

#[derive(Default)]
struct EndpointProof {
    port: Option<u16>,
    mount: Option<PathBuf>,
    token: String,
}

impl EndpointProof {
    fn prepare(&self) -> Result<()> {
        if let Some(path) = &self.mount {
            ensure!(
                fs::read_dir(path)?.next().is_none(),
                "Docker 挂载必须使用空的隔离目录"
            );
            let mut file = fs::File::create_new(path.join("input.txt"))?;
            file.write_all(self.token.as_bytes())?;
        }
        Ok(())
    }

    fn mount_retained(&self) -> Result<()> {
        if let Some(path) = &self.mount {
            for file in ["input.txt", "output.txt"] {
                let token = fs::read_to_string(path.join(file))?;
                ensure!(
                    token.trim_end() == self.token,
                    "挂载见证 {file} 未保留原数据"
                );
            }
        }
        Ok(())
    }

    async fn probe(&self) -> Result<()> {
        if let Some(port) = self.port {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let probe = format!("probe-{}\n", Uuid::new_v4().simple());
            timeout(WAIT, async {
                loop {
                    let challenge = probe.clone();
                    let result = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
                        let mut client =
                            TcpStream::connect_timeout(&addr, Duration::from_millis(300))?;
                        client.set_read_timeout(Some(Duration::from_secs(1)))?;
                        client.set_write_timeout(Some(Duration::from_secs(1)))?;
                        client.write_all(challenge.as_bytes())?;
                        let mut data = vec![0; challenge.len()];
                        client.read_exact(&mut data)?;
                        Ok(data == challenge.as_bytes())
                    })
                    .await?;
                    match result {
                        Ok(true) => return Ok::<_, anyhow::Error>(()),
                        Ok(false) => bail!("发布端口未返回本次随机挑战"),
                        Err(_) => sleep(Duration::from_millis(100)).await,
                    }
                }
            })
            .await
            .context("Docker 发布端口未连接到夹具")??;
        }
        self.mount_retained()
    }
}

async fn identity(stream: &mut Terminal, backend: Backend) -> Result<String> {
    if matches!(backend, Backend::Docker) {
        // Engine 实时 attach 才开始采集；先见到周期标记，再索取同进程启动信息。
        stream.wait_text("STATE:").await?;
        stream.accepted(1, "fixture-info").await?;
    }
    stream.wait_text(EXPECTED_ARGS).await?;
    nonce(&stream.screen())
}

async fn scenario(
    site: &Site,
    conn: &mut Connection,
    id: &str,
    proof: &EndpointProof,
) -> Result<()> {
    let backend = site.backend;
    let original = live(
        backend,
        id,
        &succeeded(task(conn, backend, "instance.start", target(id, None)).await?)?,
    )?;
    let mut stream = Terminal::connect(conn, &original.run, 0).await?;
    let marker = identity(&mut stream, backend).await?;
    proof.probe().await?;
    if matches!(backend, Backend::Pty) {
        stream.accepted(1, "size").await?;
        stream.wait_text("SIZE:86x27").await?;
    }
    stream.dimensions(10, 93, 31).await?;
    stream.interactive(12).await?;
    let current = progress(&mut stream, &marker, 0).await?;
    let cursor = stream.cursor;
    drop(stream);
    let mut stream = Terminal::connect(conn, &original.run, cursor).await?;
    let mut current = progress(&mut stream, &marker, current).await?;
    if matches!(backend, Backend::Pty) {
        ensure!(
            stream.gap_count == 0,
            "短暂断开后可保留的原生终端输出出现缺口"
        );
    }
    stream.interactive(1).await?;
    stream.dimensions(2, 92, 29).await?;

    for (index, checkpoint) in site.checkpoints.iter().enumerate() {
        if let Some(observed) = state(&stream.screen(), &marker) {
            current = current.max(observed);
        }
        let cursor = stream.cursor;
        drop(stream);
        *conn = site
            .handoff(conn, checkpoint, &original.run, cursor)
            .await?;
        let observed = immediate(conn, backend, "instance.get", target(id, None)).await?;
        ensure!(
            live(backend, id, &observed)? == original,
            "组件切换更改了原运行、所有者身份或启动时间"
        );
        stream = Terminal::connect(conn, &original.run, cursor).await?;
        current = progress(&mut stream, &marker, current).await?;
        stream.interactive(1).await?;
        // 旧 Worker 强停时 Runner 仍可能持有旧尺寸租约；逐步缩小避免其干扰。
        stream
            .dimensions(2, 90 - index as u32, 28 - index as u32)
            .await?;
        println!(
            "{} 后原代次 {} 心跳 {current}，终端游标 {}",
            checkpoint.label, original.run.run_id, stream.cursor
        );
    }

    let prior = stream.cursor;
    stream.accepted(30, "flood").await?;
    stream.wait_text("FLOOD:DONE").await?;
    ensure!(stream.cursor > prior, "大量输出未推进游标");
    drop(stream);
    let mut stream = Terminal::connect(conn, &original.run, prior).await?;
    let notice = timeout(WAIT, stream.next()).await??;
    ensure!(
        matches!(notice, Event::Gap(_)),
        "淘汰历史后未报告明确 Gap：{notice:?}"
    );
    stream.wait_text("FLOOD:DONE").await?;
    stream.interactive(1).await?;
    drop(stream);

    let replacement = live(
        backend,
        id,
        &succeeded(
            task(
                conn,
                backend,
                "instance.restart",
                target(id, Some(&original.run.run_id)),
            )
            .await?,
        )?,
    )?;
    ensure!(
        replacement.run.run_id != original.run.run_id,
        "重启复用了旧运行代次"
    );
    if matches!(backend, Backend::Docker) {
        ensure!(
            replacement.owner == original.owner && replacement.started != original.started,
            "同容器重启未保留容器 ID，或 Engine 启动时间未变化"
        );
    }
    let mut stream = Terminal::connect(conn, &replacement.run, 0).await?;
    let new_marker = identity(&mut stream, backend).await?;
    ensure!(new_marker != marker, "重启没有产生新探针内存状态");
    proof.probe().await?;
    reject_old_or_read_only(conn, backend, &original.run, &new_marker).await?;
    let stale = task(
        conn,
        backend,
        "instance.stop",
        target(id, Some(&original.run.run_id)),
    )
    .await?;
    ensure!(
        p::TaskState::try_from(stale.state)? == p::TaskState::Failed
            && stale.error.as_ref().is_some_and(|error| !error.is_empty()),
        "旧运行停止未明确失败"
    );
    ensure!(
        live(
            backend,
            id,
            &immediate(conn, backend, "instance.get", target(id, None)).await?
        )? == replacement,
        "旧运行停止后新实例状态发生变化"
    );
    stream.interactive(10).await?;
    stream.dimensions(11, 92, 32).await?;
    let stopped = succeeded(
        task(
            conn,
            backend,
            "instance.stop",
            target(id, Some(&replacement.run.run_id)),
        )
        .await?,
    )?;
    let stopped_run = record(&stopped, "run")?;
    ensure!(
        matches!(text(&stopped, "state")?, "stopped" | "exited")
            && text(stopped_run, "runId")? == replacement.run.run_id
            && matches!(field(stopped_run, "exitedAtMs")?, Kind::NumberValue(timestamp) if *timestamp > 0.0),
        "显式停止未确认对应代次退出"
    );
    stream.exited(None).await?;
    println!(
        "{} 已验收真实输入、尺寸、原代次续读、缺口、旧代次保护和明确退出",
        backend.plugin()
    );
    Ok(())
}

async fn cleanup(conn: &Connection, backend: Backend, id: &str) -> Result<()> {
    let item = immediate(conn, backend, "instance.get", target(id, None)).await?;
    match text(&item, "state")? {
        "running" => {
            let run = text(record(&item, "run")?, "runId")?;
            succeeded(task(conn, backend, "instance.stop", target(id, Some(run))).await?)?;
        }
        "stopped" | "exited" => (),
        state => bail!("实例 {id} 状态 {state}，不强行删除"),
    }
    match backend {
        Backend::Pty => {
            immediate(conn, backend, "instance.delete", target(id, None)).await?;
        }
        Backend::Docker => {
            succeeded(task(conn, backend, "instance.delete", target(id, None)).await?)?;
        }
    }
    let list = immediate(conn, backend, "instance.list", json!({})).await?;
    ensure!(count(&list, "instances")? == 0, "验收结束后实例基线不为空");
    Ok(())
}

async fn run(backend: Backend, config: Json, proof: EndpointProof) -> Result<()> {
    let site = Site::read(backend)?;
    let mut conn = site.connect().await?;
    let node = node(&conn).await?;
    site.generation(&conn).await?;
    println!(
        "验收节点 {}，Agent {}，启动标识 {}",
        node.node_id, node.agent_version, node.boot_id
    );
    ensure!(
        count(
            &immediate(&conn, backend, "instance.list", json!({})).await?,
            "instances"
        )? == 0,
        "独立测试节点已有实例，拒绝执行"
    );
    proof.prepare()?;
    let name = format!("terminal-release-{}", Uuid::new_v4());
    let created = immediate(
        &conn,
        backend,
        "instance.save",
        json!({"name":name, "config":config}),
    )
    .await?;
    let id = text(&created, "instanceId")?.parse::<Uuid>()?.to_string();
    let verdict = scenario(&site, &mut conn, &id, &proof).await;
    let cleanup = cleanup(&conn, backend, &id).await;
    if let Err(error) = verdict {
        if let Err(cleanup_error) = cleanup {
            eprintln!("验收实例 {id} 另有清理失败：{cleanup_error:#}");
        }
        return Err(error);
    }
    cleanup?;
    proof.mount_retained()
}

#[tokio::test]
#[ignore = "仅对独立正式包节点运行，会创建和停止真实原生 PTY"]
async fn native_pty_release() -> Result<()> {
    let probe = env::var("GSM_E2E_TERMINALS_PTY_PROBE").context("缺少编译后的 PTY 探针路径")?;
    let path = PathBuf::from(&probe);
    ensure!(
        path.is_absolute() && path.is_file(),
        "PTY 探针必须是同机已有的绝对路径"
    );
    run(
        Backend::Pty,
        json!({"mode":"pty", "program":probe, "args":ARGS, "cols":86, "rows":27}),
        EndpointProof::default(),
    )
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "仅对隔离节点及已有离线 shell 镜像运行，将创建和删除一个真实容器"]
async fn docker_late_attach_release() -> Result<()> {
    docker_after_exit(false).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "仅配合隔离 Engine 的外部抢先启动代理，验证不混入外部代次的输出"]
async fn docker_competing_start_release() -> Result<()> {
    docker_after_exit(true).await
}

#[cfg(target_os = "linux")]
async fn docker_after_exit(competing: bool) -> Result<()> {
    ensure!(
        env::var("GSM_E2E_TERMINALS_DOCKER")? == "isolated",
        "未确认隔离 Engine"
    );
    let image = env::var("GSM_E2E_TERMINALS_DOCKER_SHELL_IMAGE")?;
    ensure!(
        image
            .strip_prefix("sha256:")
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        "需要已存在的离线 shell 镜像 ID"
    );
    let backend = Backend::Docker;
    let site = Site::read(backend)?;
    let conn = site.connect().await?;
    site.generation(&conn).await?;
    ensure!(
        count(
            &immediate(&conn, backend, "instance.list", json!({})).await?,
            "instances"
        )? == 0,
        "独立测试节点已有实例，拒绝执行"
    );
    let script = r#"set -eu
n=1
if [ -f /tmp/gsm-run ]; then n=2; fi
echo "$n" > /tmp/gsm-run
echo "FIRST-$n"
if [ "$n" = 2 ]; then sleep 4; fi
echo "LAST-$n" >&2
exit 17"#;
    let created = immediate(
        &conn,
        backend,
        "instance.save",
        json!({
            "name":format!("late-{}", Uuid::new_v4()),
            "config":{"mode":"docker", "image":image,"args":["/bin/sh","-c",script]}
        }),
    )
    .await?;
    let id = text(&created, "instanceId")?.parse::<Uuid>()?.to_string();
    let verdict: Result<()> = async {
        let mut previous = None;
        // 争用夹具在唯一一次受管 /start 发出后，先让同一容器外部启动并完整退出一代。
        for n in (if competing { 2 } else { 1 })..=2 {
            let started = succeeded(task(&conn, backend, "instance.start", target(&id,None)).await?)?;
            let run = record(&started, "run")?;
            let run_id = text(run, "runId")?.parse::<Uuid>()?.to_string();
            let container = text(run, "containerId")?;
            let stamp = text(run, "startedAt")?;
            if let Some((ref old_id,ref old_container,ref old_stamp)) = previous {
                ensure!(old_id != &run_id && old_container == container && old_stamp != stamp, "未在原容器启动新代次");
            }
            previous = Some((run_id.clone(),container.to_owned(),stamp.to_owned()));
            // 在退出已由 Engine 核实前不打开终端，也不靠重发启动补偿。
            timeout(WAIT, async {
                loop {
                    let observed = immediate(&conn,backend,"instance.get",target(&id,None)).await?;
                    let current = record(&observed,"run")?;
                    ensure!(text(current,"runId")? == run_id, "等待期间已换代");
                    if text(current,"state")? == "exited" { return Ok::<_,anyhow::Error>(()); }
                    sleep(Duration::from_millis(150)).await;
                }
            }).await??;
            let reference = p::RunRef{instance_id:format!("process.docker:{id}"),run_id};
            let mut terminal = Terminal::connect(&conn,&reference,0).await?;
            loop {
                match timeout(WAIT, terminal.next()).await?? {
                    Event::Output(_) if !competing => (),
                    Event::Gap(_) if competing => (),
                    Event::Exited(exit) if exit.exit_code == Some(17) => break,
                    other => bail!("第 {n} 代缺口、错误退出或意外事件：{other:?}"),
                }
            }
            let screen = terminal.screen().replace('\r', "");
            if competing {
                ensure!(terminal.gap_count > 0 && screen.is_empty(), "争用后没有明确缺口或混入外部字节");
            } else {
                ensure!(screen == format!("FIRST-{n}\nLAST-{n}\n"), "第 {n} 代输出截断、重复或串代：{screen:?}");
            }
            let mut resumed = Terminal::connect(&conn,&reference,terminal.cursor).await?;
            ensure!(matches!(timeout(WAIT,resumed.next()).await??,Event::Exited(exit) if exit.exit_code==Some(17)),"末游标接回重复输出或遗漏退出");
            println!("无订阅退出后回放：容器 {container} 代次 {} 序号 {}，缺口 {}，退出码 17",reference.run_id,terminal.cursor,terminal.gap_count);
        }
        Ok(())
    }.await;
    cleanup(&conn, backend, &id)
        .await
        .with_context(|| format!("清理实例 {id} 失败，测试结果：{verdict:?}"))?;
    verdict
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "仅对专用正式包节点和隔离 Docker Engine 运行，会创建和删除真实容器"]
async fn docker_pty_release() -> Result<()> {
    ensure!(
        matches!(
            env::var("GSM_E2E_TERMINALS_DOCKER").as_deref(),
            Ok("isolated")
        ),
        "必须显式确认 GSM_E2E_TERMINALS_DOCKER=isolated，禁止连接正式 Docker Engine"
    );
    let image = env::var("GSM_E2E_TERMINALS_DOCKER_IMAGE")
        .context("缺少隔离 Engine 上已存在的探针镜像 ID")?;
    ensure!(
        image
            .strip_prefix("sha256:")
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())),
        "Docker 验收必须用已存在的 sha256 镜像 ID，不拉取镜像"
    );
    let port = env::var("GSM_E2E_TERMINALS_DOCKER_HOST_PORT")
        .ok()
        .map(|s| s.parse::<u16>())
        .transpose()?;
    ensure!(
        !port.is_some_and(|port| port < 1024 || port == 4941),
        "Docker 验收端口须为独立的非特权临时端口"
    );
    let mount = env::var_os("GSM_E2E_TERMINALS_DOCKER_MOUNT").map(PathBuf::from);
    if let Some(path) = &mount {
        ensure!(
            path.is_absolute()
                && path.is_dir()
                && path.file_name().is_some()
                && fs::canonicalize(path)? == *path,
            "Docker 测试挂载须为已准备的空隔离绝对路径，不允许链接或父目录组件"
        );
    }
    let ports = port
        .into_iter()
        .map(|port| json!({"hostIp":"127.0.0.1", "hostPort":port, "containerPort":8080}))
        .collect::<Vec<_>>();
    let mounts = mount
        .as_ref()
        .into_iter()
        .map(|path| -> Result<Json> {
            let source = path.to_str().context("Docker 隔离挂载路径须为 UTF-8")?;
            Ok(json!({"source":source, "target":"/gsm-data", "readOnly":false}))
        })
        .collect::<Result<Vec<_>>>()?;
    let proof = EndpointProof {
        port,
        mount,
        token: format!("mount-{}", Uuid::new_v4().simple()),
    };
    run(
        Backend::Docker,
        json!({"mode":"docker", "image":image, "args":ARGS, "ports":ports, "mounts":mounts}),
        proof,
    )
    .await
}
