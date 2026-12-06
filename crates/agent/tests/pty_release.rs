use anyhow::{Context, Result, bail, ensure};
use gsm_node_api::{AccessInfo, Connection, proto as p};
use p::{terminal_event::Frame as Event, terminal_request::Frame as Command};
use prost_types::{Struct, Value, value::Kind};
use std::{path::Path, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Request, Streaming};
use uuid::Uuid;

const PLUGIN: &str = "terminal.pty";
const WAIT: Duration = Duration::from_secs(20);

fn value(kind: Kind) -> Value {
    Value { kind: Some(kind) }
}

fn text(s: impl Into<String>) -> Value {
    value(Kind::StringValue(s.into()))
}

fn object(fields: impl IntoIterator<Item = (&'static str, Value)>) -> Struct {
    Struct {
        fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
    }
}

fn field<'a>(object: &'a Struct, key: &str) -> Result<&'a Kind> {
    object
        .fields
        .get(key)
        .and_then(|v| v.kind.as_ref())
        .with_context(|| format!("缺少 {key} 字段"))
}

fn run_info(output: &Struct) -> Result<p::RunRef> {
    let Kind::StructValue(run_info) = field(output, "run")? else {
        bail!("新建没有返回会话信息");
    };
    let Kind::StructValue(run) = field(run_info, "run")? else {
        bail!("新建没有返回 RunRef");
    };
    let Kind::StringValue(instance_id) = field(run, "instanceId")? else {
        bail!("实例标识无效");
    };
    let Kind::StringValue(run_id) = field(run, "runId")? else {
        bail!("运行代次无效");
    };
    Ok(p::RunRef {
        instance_id: instance_id.clone(),
        run_id: run_id.clone(),
    })
}

async fn invoke(
    connection: &Connection,
    action: &str,
    id: String,
    input: Struct,
) -> Result<p::InvokeReply> {
    let mut client = p::plugin_service_client::PluginServiceClient::new(connection.channel());
    let mut request = Request::new(p::InvokeRequest {
        request_id: id,
        plugin_id: PLUGIN.to_owned(),
        action: action.to_owned(),
        input: Some(input),
    });
    connection.authorize(&mut request);
    Ok(timeout(WAIT, client.invoke(request)).await??.into_inner())
}

async fn result(connection: &Connection, task: &str) -> Result<Struct> {
    timeout(WAIT, async {
        let mut client = p::task_service_client::TaskServiceClient::new(connection.channel());
        loop {
            let mut request = Request::new(p::GetTaskRequest {
                lookup: Some(p::get_task_request::Lookup::TaskId(task.into())),
            });
            connection.authorize(&mut request);
            let reply = client.get_task(request).await?.into_inner();
            match p::TaskState::try_from(reply.state)? {
                p::TaskState::Queued | p::TaskState::Running => {
                    sleep(Duration::from_millis(40)).await
                }
                p::TaskState::Succeeded => return reply.output.context("成功任务缺少输出"),
                state => bail!(
                    "任务终态 {state:?}：{}",
                    reply.error.as_deref().unwrap_or("无详情")
                ),
            }
        }
    })
    .await?
}

async fn attach(
    connection: &Connection,
    run: p::RunRef,
    after_seq: u64,
) -> Result<
    (
        mpsc::Sender<p::TerminalRequest>,
        Streaming<p::TerminalEvent>,
    ),
    tonic::Status,
> {
    let mut client = p::terminal_service_client::TerminalServiceClient::new(connection.channel());
    let (input, offer) = mpsc::channel(4);
    input
        .try_send(p::TerminalRequest {
            frame: Some(Command::Open(p::Subscription {
                run: Some(run),
                after_seq: Some(after_seq),
            })),
        })
        .map_err(|_| tonic::Status::internal("测试通道失败"))?;
    let mut request = Request::new(ReceiverStream::new(offer));
    connection.authorize(&mut request);
    let response = timeout(WAIT, client.attach(request))
        .await
        .map_err(|_| tonic::Status::deadline_exceeded("Attach 测试超时"))??;
    Ok((input, response.into_inner()))
}

async fn next(stream: &mut Streaming<p::TerminalEvent>) -> Result<Event> {
    timeout(WAIT, stream.message())
        .await??
        .and_then(|event| event.frame)
        .context("缺少终端事件")
}

async fn send(channel: &mpsc::Sender<p::TerminalRequest>, frame: Command) -> Result<()> {
    timeout(
        WAIT,
        channel.send(p::TerminalRequest { frame: Some(frame) }),
    )
    .await??;
    Ok(())
}

#[derive(Default)]
struct Output {
    seq: u64,
    bytes: Vec<u8>,
    accepted: Option<u64>,
    resized: Option<p::Resized>,
}

impl Output {
    async fn until(
        &mut self,
        stream: &mut Streaming<p::TerminalEvent>,
        predicate: impl Fn(&Self) -> bool,
    ) -> Result<()> {
        timeout(WAIT, async {
            while !predicate(self) {
                match next(stream).await? {
                    Event::Output(chunk) => {
                        ensure!(chunk.seq == self.seq + 1, "可保留输出的 seq 未连续推进");
                        self.seq = chunk.seq;
                        self.bytes.extend(chunk.data);
                        ensure!(self.bytes.len() <= 256 * 1024, "探针产生了过多意外输出");
                    }
                    Event::AcceptedInputId(id) => self.accepted = Some(id),
                    Event::Resized(resized) => self.resized = Some(resized),
                    other => bail!("收到意外终端事件：{other:?}"),
                }
            }
            Ok(())
        })
        .await?
    }

    fn screen(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

async fn node_info(connection: &Connection) -> Result<p::NodeInfo> {
    let mut client = p::node_service_client::NodeServiceClient::new(connection.channel());
    let mut request = Request::new(());
    connection.authorize(&mut request);
    Ok(timeout(WAIT, client.get_node_info(request))
        .await??
        .into_inner())
}

async fn operator_restart(
    directory: &Path,
    first: &p::NodeInfo,
    access: &Path,
) -> Result<Connection> {
    ensure!(
        directory.is_absolute() && directory.is_dir(),
        "验收检查点目录无效"
    );
    let resumed = directory.join("agent-resumed");
    ensure!(!resumed.exists(), "检查点已有旧回执，请使用新目录");
    let marker = directory.join("ready-to-restart");
    let mut file = std::fs::File::create_new(marker)?;
    use std::io::Write;
    writeln!(file, "{} {}", first.node_id, first.boot_id)?;
    println!("请通过安装入口停止并启动测试 Agent；此处正在等待原节点重启。");
    timeout(Duration::from_secs(150), async {
        while !resumed.is_file() {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("未收到安装入口重启后的验收确认")?;
    let connection = Connection::connect(&AccessInfo::read(access)?).await?;
    let second = node_info(&connection).await?;
    ensure!(
        first.node_id == second.node_id && first.boot_id != second.boot_id,
        "Agent 并未以原节点身份、不同 bootId 启动"
    );
    Ok(connection)
}

fn count(output: &str, challenge: &str) -> Option<u64> {
    let tag = format!("STATE:{challenge}:");
    output
        .match_indices(&tag)
        .filter_map(|(i, _)| {
            let digits = output[i + tag.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>();
            (!digits.is_empty())
                .then(|| digits.parse::<u64>().ok())
                .flatten()
        })
        .max()
}

fn nonce(screen: &str) -> Result<String> {
    let (_, tail) = screen.split_once("READY:").context("探针没报告随机挑战")?;
    let id = tail
        .chars()
        .take_while(|ch| ch.is_ascii_hexdigit() || *ch == '-')
        .collect::<String>();
    ensure!(id.len() >= 12, "探针挑战未完整输出");
    Ok(id)
}

async fn recover_run(connection: &Connection, key: &str) -> Result<p::RunRef> {
    let list = invoke(
        connection,
        "list",
        Uuid::new_v4().to_string(),
        Struct::default(),
    )
    .await?
    .output
    .context("会话列表没有返回结果")?;
    let Kind::ListValue(runs) = field(&list, "runs")? else {
        bail!("会话列表格式无效");
    };
    let mut found = None;
    for run in &runs.values {
        if let Some(Kind::StructValue(info)) = &run.kind
            && matches!(field(info, "operationKey"), Ok(Kind::StringValue(actual)) if actual == key)
        {
            ensure!(found.is_none(), "同一创建键出现了多个运行");
            found = Some(run_info(&object([("run", run.clone())]))?);
        }
    }
    found.context("会话列表中没有原创建键")
}

async fn check_gap(
    connection: &Connection,
    run: &p::RunRef,
    challenge: &str,
    tx: mpsc::Sender<p::TerminalRequest>,
    mut stream: Streaming<p::TerminalEvent>,
    seq: u64,
) -> Result<(
    mpsc::Sender<p::TerminalRequest>,
    Streaming<p::TerminalEvent>,
)> {
    send(
        &tx,
        Command::Input(p::Input {
            id: 90,
            data: b"flood\r".to_vec(),
        }),
    )
    .await?;
    timeout(WAIT, async {
        loop {
            if next(&mut stream).await? == Event::AcceptedInputId(90) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    // 不消费内容，让 Runner 自行排空真实 PTY 并越过有界环形缓存。
    drop((tx, stream));
    sleep(Duration::from_secs(3)).await;
    let (tx, mut stream) = attach(connection, run.clone(), seq).await?;
    ensure!(
        next(&mut stream).await? == Event::Attached(run.clone()),
        "缺口恢复绑定了另一运行"
    );
    let Event::Gap(gap) = next(&mut stream).await? else {
        bail!("淘汰旧输出后未报告缺口");
    };
    ensure!(
        gap.first_available_seq > seq + 1,
        "缺口包括了仍可恢复的输出"
    );
    let mut previous = gap.first_available_seq - 1;
    let mut tail = Vec::new();
    timeout(WAIT, async {
        loop {
            let Event::Output(chunk) = next(&mut stream).await? else {
                bail!("缺口后没有连续输出");
            };
            ensure!(chunk.seq == previous + 1, "缺口之后输出未连续推进");
            previous = chunk.seq;
            tail.extend(chunk.data);
            if tail.windows(10).any(|w| w == b"FLOOD:DONE") {
                return Ok(());
            }
            if tail.len() > 40_000 {
                tail.drain(..tail.len() - 40_000);
            }
        }
    })
    .await??;
    send(
        &tx,
        Command::Input(p::Input {
            id: 91,
            data: b"state\r".to_vec(),
        }),
    )
    .await?;
    let mut output = Output {
        seq: previous,
        ..Default::default()
    };
    output
        .until(&mut stream, |out| {
            out.accepted == Some(91) && out.screen().contains(&format!("STATE:{challenge}:"))
        })
        .await?;
    Ok((tx, stream))
}

#[tokio::test]
#[ignore = "仅针对专用正式包验收节点及同平台控制台探针"]
async fn native_release_terminal_resumes_and_protects_active_runs() -> Result<()> {
    let access_path = std::env::var_os("GSM_E2E_ACCESS").context("缺少验收节点接入文件")?;
    let probe = std::env::var("GSM_E2E_PROBE").context("缺少已测试的真实控制台程序路径")?;
    ensure!(
        Path::new(&probe).is_absolute(),
        "验收探针须使用节点上的绝对路径"
    );
    let access = AccessInfo::read(Path::new(&access_path))?;
    let connection = Connection::connect(&access).await?;
    let first_node = node_info(&connection).await?;
    let recover = std::env::var("GSM_E2E_RESUME_KEY").ok();
    let run = if let Some(key) = &recover {
        Uuid::parse_str(key)?;
        recover_run(&connection, key).await?
    } else {
        let key = Uuid::new_v4().to_string();
        let create = object([
            ("operationKey", text(&key)),
            ("program", text(probe)),
            (
                "args",
                value(Kind::ListValue(prost_types::ListValue {
                    values: vec![text("a b"), text("quote\"z")],
                })),
            ),
            ("cols", value(Kind::NumberValue(80.0))),
            ("rows", value(Kind::NumberValue(24.0))),
        ]);
        let first = invoke(&connection, "create", key.clone(), create.clone())
            .await?
            .task
            .context("新建未进入持久队列")?;
        let again = invoke(&connection, "create", key, create)
            .await?
            .task
            .context("原提交未返回持久回执")?;
        ensure!(first.task_id == again.task_id, "重复提交启动了另一任务");
        run_info(&result(&connection, &first.task_id).await?)?
    };

    let mut wrong_token = access.clone();
    wrong_token.token = "isolated-acceptance-invalid-token".into();
    let bad = Connection::connect(&wrong_token).await?;
    let denied = attach(&bad, run.clone(), 0)
        .await
        .err()
        .context("错误令牌接到了终端")?;
    ensure!(
        denied.code() == Code::Unauthenticated,
        "错误令牌返回了 {denied}"
    );

    let mut wrong = run.clone();
    wrong.run_id = Uuid::new_v4().to_string();
    let error = attach(&connection, wrong, 0)
        .await
        .err()
        .context("错误代次被附着")?;
    ensure!(error.code() == Code::NotFound, "错误代次返回了 {error}");
    let (tx, mut stream) = attach(&connection, run.clone(), 0).await?;
    ensure!(
        next(&mut stream).await? == Event::Attached(run.clone()),
        "附着到了不同终端"
    );
    let mut output = Output::default();
    output
        .until(&mut stream, |out| {
            let s = out.screen();
            s.contains("ARGS:") && s.contains("a b") && s.contains("quote") && s.contains("STATE:")
        })
        .await?;
    let challenge = nonce(&output.screen())?;
    send(
        &tx,
        Command::Resize(p::Resize {
            id: 1,
            cols: 91,
            rows: 31,
        }),
    )
    .await?;
    output
        .until(&mut stream, |event| {
            event.resized.as_ref().is_some_and(|r| r.id == 1)
        })
        .await?;
    ensure!(
        output
            .resized
            .take()
            .is_some_and(|r| r.applied && r.cols == 91 && r.rows == 31),
        "实际调整尺寸失败"
    );
    send(
        &tx,
        Command::Resize(p::Resize {
            id: 33,
            cols: 0,
            rows: 31,
        }),
    )
    .await?;
    output
        .until(&mut stream, |event| {
            event.resized.as_ref().is_some_and(|r| r.id == 33)
        })
        .await?;
    ensure!(
        output
            .resized
            .take()
            .is_some_and(|r| !r.applied && r.cols == 91 && r.rows == 31 && !r.error.is_empty()),
        "非法尺寸未返回原尺寸与实际错误"
    );
    send(
        &tx,
        Command::Input(p::Input {
            id: 2,
            data: b"size\r".to_vec(),
        }),
    )
    .await?;
    output
        .until(&mut stream, |event| {
            event.accepted == Some(2) && event.screen().contains("SIZE:91x31")
        })
        .await?;

    let before = count(&output.screen(), &challenge).context("探针没有给出原始计数")?;
    drop((tx, stream));
    let require_restart = std::env::var_os("GSM_E2E_RESTART_DIR");
    let connection = if let Some(directory) = &require_restart {
        drop(connection);
        operator_restart(Path::new(directory), &first_node, Path::new(&access_path)).await?
    } else {
        sleep(Duration::from_millis(500)).await;
        connection
    };
    let (tx, mut stream) = attach(&connection, run.clone(), output.seq).await?;
    ensure!(
        next(&mut stream).await? == Event::Attached(run.clone()),
        "重连打开了另一进程"
    );
    let mut continuation = Output {
        seq: output.seq,
        ..Default::default()
    };
    send(
        &tx,
        Command::Input(p::Input {
            id: 3,
            data: b"state\r".to_vec(),
        }),
    )
    .await?;
    continuation
        .until(&mut stream, |event| {
            event.accepted == Some(3) && event.screen().contains(&format!("STATE:{challenge}:"))
        })
        .await?;
    if require_restart.is_some() {
        continuation
            .until(&mut stream, |event| {
                count(&event.screen(), &challenge).is_some_and(|after| after > before)
            })
            .await?;
        send(
            &tx,
            Command::Resize(p::Resize {
                id: 30,
                cols: 92,
                rows: 32,
            }),
        )
        .await?;
        continuation
            .until(&mut stream, |event| {
                event
                    .resized
                    .as_ref()
                    .is_some_and(|resize| resize.id == 30 && resize.applied)
            })
            .await?;
        send(
            &tx,
            Command::Input(p::Input {
                id: 31,
                data: b"size\r".to_vec(),
            }),
        )
        .await?;
        continuation
            .until(&mut stream, |event| {
                event.accepted == Some(31) && event.screen().contains("SIZE:92x32")
            })
            .await?;
    }

    let mut management = p::plugin_management_service_client::PluginManagementServiceClient::new(
        connection.channel(),
    );
    let mut uninstall = Request::new(p::UninstallPluginRequest {
        request_id: Uuid::new_v4().to_string(),
        plugin_id: PLUGIN.into(),
    });
    connection.authorize(&mut uninstall);
    let refused = timeout(WAIT, management.uninstall_plugin(uninstall))
        .await??
        .into_inner();
    ensure!(
        !refused.applied && refused.problem.is_some(),
        "存在活会话却允许卸载"
    );

    let (tx, mut stream) = if std::env::var_os("GSM_E2E_CHECK_GAP").is_some() {
        check_gap(&connection, &run, &challenge, tx, stream, continuation.seq).await?
    } else {
        (tx, stream)
    };
    send(
        &tx,
        Command::Input(p::Input {
            id: 4,
            data: b"quit 23\r".to_vec(),
        }),
    )
    .await?;
    let code = timeout(WAIT, async {
        loop {
            if let Event::Exited(exit) = next(&mut stream).await? {
                return Ok::<_, anyhow::Error>(exit.exit_code);
            }
        }
    })
    .await??;
    ensure!(code == Some(23), "自然退出码不对：{code:?}");
    Ok(())
}
