//! 正式包验收；只能在同机、空实例的独立测试节点显式运行。
//! 先准备仅供验收且服务账号可写的四个空工作目录，见 `Settings::read`。
//! 生命周期检查点由外层按安装入口操作，本驱动不启停服务或更新安装。

use anyhow::{Context, Result, bail, ensure};
use gsm_node_api::{AccessInfo, Connection, proto as p};
use prost_types::{ListValue, Struct, Value, value::Kind};
use std::{
    env, fs,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{sleep, timeout};
use tonic::{Code, Request};
use uuid::Uuid;

const PLUGIN: &str = "process.native";
const WAIT: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(100);
const LITERALS: [&str; 5] = ["a b", "quote\"z", "left & right", "", "backslash \\"];
const NATURAL_FLOOD: usize = 96 * 1024;
const SILENT_FLOOD: usize = 160 * 1024;
const DIRS: [&str; 4] = [
    "primary work",
    "restarted work",
    "other work",
    "natural work",
];

struct Settings {
    access: PathBuf,
    node_id: Uuid,
    endpoint: String,
    probe: String,
    root: PathBuf,
    checkpoints: Vec<String>,
}

impl Settings {
    fn read() -> Result<Self> {
        ensure!(
            env::var("GSM_E2E_PROCESS").as_deref() == Ok("isolated"),
            "仅可对独立正式包验收节点设置 GSM_E2E_PROCESS=isolated，禁止连接生产实例"
        );
        let access = PathBuf::from(env::var_os("GSM_E2E_ACCESS").context("缺少 GSM_E2E_ACCESS")?);
        let root = PathBuf::from(env::var_os("GSM_E2E_PROCESS_DIR").context("缺少验收工作目录")?);
        let probe = env::var("GSM_E2E_PROCESS_PROBE").context("缺少真实探针程序路径")?;
        let node_id = env::var("GSM_E2E_PROCESS_NODE_ID")?.parse::<Uuid>()?;
        let endpoint = AccessInfo::read(&access)?.endpoint.clone();
        let addr = endpoint
            .strip_prefix("https://")
            .or_else(|| endpoint.strip_prefix("http://"))
            .context("验收接入地址不是 HTTP(S)")?
            .trim_end_matches('/')
            .parse::<SocketAddr>()
            .context("必须使用数字形式的环回 IP 和显式临时端口")?;
        ensure!(
            addr.ip().is_loopback() && !matches!(addr.port(), 0 | 4941),
            "禁止使用非环回、零或产品默认端口"
        );
        ensure!(
            access.is_absolute() && access.is_file(),
            "凭据须为已有的绝对文件路径"
        );
        ensure!(
            Path::new(&probe).is_absolute() && Path::new(&probe).is_file(),
            "探针须为同机已有的绝对路径"
        );
        ensure!(
            root.is_absolute() && root.is_dir(),
            "工作根须为已准备的绝对目录"
        );
        let root = fs::canonicalize(root)?;
        let canonical_probe = fs::canonicalize(&probe)?;
        let canonical_access = fs::canonicalize(&access)?;
        for name in DIRS {
            let dir = root.join(name);
            ensure!(
                dir.is_dir()
                    && fs::canonicalize(&dir)? == dir
                    && fs::read_dir(&dir)?.next().is_none(),
                "验收工作目录须为已创建的空目录（且不是链接）：{}",
                dir.display()
            );
            ensure!(
                !canonical_probe.starts_with(&dir) && !canonical_access.starts_with(&dir),
                "验收凭据及程序不能放在工作目录中"
            );
        }
        let checkpoints = env::var("GSM_E2E_PROCESS_CHECKPOINTS")
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        ensure!(checkpoints.len() <= 8, "最多支持八个检查点");
        for (index, label) in checkpoints.iter().enumerate() {
            ensure!(
                (label.starts_with("agent-") || label.starts_with("worker-"))
                    && label.len() <= 40
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'-'),
                "检查点名须为 agent- 或 worker- 开头的小写英文标签"
            );
            for suffix in ["ready", "resumed"] {
                ensure!(
                    !root.join(format!("{index}-{label}.{suffix}")).exists(),
                    "发现旧检查点，请使用新目录"
                );
            }
        }
        Ok(Self {
            access,
            node_id,
            endpoint,
            probe,
            root,
            checkpoints,
        })
    }

    async fn connect(&self) -> Result<Connection> {
        let access = AccessInfo::read(&self.access)?;
        ensure!(
            access.endpoint == self.endpoint,
            "验收接入地址变更，拒绝连接"
        );
        let connection = timeout(WAIT, Connection::connect(&access)).await??;
        ensure!(
            node(&connection).await?.node_id.parse::<Uuid>()? == self.node_id,
            "实际节点身份不匹配，拒绝修改实例"
        );
        Ok(connection)
    }

    fn lifetime(&self) -> u64 {
        120_000 + 180_000 * self.checkpoints.len() as u64
    }
}

fn value(kind: Kind) -> Value {
    Value { kind: Some(kind) }
}

fn text(s: impl Into<String>) -> Value {
    value(Kind::StringValue(s.into()))
}

fn object(fields: impl IntoIterator<Item = (&'static str, Value)>) -> Struct {
    Struct {
        fields: fields
            .into_iter()
            .map(|(key, val)| (key.to_owned(), val))
            .collect(),
    }
}

fn field<'a>(data: &'a Struct, key: &str) -> Result<&'a Kind> {
    data.fields
        .get(key)
        .and_then(|v| v.kind.as_ref())
        .with_context(|| format!("回执缺少 {key}"))
}

fn string<'a>(data: &'a Struct, key: &str) -> Result<&'a str> {
    let Kind::StringValue(s) = field(data, key)? else {
        bail!("{key} 不是字符串")
    };
    Ok(s)
}

fn number(data: &Struct, key: &str) -> Result<u64> {
    let Kind::NumberValue(n) = field(data, key)? else {
        bail!("{key} 不是数字")
    };
    ensure!(
        (0.0..=9_007_199_254_740_991.0).contains(n) && n.fract() == 0.0,
        "{key} 不是安全整数"
    );
    Ok(*n as u64)
}

fn flag(data: &Struct, key: &str) -> Result<bool> {
    let Kind::BoolValue(b) = field(data, key)? else {
        bail!("{key} 不是布尔值")
    };
    Ok(*b)
}

fn structure<'a>(data: &'a Struct, key: &str) -> Result<&'a Struct> {
    let Kind::StructValue(s) = field(data, key)? else {
        bail!("{key} 不是对象")
    };
    Ok(s)
}

fn objects<'a>(data: &'a Struct, key: &str) -> Result<Vec<&'a Struct>> {
    let Kind::ListValue(list) = field(data, key)? else {
        bail!("{key} 不是列表")
    };
    list.values
        .iter()
        .map(|val| match val.kind.as_ref() {
            Some(Kind::StructValue(object)) => Ok(object),
            _ => bail!("{key} 包含非对象成员"),
        })
        .collect()
}

fn id_input(id: &str, run: Option<&str>) -> Struct {
    let mut input = object([("instanceId", text(id))]);
    if let Some(run) = run {
        input.fields.insert("runId".into(), text(run));
    }
    input
}

async fn invoke(
    connection: &Connection,
    action: &str,
    key: &str,
    input: Struct,
) -> Result<p::InvokeReply> {
    let mut client = p::plugin_service_client::PluginServiceClient::new(connection.channel());
    let mut request = Request::new(p::InvokeRequest {
        request_id: key.to_owned(),
        plugin_id: PLUGIN.to_owned(),
        action: action.to_owned(),
        input: Some(input),
    });
    connection.authorize(&mut request);
    let reply = timeout(WAIT, client.invoke(request)).await??.into_inner();
    ensure!(reply.request_id == key, "{action} 回执绑定到不同请求");
    Ok(reply)
}

async fn immediate(connection: &Connection, action: &str, input: Struct) -> Result<Struct> {
    let reply = invoke(connection, action, &Uuid::new_v4().to_string(), input)
        .await
        .with_context(|| action.to_owned())?;
    ensure!(reply.task.is_none(), "{action} 意外返回异步任务");
    reply.output.with_context(|| format!("{action} 缺少输出"))
}

async fn node(connection: &Connection) -> Result<p::NodeInfo> {
    let mut client = p::node_service_client::NodeServiceClient::new(connection.channel());
    let mut request = Request::new(());
    connection.authorize(&mut request);
    Ok(timeout(WAIT, client.get_node_info(request))
        .await??
        .into_inner())
}

async fn generation(connection: &Connection) -> Result<u64> {
    let mut client = p::node_service_client::NodeServiceClient::new(connection.channel());
    let mut request = Request::new(());
    connection.authorize(&mut request);
    let capabilities = timeout(WAIT, client.list_capabilities(request))
        .await??
        .into_inner();
    ensure!(
        !capabilities
            .plugins
            .iter()
            .any(|cap| cap.plugin_id == "terminal.pty"),
        "普通原生验收不能借用独立 PTY 插件"
    );
    let native = capabilities
        .plugins
        .iter()
        .find(|cap| cap.plugin_id == PLUGIN)
        .context("节点未提供 process.native")?;
    println!(
        "插件 {PLUGIN} 版本 {}，Worker 代次 {}",
        native.plugin_version, native.generation
    );
    Ok(native.generation)
}

async fn submit(
    connection: &Connection,
    action: &str,
    key: &str,
    input: Struct,
) -> Result<p::TaskStatus> {
    let task = invoke(connection, action, key, input)
        .await?
        .task
        .with_context(|| format!("{action} 未进入持久队列"))?;
    ensure!(
        !task.task_id.is_empty()
            && task.plugin_id == PLUGIN
            && task.action == action
            && task.request_id == key,
        "{action} 返回的任务身份错误"
    );
    Ok(task)
}

async fn result(connection: &Connection, original: &p::TaskStatus) -> Result<p::TaskStatus> {
    timeout(WAIT, async {
        let mut client = p::task_service_client::TaskServiceClient::new(connection.channel());
        loop {
            let mut request = Request::new(p::GetTaskRequest {
                lookup: Some(p::get_task_request::Lookup::TaskId(
                    original.task_id.clone(),
                )),
            });
            connection.authorize(&mut request);
            let task = client.get_task(request).await?.into_inner();
            ensure!(
                task.task_id == original.task_id
                    && task.plugin_id == PLUGIN
                    && task.request_id == original.request_id
                    && task.action == original.action,
                "GetTask 回执绑定到不同任务"
            );
            match p::TaskState::try_from(task.state)? {
                p::TaskState::Queued | p::TaskState::Running => sleep(POLL).await,
                _ => return Ok(task),
            }
        }
    })
    .await
    .with_context(|| {
        format!(
            "{} 任务未在时限内完成：{}",
            original.action, original.task_id
        )
    })?
}

fn succeeded(task: p::TaskStatus) -> Result<Struct> {
    ensure!(
        p::TaskState::try_from(task.state)? == p::TaskState::Succeeded,
        "{} 任务失败：状态 {:?}，{}",
        task.action,
        p::TaskState::try_from(task.state)?,
        task.error.as_deref().unwrap_or("无详情")
    );
    task.output.context("成功任务没有返回实例")
}

fn failed(task: &p::TaskStatus) -> Result<&str> {
    ensure!(
        p::TaskState::try_from(task.state)? == p::TaskState::Failed,
        "{} 应报告确定失败，实际状态 {:?}",
        task.action,
        p::TaskState::try_from(task.state)?
    );
    task.error
        .as_deref()
        .filter(|error| !error.is_empty())
        .context("失败任务缺少错误详情")
}

async fn lifecycle(
    connection: &Connection,
    action: &str,
    id: &str,
    run: Option<&str>,
) -> Result<p::TaskStatus> {
    let task = submit(
        connection,
        action,
        &Uuid::new_v4().to_string(),
        id_input(id, run),
    )
    .await?;
    result(connection, &task).await
}

fn config(
    program: &str,
    cwd: &Path,
    lifetime_ms: u64,
    flood: usize,
    record: Option<bool>,
) -> Result<Struct> {
    let args = ["run".to_owned(), lifetime_ms.to_string(), flood.to_string()]
        .into_iter()
        .chain(LITERALS.map(str::to_owned));
    let mut config = object([
        ("mode", text("native")),
        ("program", text(program)),
        ("cwd", text(cwd.to_str().context("验收工作路径不是 UTF-8")?)),
        (
            "args",
            value(Kind::ListValue(ListValue {
                values: args.map(text).collect(),
            })),
        ),
    ]);
    if let Some(record) = record {
        config
            .fields
            .insert("recordLogs".into(), value(Kind::BoolValue(record)));
    }
    Ok(config)
}

async fn save(
    connection: &Connection,
    id: Option<&str>,
    name: &str,
    config: Struct,
) -> Result<Struct> {
    let mut input = object([
        ("name", text(name)),
        ("config", value(Kind::StructValue(config))),
    ]);
    if let Some(id) = id {
        input.fields.insert("instanceId".into(), text(id));
    }
    immediate(connection, "instance.save", input).await
}

async fn create(
    connection: &Connection,
    created: &mut Vec<String>,
    name: &str,
    config: Struct,
) -> Result<String> {
    let instance = save(connection, None, name, config).await?;
    let id = string(&instance, "instanceId")?
        .parse::<Uuid>()?
        .to_string();
    created.push(id.clone());
    ensure!(
        string(&instance, "name")? == name
            && string(&instance, "state")? == "stopped"
            && number(&instance, "revision")? > 0,
        "新建实例回执无效"
    );
    println!("创建专用验收实例 {name}: {id}");
    Ok(id)
}

async fn instance(connection: &Connection, id: &str) -> Result<Struct> {
    let item = immediate(connection, "instance.get", id_input(id, None)).await?;
    ensure!(string(&item, "instanceId")? == id, "查询返回不同实例");
    Ok(item)
}

#[derive(Debug, Eq, PartialEq)]
struct Running {
    id: String,
    pid: u64,
    started_at: u64,
}

fn running(item: &Struct, record_logs: bool) -> Result<Running> {
    let run = structure(item, "run")?;
    ensure!(
        string(item, "state")? == "running"
            && string(run, "state")? == "running"
            && string(run, "mode")? == "native",
        "实例没有正在运行的原生进程"
    );
    ensure!(
        flag(run, "recordLogs")? == record_logs,
        "运行未使用预期的日志开关"
    );
    let id = string(run, "runId")?.parse::<Uuid>()?.to_string();
    let pid = number(run, "pid")?;
    let started_at = number(run, "startedAtMs")?;
    ensure!(pid > 0 && started_at > 0, "运行缺少实际 PID 或启动时间");
    Ok(Running {
        id,
        pid,
        started_at,
    })
}

fn heartbeat(cwd: &Path) -> Result<Vec<(u64, u64)>> {
    let mut entries = Vec::new();
    let content = match fs::read_to_string(cwd.join("heartbeat.log")) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
        Err(error) => return Err(error.into()),
    };
    // 文件可能正追加一行，只解析已经完整写入的行。
    for line in content
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
    {
        let (pid, count) = line.trim_end().split_once(' ').context("无效的心跳记录")?;
        entries.push((pid.parse()?, count.parse()?));
    }
    Ok(entries)
}

async fn progress(cwd: &Path, old: Option<(u64, u64)>) -> Result<(u64, u64)> {
    timeout(WAIT, async {
        loop {
            let entries = heartbeat(cwd)?;
            if let Some(&entry) = entries.last() {
                ensure!(
                    entries.iter().all(|(pid, _)| *pid == entry.0),
                    "单次运行目录出现多个子进程"
                );
                if let Some((old_pid, count)) = old {
                    ensure!(old_pid == entry.0, "原子进程被替换");
                    if entry.1 > count {
                        return Ok(entry);
                    }
                } else if entry.1 > 1 {
                    return Ok(entry);
                }
            }
            sleep(POLL).await;
        }
    })
    .await
    .with_context(|| format!("子进程心跳未推进：{}", cwd.display()))?
}

async fn frozen(cwd: &Path, pid: u64) -> Result<()> {
    let previous = heartbeat(cwd)?;
    ensure!(
        previous.last().is_some_and(|entry| entry.0 == pid),
        "没有目标子进程的心跳记录"
    );
    sleep(Duration::from_millis(750)).await;
    ensure!(heartbeat(cwd)? == previous, "任务报告停止后子进程仍在写入");
    Ok(())
}

// 只供夹具读取 protobuf 日志字段；不引入生产依赖或平台工具。
fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let digits = input.trim_end_matches('=');
    let padding = input.len() - digits.len();
    ensure!(
        input.len() % 4 == 0 && padding <= 2 && digits.len() % 4 == [0, 3, 2][padding],
        "日志 Base64 填充无效"
    );
    let mut output = Vec::with_capacity(digits.len() * 3 / 4);
    let (mut bits, mut keep) = (0_u16, 0_u32);
    for byte in digits.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("日志包含无效 Base64 字符"),
        };
        bits = (bits << 6) | u16::from(digit);
        keep += 6;
        if keep >= 8 {
            keep -= 8;
            output.push((bits >> keep) as u8);
            bits &= (1 << keep) - 1;
        }
    }
    ensure!(
        bits == 0 && !output.is_empty(),
        "日志分片为空或 Base64 尾位无效"
    );
    Ok(output)
}

#[derive(Default)]
struct Logs {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    next: u64,
    pages: usize,
    complete: bool,
}

async fn logs(
    connection: &Connection,
    id: &str,
    run_id: &str,
    after: u64,
    enabled: bool,
) -> Result<Logs> {
    let mut logs = Logs {
        next: after,
        ..Logs::default()
    };
    loop {
        let mut input = id_input(id, Some(run_id));
        input
            .fields
            .insert("afterSeq".into(), text(logs.next.to_string()));
        input
            .fields
            .insert("limit".into(), value(Kind::NumberValue(32_768.0)));
        let page = immediate(connection, "instance.logs", input).await?;
        ensure!(
            flag(&page, "enabled")? == enabled
                && !flag(&page, "gap")?
                && !flag(&page, "unavailable")?,
            "运行日志开关不符或存在意外缺口／不可用状态"
        );
        let previous = logs.next;
        for chunk in objects(&page, "chunks")? {
            let sequence = string(chunk, "sequence")?.parse::<u64>()?;
            ensure!(
                enabled && sequence == logs.next + 1 && number(chunk, "capturedAtMs")? > 0,
                "日志序列、采集时间或禁用行为异常"
            );
            logs.next = sequence;
            let stream = match string(chunk, "stream")? {
                "stdout" => &mut logs.stdout,
                "stderr" => &mut logs.stderr,
                other => bail!("收到未知输出流：{other}"),
            };
            stream.extend(decode_base64(string(chunk, "dataBase64")?)?);
        }
        if logs.next > previous {
            let first = string(&page, "firstAvailableSequence")?.parse::<u64>()?;
            let last = string(&page, "lastAvailableSequence")?.parse::<u64>()?;
            ensure!(
                first == 1 && last >= logs.next,
                "日志可读范围不覆盖已返回数据"
            );
        }
        ensure!(
            string(&page, "nextAfterSequence")?.parse::<u64>()? == logs.next,
            "日志继续游标与实际分片不一致"
        );
        logs.complete = flag(&page, "complete")?;
        logs.pages += 1;
        ensure!(
            logs.pages <= 128 && logs.stdout.len() + logs.stderr.len() <= 512 * 1024,
            "小型夹具日志超出验收上限"
        );
        if !flag(&page, "hasMore")? {
            return Ok(logs);
        }
        ensure!(logs.next > previous, "日志声明尚有下一页但游标未推进");
    }
}

fn contains(data: &[u8], text: &str) -> bool {
    data.windows(text.len())
        .any(|window| window == text.as_bytes())
}

fn assert_markers(logs: &Logs, cwd: &Path, pid: u64) -> Result<()> {
    let stdout = std::str::from_utf8(&logs.stdout)?;
    let cwd_report = stdout
        .lines()
        .find_map(|line| line.strip_prefix("CWD:"))
        .context("没有实际工作目录标记")?;
    let cwd_report = String::from_utf8(hex::decode(cwd_report)?)?;
    ensure!(
        fs::canonicalize(cwd_report)? == fs::canonicalize(cwd)?,
        "探针实际工作目录不符"
    );
    let args = stdout
        .lines()
        .filter(|line| line.starts_with("ARG:"))
        .collect::<Vec<_>>();
    let expected = LITERALS
        .into_iter()
        .enumerate()
        .map(|(index, literal)| format!("ARG:{index}:{}", hex::encode(literal)))
        .collect::<Vec<_>>();
    ensure!(
        args.iter().copied().eq(expected.iter().map(String::as_str)),
        "实际 argv 未逐项保持字面值：{args:?}"
    );
    ensure!(
        contains(&logs.stdout, &format!("STDOUT:START:{pid}\n"))
            && contains(&logs.stderr, &format!("STDERR:START:{pid}\n")),
        "日志缺少同一 PID 的两路启动标记"
    );
    Ok(())
}

async fn live_logs(connection: &Connection, id: &str, run_id: &str, after: u64) -> Result<Logs> {
    timeout(WAIT, async {
        loop {
            let output = logs(connection, id, run_id, after, true).await?;
            ensure!(!output.complete, "长驻探针提前退出");
            if contains(&output.stdout, "STDOUT:TICK:") && contains(&output.stderr, "STDERR:TICK:")
            {
                return Ok(output);
            }
            sleep(POLL).await;
        }
    })
    .await
    .context("没有查询到存活探针的两路日志")?
}

async fn checkpoint(
    settings: &Settings,
    connection: &Connection,
    index: usize,
    label: &str,
) -> Result<Connection> {
    let before = node(connection).await?;
    let old_generation = generation(connection).await?;
    let ready = settings.root.join(format!("{index}-{label}.ready"));
    let resumed = settings.root.join(format!("{index}-{label}.resumed"));
    let mut marker = fs::File::create_new(&ready)?;
    writeln!(
        marker,
        "{} {} {}",
        before.node_id, before.boot_id, old_generation
    )?;
    println!(
        "请在隔离节点执行 {label}；操作完成且路由恢复后创建 {}",
        resumed.display()
    );
    timeout(Duration::from_secs(150), async {
        while !resumed.is_file() {
            sleep(POLL).await;
        }
    })
    .await
    .context("外层生命周期操作没有发送恢复回执")?;
    let reconnected = settings.connect().await?;
    let after = node(&reconnected).await?;
    let new_generation = generation(&reconnected).await?;
    if label.starts_with("agent-") {
        ensure!(after.boot_id != before.boot_id, "Agent 启动标识未改变");
    } else {
        ensure!(
            after.boot_id == before.boot_id && new_generation != old_generation,
            "Worker 没有在原 Agent 内更换代次"
        );
    }
    Ok(reconnected)
}

async fn scenario(
    settings: &Settings,
    connection: &mut Connection,
    created: &mut Vec<String>,
) -> Result<()> {
    let [primary_dir, restart_dir, other_dir, natural_dir] =
        DIRS.map(|dir| settings.root.join(dir));
    let life = settings.lifetime();
    let prefix = format!("process-release-{}", Uuid::new_v4());
    let missing_program = natural_dir.join(format!(
        "missing-{}{}",
        Uuid::new_v4(),
        env::consts::EXE_SUFFIX
    ));
    ensure!(!missing_program.exists(), "缺失程序夹具路径意外存在");
    let missing = create(
        connection,
        created,
        &format!("{prefix}-missing"),
        config(
            missing_program.to_str().context("缺失路径不是 UTF-8")?,
            &natural_dir,
            life,
            0,
            None,
        )?,
    )
    .await?;
    let missing_task = lifecycle(connection, "instance.start", &missing, None).await?;
    let error = failed(&missing_task)?;
    let item = instance(connection, &missing).await?;
    let run = structure(&item, "run")?;
    ensure!(
        string(&item, "state")? == "exited"
            && matches!(field(run, "pid")?, Kind::NullValue(_))
            && !string(run, "error")?.is_empty(),
        "缺失程序错误没有归到正确的失败运行：{error}"
    );
    println!("缺失程序按实际错误失败：{error}");

    let primary = create(
        connection,
        created,
        &format!("{prefix}-primary"),
        config(&settings.probe, &primary_dir, life, 0, None)?,
    )
    .await?;
    let other = create(
        connection,
        created,
        &format!("{prefix}-other"),
        config(&settings.probe, &other_dir, life, SILENT_FLOOD, Some(false))?,
    )
    .await?;
    let natural = create(
        connection,
        created,
        &format!("{prefix}-natural"),
        config(
            &settings.probe,
            &natural_dir,
            4_000,
            NATURAL_FLOOD,
            Some(true),
        )?,
    )
    .await?;
    let list = immediate(connection, "instance.list", Struct::default()).await?;
    let ids = objects(&list, "instances")?
        .iter()
        .map(|item| string(item, "instanceId"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        ids.len() == created.len() && created.iter().all(|id| ids.contains(&id.as_str())),
        "实例列表未返回全部独立验收实例"
    );

    let key = Uuid::new_v4().to_string();
    let (first, repeated) = tokio::try_join!(
        submit(connection, "instance.start", &key, id_input(&primary, None)),
        submit(connection, "instance.start", &key, id_input(&primary, None)),
    )?;
    ensure!(
        first.task_id == repeated.task_id,
        "相同提交键生成了多个任务"
    );
    let conflict = invoke(connection, "instance.start", &key, id_input(&other, None))
        .await
        .err()
        .context("同提交键换参未被拒绝")?;
    ensure!(
        conflict
            .downcast_ref::<tonic::Status>()
            .is_some_and(|status| status.code() == Code::AlreadyExists),
        "同键换参没有返回幂等冲突：{conflict:#}"
    );
    let original = running(&succeeded(result(connection, &first).await?)?, true)?;
    ensure!(
        running(&instance(connection, &primary).await?, true)? == original,
        "实例查询与首次任务的运行身份不一致"
    );
    let original_child = progress(&primary_dir, None).await?;
    ensure!(original_child.0 != original.pid, "探针没有创建独立子进程");
    let output = live_logs(connection, &primary, &original.id, 0).await?;
    assert_markers(&output, &primary_dir, original.pid)?;
    let mut cursor = output.next;

    let unrelated = running(
        &succeeded(lifecycle(connection, "instance.start", &other, None).await?)?,
        false,
    )?;
    let other_child = progress(&other_dir, None).await?;
    timeout(WAIT, async {
        loop {
            if fs::read_to_string(other_dir.join("flood.done"))
                .ok()
                .and_then(|text| text.trim().parse::<usize>().ok())
                == Some(SILENT_FLOOD)
            {
                break;
            }
            sleep(POLL).await;
        }
    })
    .await
    .context("日志关闭后双流输出未完成，可能没有持续排空")?;
    let silent_logs = logs(connection, &other, &unrelated.id, 0, false).await?;
    ensure!(
        silent_logs.next == 0 && !silent_logs.complete,
        "关闭的运行不是无记录的活实例"
    );

    let natural_run = running(
        &succeeded(lifecycle(connection, "instance.start", &natural, None).await?)?,
        true,
    )?;
    let natural_child = progress(&natural_dir, None).await?;
    timeout(WAIT, async {
        loop {
            let item = instance(connection, &natural).await?;
            if string(&item, "state")? == "exited" {
                let run = structure(&item, "run")?;
                ensure!(
                    string(run, "runId")? == natural_run.id
                        && number(run, "exitCode")? == 23
                        && number(run, "exitedAtMs")? >= natural_run.started_at,
                    "没有保留原运行自然退出码 23"
                );
                return Ok::<_, anyhow::Error>(());
            }
            sleep(POLL).await;
        }
    })
    .await??;
    frozen(&natural_dir, natural_child.0).await?;
    let natural_logs = logs(connection, &natural, &natural_run.id, 0, true).await?;
    ensure!(
        natural_logs.complete && natural_logs.pages > 1 && natural_logs.next > 1,
        "退出后的运行日志不完备或未实际跨页"
    );
    assert_markers(&natural_logs, &natural_dir, natural_run.pid)?;
    for (stream, prefix, byte) in [
        (&natural_logs.stdout, "STDOUT", b'O'),
        (&natural_logs.stderr, "STDERR", b'E'),
    ] {
        ensure!(
            contains(stream, &format!("{prefix}:FLOOD:DONE:{NATURAL_FLOOD}\n"))
                && contains(stream, &format!("{prefix}:EXIT:23\n"))
                && stream
                    .split(|ch| *ch == b'\n')
                    .any(|line| line.len() == NATURAL_FLOOD && line.iter().all(|ch| *ch == byte)),
            "{prefix} 大量输出、退出前尾部或切分页边界后数据缺失"
        );
    }

    for (index, label) in settings.checkpoints.iter().enumerate() {
        let before = progress(&primary_dir, Some(original_child)).await?;
        *connection = checkpoint(settings, connection, index, label).await?;
        ensure!(
            running(&instance(connection, &primary).await?, true)? == original,
            "组件切换后运行代次、PID 或启动时间改变"
        );
        let after = progress(&primary_dir, Some(before)).await?;
        cursor = live_logs(connection, &primary, &original.id, cursor)
            .await?
            .next;
        println!(
            "{label} 后仍是 {original:?}，同一子进程 {} 心跳 {} -> {}，双流日志游标 {cursor}",
            before.0, before.1, after.1
        );
    }

    let wrong = lifecycle(connection, "instance.stop", &primary, Some(&unrelated.id)).await?;
    failed(&wrong)?;
    ensure!(
        running(&instance(connection, &primary).await?, true)? == original
            && running(&instance(connection, &other).await?, false)? == unrelated,
        "错实例的运行代次改变了目标或无关实例"
    );
    let before_save = instance(connection, &primary).await?;
    let saved = save(
        connection,
        Some(&primary),
        &format!("{prefix}-primary"),
        config(&settings.probe, &restart_dir, life, 0, Some(true))?,
    )
    .await?;
    ensure!(
        number(&saved, "revision")? > number(&before_save, "revision")?
            && running(&saved, true)? == original
            && heartbeat(&restart_dir)?.is_empty(),
        "保存配置没有推进版本，或提前修改了正在运行的进程"
    );
    let restarted = running(
        &succeeded(lifecycle(connection, "instance.restart", &primary, Some(&original.id)).await?)?,
        true,
    )?;
    ensure!(
        restarted.id != original.id && restarted.started_at >= original.started_at,
        "真实重启没有创建新运行代次"
    );
    frozen(&primary_dir, original_child.0).await?;
    let new_child = progress(&restart_dir, None).await?;
    assert_markers(
        &live_logs(connection, &primary, &restarted.id, 0).await?,
        &restart_dir,
        restarted.pid,
    )?;
    let old = lifecycle(connection, "instance.stop", &primary, Some(&original.id)).await?;
    failed(&old)?;
    ensure!(
        running(&instance(connection, &primary).await?, true)? == restarted,
        "迟到的旧代次停止命中了新进程"
    );
    let during_restart = progress(&other_dir, Some(other_child)).await?;

    let stopped =
        succeeded(lifecycle(connection, "instance.stop", &primary, Some(&restarted.id)).await?)?;
    let stopped_run = structure(&stopped, "run")?;
    ensure!(
        string(&stopped, "state")? == "stopped"
            && string(stopped_run, "runId")? == restarted.id
            && number(stopped_run, "exitedAtMs")? >= restarted.started_at,
        "显式停止没有确认当前运行代次退出"
    );
    frozen(&restart_dir, new_child.0).await?;
    ensure!(
        running(&instance(connection, &other).await?, false)? == unrelated,
        "停止目标时改变了无关实例"
    );
    progress(&other_dir, Some(during_restart)).await?;
    let history = immediate(connection, "instance.logs", id_input(&primary, None)).await?;
    let run_ids = objects(&history, "runs")?
        .iter()
        .map(|run| string(run, "runId"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        run_ids.len() == 2
            && run_ids.contains(&original.id.as_str())
            && run_ids.contains(&restarted.id.as_str()),
        "日志历史未区分或重复了运行代次"
    );
    ensure!(
        logs(connection, &primary, &original.id, 0, true)
            .await?
            .complete
            && logs(connection, &primary, &restarted.id, 0, true)
                .await?
                .complete,
        "停止后运行日志没有结束"
    );
    let stopped_other =
        succeeded(lifecycle(connection, "instance.stop", &other, Some(&unrelated.id)).await?)?;
    ensure!(
        string(&stopped_other, "state")? == "stopped",
        "未清理第二个实例"
    );
    frozen(&other_dir, other_child.0).await?;
    let silent_final = logs(connection, &other, &unrelated.id, 0, false).await?;
    ensure!(
        silent_final.complete && silent_final.next == 0,
        "关闭日志的运行退出后出现记录或未结束"
    );
    println!(
        "确认自然退出码 23、分页双流输出、旧代次拒绝、新代次 {restarted:?}、进程树停止与无关实例存活"
    );
    Ok(())
}

async fn cleanup(connection: &Connection, created: Vec<String>) -> Result<()> {
    let mut failures = Vec::new();
    for id in created.into_iter().rev() {
        let done = async {
            let item = instance(connection, &id).await?;
            match string(&item, "state")? {
                "running" => {
                    let run = string(structure(&item, "run")?, "runId")?;
                    succeeded(lifecycle(connection, "instance.stop", &id, Some(run)).await?)?;
                }
                "stopped" | "exited" => (),
                state => bail!("{id} 处于 {state}，不强行删除"),
            }
            let reply = immediate(connection, "instance.delete", id_input(&id, None)).await?;
            ensure!(
                flag(&reply, "deleted")? && string(&reply, "instanceId")? == id,
                "删除回执绑定错误"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = done {
            failures.push(format!("{id}: {error:#}"));
        }
    }
    ensure!(
        failures.is_empty(),
        "验收实例未全部清理：{}",
        failures.join("；")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "仅用于双平台独立正式包验收；会创建、停止和删除独占测试实例"]
async fn native_process_release() -> Result<()> {
    let settings = Settings::read()?;
    let mut connection = settings.connect().await?;
    let node = node(&connection).await?;
    println!(
        "验收节点 {}，Agent {}，启动标识 {}",
        node.node_id, node.agent_version, node.boot_id
    );
    generation(&connection).await?;
    ensure!(
        objects(
            &immediate(&connection, "instance.list", Struct::default()).await?,
            "instances"
        )?
        .is_empty(),
        "专用验收节点不应含有既存实例，拒绝执行"
    );
    let mut created = Vec::new();
    let verdict = scenario(&settings, &mut connection, &mut created).await;
    let cleaned = cleanup(&connection, created).await;
    if let Err(error) = verdict {
        if let Err(cleanup_error) = cleaned {
            eprintln!("额外的清理失败：{cleanup_error:#}");
        }
        return Err(error);
    }
    cleaned?;
    ensure!(
        objects(
            &immediate(&connection, "instance.list", Struct::default()).await?,
            "instances"
        )?
        .is_empty(),
        "清理后节点未恢复空实例基线"
    );
    Ok(())
}
