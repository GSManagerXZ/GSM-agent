//! 仅用于预先配置的同机隔离节点；不安装组件、不生成包、不启停插件。
//! `cargo test --locked -p gsm-agent --test file_bridge -- --ignored --nocapture`
//! GSM_E2E_FILE_BRIDGE=isolated; GSM_E2E_ACCESS=接入文件绝对路径;
//! GSM_E2E_FILE_NODE_ID=预期节点 UUID; GSM_E2E_FILE_DIR=空的宿主验收目录绝对路径;
//! Linux: GSM_E2E_FILE_AUTH_ROOT=实际授权根绝对路径（须包含验收目录）；
//! GSM_E2E_FILE_BRIDGE_PROVIDER=ready|missing|disabled|incompatible（默认 ready）。

use anyhow::{Context, Result, bail, ensure};
use gsm_node_api::{AccessInfo, Connection, proto as p};
use p::{TaskState, get_task_request::Lookup};
use prost_types::{ListValue, Struct, Value, value::Kind};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::Read,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::time::{sleep, timeout};
use tonic::{Code, Request, Status};
use uuid::Uuid;

const PROBE: &str = "tools.file-probe";
const TASK: &str = "probe.fileTask";
const WAIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(75);
const BYTES: u64 = 2 * 1024 * 1024 + 17;
const SHA256: &str = "9bc318aecdb4aee43e5c1ecf095cf0144bcae1cfded1262a4ae9bfb1d345fd16";

struct Node {
    conn: Connection,
    root: PathBuf,
    #[cfg(target_os = "linux")]
    authority: PathBuf,
    provider: String,
}

impl Node {
    async fn connect() -> Result<Self> {
        ensure!(
            env::var("GSM_E2E_FILE_BRIDGE").as_deref() == Ok("isolated"),
            "缺少隔离节点显式确认"
        );
        let access_path = variable_path("GSM_E2E_ACCESS")?;
        let root = variable_path("GSM_E2E_FILE_DIR")?;
        ensure!(
            !reparse(&fs::symlink_metadata(&access_path)?),
            "接入文件不可为链接"
        );
        ensure!(
            access_path.is_file() && root.is_dir() && root.parent().is_some(),
            "接入文件或测试目录无效"
        );
        for ancestor in root.ancestors().filter(|p| p.parent().is_some()) {
            ensure!(
                !reparse(&fs::symlink_metadata(ancestor)?),
                "验收目录不能经过链接"
            );
        }
        let canonical = fs::canonicalize(&root)?;
        ensure!(
            !fs::canonicalize(&access_path)?.starts_with(&canonical),
            "接入文件不能位于验收目录"
        );
        ensure!(
            fs::read_dir(&canonical)?.next().is_none(),
            "验收目录必须为空"
        );
        #[cfg(target_os = "linux")]
        let authority = {
            let path = variable_path("GSM_E2E_FILE_AUTH_ROOT")?;
            ensure!(
                path.is_dir() && fs::canonicalize(&path)? == path && canonical.starts_with(&path),
                "Linux 授权根与验收目录不匹配"
            );
            path
        };
        #[cfg(target_os = "linux")]
        let root = canonical;
        let provider = env::var("GSM_E2E_FILE_BRIDGE_PROVIDER").unwrap_or_else(|_| "ready".into());
        ensure!(
            matches!(
                provider.as_str(),
                "ready" | "missing" | "disabled" | "incompatible"
            ),
            "未知验收场景"
        );
        let expected: Uuid = env::var("GSM_E2E_FILE_NODE_ID")?.parse()?;
        let access =
            AccessInfo::read(&access_path).map_err(|_| anyhow::anyhow!("无法读取节点接入信息"))?;
        let endpoint: SocketAddr = access
            .endpoint
            .strip_prefix("https://")
            .and_then(|addr| addr.trim_end_matches('/').parse().ok())
            .context("节点地址须为 HTTPS 数字环回地址")?;
        ensure!(
            endpoint.ip().is_loopback() && !matches!(endpoint.port(), 0 | 4941),
            "禁止连接非环回、默认端口或零端口"
        );
        let conn = timeout(WAIT, Connection::connect(&access))
            .await?
            .map_err(|_| anyhow::anyhow!("节点 TLS 连接失败"))?;
        let mut client = p::node_service_client::NodeServiceClient::new(conn.channel());
        let info = timeout(WAIT, client.get_node_info(auth(&conn, ())))
            .await??
            .into_inner();
        ensure!(
            info.node_id.parse::<Uuid>().ok() == Some(expected),
            "节点身份与隔离配置不一致"
        );
        Ok(Self {
            conn,
            root,
            #[cfg(target_os = "linux")]
            authority,
            provider,
        })
    }

    fn path(&self, relative: &str) -> Result<String> {
        let path = self.root.join(relative);
        #[cfg(target_os = "linux")]
        let path = Path::new("/").join(path.strip_prefix(&self.authority)?);
        Ok(path.to_str().context("验收路径必须为 Unicode")?.to_owned())
    }

    async fn invoke(
        &self,
        plugin: &str,
        action: &str,
        id: &str,
        input: Json,
    ) -> Result<Result<Json, Status>> {
        let mut client = p::plugin_service_client::PluginServiceClient::new(self.conn.channel());
        let reply = timeout(
            WAIT,
            client.invoke(auth(
                &self.conn,
                p::InvokeRequest {
                    request_id: id.into(),
                    plugin_id: plugin.into(),
                    action: action.into(),
                    input: Some(structure(input)?),
                },
            )),
        )
        .await
        .with_context(|| format!("{action} 超时"))?;
        match reply {
            Ok(response) => {
                let r = response.into_inner();
                ensure!(
                    r.request_id == id && r.generation > 0 && !r.plugin_version.is_empty(),
                    "{action} RPC 回执身份不符"
                );
                ensure!(r.task.is_none(), "{action} 应是同步动作或短提交");
                Ok(Ok(output(r.output)?))
            }
            Err(err) => Ok(Err(err)),
        }
    }

    async fn short(&self, action: &str, input: Json) -> Result<Json> {
        self.invoke(PROBE, action, &id(), input)
            .await?
            .with_context(|| format!("{action} 失败"))
    }

    async fn submit(&self, input: Json) -> Result<Handle> {
        let request = id();
        let receipt = self
            .invoke(PROBE, "probe.submit", &request, input)
            .await??;
        let task = text(&receipt, "taskId")?.to_owned();
        ensure!(
            matches!(
                text(&receipt, "state")?,
                "queued" | "running" | "succeeded" | "failed" | "outcomeUnknown" | "cancelled"
            ),
            "未知提交回执状态"
        );
        let handle = Handle { task, request };
        self.status(&handle, true).await?;
        Ok(handle)
    }

    async fn status(&self, handle: &Handle, by_request: bool) -> Result<p::TaskStatus> {
        let mut client = p::task_service_client::TaskServiceClient::new(self.conn.channel());
        let lookup = if by_request {
            Lookup::SubmissionKey(p::TaskSubmissionKey {
                plugin_id: PROBE.into(),
                action: TASK.into(),
                request_id: handle.request.clone(),
            })
        } else {
            Lookup::TaskId(handle.task.clone())
        };
        let status = timeout(
            WAIT,
            client.get_task(auth(
                &self.conn,
                p::GetTaskRequest {
                    lookup: Some(lookup),
                },
            )),
        )
        .await??
        .into_inner();
        handle.verify(&status)?;
        Ok(status)
    }

    async fn terminal(&self, task: &Handle, expected: TaskState) -> Result<p::TaskStatus> {
        timeout(WAIT, async {
            loop {
                let status = self.status(task, false).await?;
                let state = TaskState::try_from(status.state)?;
                if !matches!(state, TaskState::Queued | TaskState::Running) {
                    ensure!(
                        state == expected,
                        "任务 {} 预期 {expected:?}、实际 {state:?}：{:?}",
                        task.task,
                        status.error
                    );
                    ensure!(
                        status.progress.is_none() && status.cancellation_requested.is_none(),
                        "终态遗留瞬时进度或取消请求"
                    );
                    return Ok(status);
                }
                sleep(POLL).await;
            }
        })
        .await
        .context("任务终态等待超时；按输出中的任务 ID 核查")?
    }

    async fn wait_for_chunk(&self, task: &Handle) -> Result<()> {
        timeout(WAIT, async {
            loop {
                let status = self.status(task, false).await?;
                let state = TaskState::try_from(status.state)?;
                ensure!(
                    matches!(state, TaskState::Queued | TaskState::Running),
                    "任务在取消前提前结束：{state:?}，{:?}",
                    status.error
                );
                if status
                    .progress
                    .as_ref()
                    .is_some_and(|p| p.phase == "awaitingCancellation" && p.bytes_transferred > 0)
                {
                    break;
                }
                sleep(POLL).await;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("等候 Worker 暂存写入进度超时")?
    }

    async fn cancel_after_chunk(&self, task: &Handle) -> Result<()> {
        self.wait_for_chunk(task).await?;
        let mut client = p::task_service_client::TaskServiceClient::new(self.conn.channel());
        let result = timeout(
            WAIT,
            client.cancel_task(auth(
                &self.conn,
                p::CancelTaskRequest {
                    task_id: task.task.clone(),
                },
            )),
        )
        .await??
        .into_inner();
        task.verify(&result)?;
        ensure!(
            matches!(TaskState::try_from(result.state)?, TaskState::Running if result.cancellation_requested == Some(true))
                || TaskState::try_from(result.state)? == TaskState::Cancelled,
            "取消回执既未接受请求也未确认取消"
        );
        self.terminal(task, TaskState::Cancelled).await?;
        Ok(())
    }

    async fn success(&self, input: Json) -> Result<Json> {
        let task = self.submit(input).await?;
        let status = self.terminal(&task, TaskState::Succeeded).await?;
        ensure!(status.error.is_none(), "成功任务包含错误");
        output(status.output)
    }
}

struct Handle {
    task: String,
    request: String,
}

impl Handle {
    fn verify(&self, status: &p::TaskStatus) -> Result<()> {
        ensure!(
            status.task_id == self.task
                && status.plugin_id == PROBE
                && status.action == TASK
                && status.request_id == self.request,
            "任务身份不符"
        );
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "要求显式配置真实的隔离 Agent、验收 Worker 和文件提供方场景"]
async fn file_bridge_worker() -> Result<()> {
    let node = Node::connect().await?;
    let pong = node.short("probe.ping", json!({})).await?;
    ensure!(
        pong["ready"] == true
            && pong["pid"]
                .as_f64()
                .is_some_and(|n| n > 0. && n != f64::from(std::process::id())),
        "未得到独立 Worker 回执"
    );
    if node.provider != "ready" {
        let result = node
            .invoke(PROBE, "probe.stat", &id(), json!({"path":node.path("")?}))
            .await?;
        let err = result.err().context("不可用提供方意外成功")?;
        ensure!(
            err.code() == Code::Unavailable
                && err.message().starts_with(&format!("{}:", node.provider)),
            "提供方错误分类不符：{err}"
        );
        if node.provider == "incompatible" {
            let old = node
                .invoke(
                    "file.manager",
                    "file.stat",
                    &id(),
                    json!({"path":node.path("")?}),
                )
                .await??;
            ensure!(old.is_object(), "回退提供方旧公开接口未成功");
        }
        return Ok(());
    }
    let prefix = format!("file-bridge-{}", Uuid::new_v4().simple());
    let directory = node.path(&prefix)?;
    node.short("probe.createDir", json!({"path":directory}))
        .await?;
    let result = verify_file_operations(&node, &prefix).await;
    // 若流程失败则保留此独占验收目录供核查，避免在未知状态下盲目清理或重放。
    result.with_context(|| format!("验收目录：{prefix}"))?;
    ensure!(fs::read_dir(&node.root)?.next().is_none(), "验收目录有残留");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "重载经过隔离身份校验的测试节点文件插件"]
async fn file_bridge_provider_reload_in_flight() -> Result<()> {
    let node = Node::connect().await?;
    ensure!(node.provider == "ready", "重载用例需要已就绪提供方");
    let path = node.path("provider-reload.bin")?;
    let ping = node.short("probe.ping", json!({})).await?;
    let task = node
        .submit(json!({"operation":"cancelWrite", "path":path}))
        .await?;
    node.wait_for_chunk(&task).await?;
    let mut management = p::plugin_management_service_client::PluginManagementServiceClient::new(
        node.conn.channel(),
    );
    let reply = timeout(
        WAIT,
        management.reload_plugin(auth(
            &node.conn,
            p::ReloadPluginRequest {
                request_id: id(),
                plugin_id: "file.manager".into(),
            },
        )),
    )
    .await??
    .into_inner();
    ensure!(reply.applied, "文件提供方重载失败：{:?}", reply.problem);
    node.terminal(&task, TaskState::OutcomeUnknown).await?;
    ensure!(
        fs::read_dir(&node.root)?.next().is_none(),
        "重载后遗留目标或暂存文件"
    );
    ensure!(
        node.short("probe.ping", json!({})).await?["pid"] == ping["pid"],
        "消费者不应被重载"
    );
    node.success(json!({"operation":"write", "path":path}))
        .await?;
    node.short("probe.delete", json!({"path":path})).await?;
    Ok(())
}

async fn verify_file_operations(node: &Node, prefix: &str) -> Result<()> {
    let directory = node.path(prefix)?;
    let file = node.path(&format!("{prefix}/fixture.bin"))?;
    let moved = node.path(&format!("{prefix}/moved.bin"))?;
    let copied = node.path(&format!("{prefix}/copied.bin"))?;
    let cancelled = node.path(&format!("{prefix}/cancelled.bin"))?;
    let fs_dir = node.root.join(prefix);
    let fs_file = fs_dir.join("fixture.bin");
    ensure!(fs_dir.is_dir(), "创建目录没有在宿主生效");
    let written = node
        .success(json!({"operation":"write", "path":file}))
        .await?;
    verify_summary(&written)?;
    ensure!(
        host_digest(&fs_file)? == (BYTES, SHA256.into()),
        "宿主文件字节数或摘要不符"
    );
    let read = node
        .success(json!({"operation":"read", "path":file}))
        .await?;
    verify_summary(&read)?;
    #[cfg(target_os = "linux")]
    verify_authority_boundary(node, prefix).await?;

    let stat = node.short("probe.stat", json!({"path":file})).await?;
    ensure!(
        stat["entry"]["kind"] == "file" && stat["entry"]["size"].as_f64() == Some(BYTES as f64),
        "文件元数据不符"
    );
    ensure!(
        !text(&stat["entry"], "identity")?.is_empty()
            && !text(&stat["entry"], "revision")?.is_empty(),
        "缺少对象身份或版本"
    );
    let overwrite = node
        .submit(json!({"operation":"write", "path":file}))
        .await?;
    ensure!(
        node.terminal(&overwrite, TaskState::Failed)
            .await?
            .error
            .is_some(),
        "未确认无覆盖失败"
    );
    let stale = node
        .submit(json!({"operation":"write", "path":file,"revision":"deliberately-stale"}))
        .await?;
    ensure!(
        node.terminal(&stale, TaskState::Failed)
            .await?
            .error
            .is_some(),
        "过期版本没有使写入失败"
    );
    let aborted = node
        .success(json!({"operation":"abort", "path":file,"replace":true}))
        .await?;
    ensure!(aborted["aborted"] == true, "写入中止未获确认");
    ensure!(
        host_digest(&fs_file)? == (BYTES, SHA256.into()),
        "失败或中止破坏已有文件"
    );

    let pending = node
        .submit(json!({"operation":"cancelWrite", "path":cancelled}))
        .await?;
    println!("在途写入任务 ID：{}", pending.task);
    node.cancel_after_chunk(&pending).await?;
    ensure!(
        !fs_dir.join("cancelled.bin").exists(),
        "取消写入错误发布目标"
    );
    ensure!(
        fs::read_dir(&fs_dir)?.count() == 1,
        "取消或中止留下暂存文件"
    );

    node.short("probe.move", json!({"source":file,"target":moved}))
        .await?;
    ensure!(
        !fs_file.exists() && fs_dir.join("moved.bin").is_file(),
        "移动未在宿主生效"
    );
    node.success(json!({"operation":"copy", "path":moved,"target":copied}))
        .await?;
    ensure!(
        host_digest(&fs_dir.join("copied.bin"))? == (BYTES, SHA256.into()),
        "复制文件字节数或摘要不符"
    );
    let first = node
        .short("probe.list", json!({"path":directory,"limit":1}))
        .await?;
    let second = node
        .short(
            "probe.list",
            json!({"path":directory,"limit":1,"cursor":text(&first,"nextCursor")?}),
        )
        .await?;
    ensure!(
        first["generation"] == second["generation"] && second["nextCursor"].is_null(),
        "分页未保持同一授权代次或末页游标有误"
    );
    let entry_name = |page: &Json| -> Result<String> {
        ensure!(
            page["entries"]
                .as_array()
                .is_some_and(|items| items.len() == 1),
            "单页项目数不符"
        );
        Ok(text(&page["entries"][0], "name")?.to_owned())
    };
    let mut names = [entry_name(&first)?, entry_name(&second)?];
    names.sort();
    ensure!(
        names == ["copied.bin", "moved.bin"],
        "分页文件名不符：{names:?}"
    );

    node.short("probe.delete", json!({"path":copied})).await?;
    ensure!(!fs_dir.join("copied.bin").exists(), "普通删除未在宿主生效");
    let refused = node
        .invoke(
            PROBE,
            "probe.submit",
            &id(),
            json!({"operation":"removeTree", "path":directory}),
        )
        .await?;
    ensure!(
        refused
            .err()
            .is_some_and(|err| err.code() == Code::InvalidArgument),
        "未确认的递归删除没有被拒绝"
    );
    ensure!(fs_dir.join("moved.bin").is_file(), "未确认的删除破坏原文件");
    node.success(json!({"operation":"removeTree", "path":directory,"confirm":true}))
        .await?;
    ensure!(!fs_dir.exists(), "递归删除未在宿主生效");
    Ok(())
}

#[cfg(target_os = "linux")]
async fn verify_authority_boundary(node: &Node, prefix: &str) -> Result<()> {
    // 只新增指向本测试私有临时数据的链接，不触及授权根外的任何现有内容。
    let outside = tempfile::tempdir()?;
    ensure!(
        !fs::canonicalize(outside.path())?.starts_with(&node.authority),
        "系统临时目录必须在本轮文件授权根外"
    );
    let target = outside.path().join("private-fixture");
    fs::write(&target, b"isolated boundary fixture")?;
    let link = node.root.join(prefix).join("outside-link");
    std::os::unix::fs::symlink(&target, &link)?;
    let check = async {
        let task = node
            .submit(
                json!({"operation":"read","path":node.path(&format!("{prefix}/outside-link"))?}),
            )
            .await?;
        let status = node.terminal(&task, TaskState::Failed).await?;
        ensure!(
            status.output.is_none() && status.error.is_some(),
            "越界读取返回了内容或缺少拒绝原因"
        );
        Ok::<(), anyhow::Error>(())
    }
    .await;
    fs::remove_file(&link)?;
    check
}

fn verify_summary(result: &Json) -> Result<()> {
    ensure!(
        result["bytes"].as_f64() == Some(BYTES as f64) && result["sha256"] == SHA256,
        "Worker 分块字节数或 SHA-256 不符"
    );
    Ok(())
}

fn host_digest(path: &Path) -> Result<(u64, String)> {
    let mut input = fs::File::open(path)?;
    let mut sha = Sha256::new();
    let mut bytes = 0;
    let mut data = [0; 32 * 1024];
    loop {
        let size = input.read(&mut data)?;
        if size == 0 {
            break;
        }
        bytes += size as u64;
        ensure!(bytes <= BYTES, "验收产物超出预期大小");
        sha.update(&data[..size]);
    }
    Ok((bytes, hex::encode(sha.finalize())))
}

fn variable_path(name: &str) -> Result<PathBuf> {
    let path = PathBuf::from(env::var_os(name).with_context(|| format!("缺少 {name}"))?);
    ensure!(
        path.is_absolute() && !path.components().any(|p| p == Component::ParentDir),
        "{name} 须为无上级跳转的绝对路径"
    );
    Ok(path)
}

fn reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

fn id() -> String {
    Uuid::new_v4().to_string()
}

fn auth<T>(conn: &Connection, value: T) -> Request<T> {
    let mut request = Request::new(value);
    conn.authorize(&mut request);
    request
}

fn text<'a>(value: &'a Json, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .with_context(|| format!("回执缺少非空字符串字段 {key}"))
}

fn structure(input: Json) -> Result<Struct> {
    let Json::Object(fields) = input else {
        bail!("请求必须为对象");
    };
    Ok(Struct {
        fields: fields
            .into_iter()
            .map(|(k, v)| Ok((k, proto_value(v)?)))
            .collect::<Result<_>>()?,
    })
}

fn proto_value(input: Json) -> Result<Value> {
    let kind = match input {
        Json::Null => Kind::NullValue(0),
        Json::Number(n) => Kind::NumberValue(n.as_f64().context("无效数字")?),
        Json::Bool(b) => Kind::BoolValue(b),
        Json::String(s) => Kind::StringValue(s),
        Json::Object(_) => Kind::StructValue(structure(input)?),
        Json::Array(v) => Kind::ListValue(ListValue {
            values: v.into_iter().map(proto_value).collect::<Result<_>>()?,
        }),
    };
    Ok(Value { kind: Some(kind) })
}

fn output(value: Option<Struct>) -> Result<Json> {
    Ok(Json::Object(
        value
            .context("回执缺少对象")?
            .fields
            .into_iter()
            .map(|(k, v)| Ok((k, json_value(v)?)))
            .collect::<Result<_>>()?,
    ))
}

fn json_value(value: Value) -> Result<Json> {
    Ok(match value.kind.context("回执字段缺少类型")? {
        Kind::NullValue(_) => Json::Null,
        Kind::NumberValue(n) => json!(n),
        Kind::BoolValue(b) => json!(b),
        Kind::StringValue(s) => json!(s),
        Kind::StructValue(s) => output(Some(s))?,
        Kind::ListValue(v) => Json::Array(
            v.values
                .into_iter()
                .map(json_value)
                .collect::<Result<_>>()?,
        ),
    })
}
