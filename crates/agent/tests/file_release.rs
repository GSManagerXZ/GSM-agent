//! 同机、独立真实节点验收；禁止对在役节点运行。
//! cargo test --locked -p gsm-agent --test file_release -- --ignored --nocapture
//! GSM_E2E_FILE=isolated；GSM_E2E_ACCESS=独立节点 connection-info.json 绝对路径；
//! GSM_E2E_FILE_NODE_ID=该节点 ID；GSM_E2E_FILE_DIR=同机宿主空目录的绝对路径；
//! Linux 还必须设置 GSM_E2E_FILE_AUTH_ROOT=该节点实际授权的宿主绝对根；RPC 使用授权根内的 `/...` 路径。
//! GSM_E2E_FILE_NETWORK=ready|missing|disabled，对应三个外部预先配置的节点场景。
//! 可选 GSM_E2E_FILE_TASK_DB=同一隔离节点 tasks.sqlite3 绝对路径，只读核验任务库；
//! 默认在接入文件同目录存在任务库时自动检查。
//! 本驱动不改节点配置，不安装、不启停任何插件。应从能读回验收目录的账户运行。

use anyhow::{Context, Result, bail, ensure};
use gsm_node_api::{AccessInfo, Connection, proto as p};
use p::{TaskState, get_task_request::Lookup};
use prost_types::{ListValue, Struct, Value, value::Kind};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env, fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep, timeout},
};
use tonic::{Code, Request, Response, Status};
use uuid::Uuid;

const PLUGIN: &str = "file.manager";
const NETWORK: &str = "network.egress";
const OFFLINE: &str = "file.offline.download";
const WAIT: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(60);
const DATA: &[u8] = b"controlled offline fixture\n";
const OLD: &str = "original bytes\n";
const UTF8: &str = "\u{6587}\u{4ef6}\u{1f642}\r\nsecond line\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Network {
    Ready,
    Missing,
    Disabled,
}

struct Test {
    access: AccessInfo,
    node_id: Uuid,
    root: PathBuf,
    #[cfg(target_os = "linux")]
    auth_root: PathBuf,
    task_db: Option<PathBuf>,
    network: Network,
    marker: String,
}

impl Test {
    fn settings() -> Result<Self> {
        ensure!(
            env::var("GSM_E2E_FILE").as_deref() == Ok("isolated"),
            "缺少隔离节点显式确认"
        );
        let access = variable_path("GSM_E2E_ACCESS")?;
        let root = variable_path("GSM_E2E_FILE_DIR")?;
        ensure!(
            access.is_file() && !reparse(&fs::symlink_metadata(&access)?),
            "接入文件不是普通文件"
        );
        let meta = fs::symlink_metadata(&root)?;
        ensure!(
            meta.is_dir() && !reparse(&meta) && root.parent().is_some(),
            "验收目录须为非根、非链接的已有目录"
        );
        let canonical = fs::canonicalize(&root)?;
        // Windows canonicalize 可能附加扩展路径前缀，RPC 使用经组件核对的普通路径。
        ensure!(fs::read_dir(&canonical)?.next().is_none(), "验收目录不为空");
        ensure!(
            !fs::canonicalize(&access)?.starts_with(&canonical),
            "凭据不能位于验收目录"
        );
        for ancestor in root.ancestors().filter(|p| p.parent().is_some()) {
            ensure!(
                !reparse(&fs::symlink_metadata(ancestor)?),
                "验收目录或其父路径经过链接或重解析点"
            );
        }
        #[cfg(target_os = "linux")]
        let auth_root = {
            let configured = variable_path("GSM_E2E_FILE_AUTH_ROOT")?;
            let resolved = fs::canonicalize(&configured)?;
            ensure!(
                resolved.is_dir() && configured == resolved && canonical.starts_with(&resolved),
                "Linux 授权根须为无链接的宿主绝对目录，且包含验收目录"
            );
            resolved
        };
        #[cfg(target_os = "linux")]
        let root = canonical;
        let task_db = if env::var_os("GSM_E2E_FILE_TASK_DB").is_some() {
            Some(variable_path("GSM_E2E_FILE_TASK_DB")?)
        } else {
            let sibling = access.with_file_name("tasks.sqlite3");
            sibling.try_exists()?.then_some(sibling)
        };
        if let Some(db) = &task_db {
            let meta = fs::symlink_metadata(db)?;
            ensure!(
                meta.is_file() && !reparse(&meta),
                "任务库须为已存在的普通文件"
            );
        }
        let access = AccessInfo::read(&access).map_err(|_| anyhow::anyhow!("无法读取接入凭据"))?;
        let address: SocketAddr = access
            .endpoint
            .strip_prefix("https://")
            .or_else(|| access.endpoint.strip_prefix("http://"))
            .and_then(|s| s.trim_end_matches('/').parse().ok())
            .context("接入地址须为 HTTP(S) 数字环回地址和显式端口")?;
        ensure!(
            address.ip().is_loopback() && !matches!(address.port(), 0 | 4941),
            "禁止连接非环回或产品默认端口"
        );
        let node_id = env::var("GSM_E2E_FILE_NODE_ID")?.parse()?;
        let network = match env::var("GSM_E2E_FILE_NETWORK")?.as_str() {
            "ready" => Network::Ready,
            "missing" => Network::Missing,
            "disabled" => Network::Disabled,
            _ => bail!("GSM_E2E_FILE_NETWORK 须为 ready、missing 或 disabled"),
        };
        Ok(Self {
            access,
            node_id,
            root,
            #[cfg(target_os = "linux")]
            auth_root,
            task_db,
            network,
            marker: format!("file-e2e-{}", Uuid::new_v4().simple()),
        })
    }

    async fn connect(&self) -> Result<Connection> {
        let conn = timeout(WAIT, Connection::connect(&self.access))
            .await
            .context("节点管理连接超时")?
            .map_err(|_| anyhow::anyhow!("节点管理连接失败"))?;
        let mut client = p::node_service_client::NodeServiceClient::new(conn.channel());
        let unauth = timeout(WAIT, client.get_node_info(Request::new(()))).await?;
        expect_code(unauth, Code::Unauthenticated, "无 Bearer 节点查询")?;
        let info = reply(
            timeout(WAIT, client.get_node_info(auth(&conn, ()))).await?,
            "节点身份查询",
        )?;
        ensure!(
            info.node_id.parse::<Uuid>().ok() == Some(self.node_id),
            "真实节点 ID 不符，停止验收"
        );
        Ok(conn)
    }

    fn private<T: std::fmt::Debug>(&self, value: &T) -> Result<()> {
        let rendered = format!("{value:?}");
        ensure!(
            !rendered.contains(&self.marker) && !rendered.contains(&self.access.token),
            "RPC 回执泄露签名或节点凭据（值不输出）"
        );
        Ok(())
    }

    fn persisted(&self, task: &Task, expected: &str) -> Result<()> {
        let Some(path) = &self.task_db else {
            return Ok(());
        };
        use rusqlite::{Connection as Db, OpenFlags, params};
        let db = Db::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| anyhow::anyhow!("未能以只读方式打开隔离节点任务库"))?;
        db.busy_timeout(Duration::from_secs(2))?;
        let (state, input, result, error): (String, Vec<u8>, Option<Vec<u8>>, Option<String>) = db.query_row(
            "SELECT state, input, output, error FROM tasks WHERE task_id=?1 AND plugin_id=?2 AND action=?3 AND request_id=?4",
            params![task.id, PLUGIN, task.action, task.request],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).map_err(|_| anyhow::anyhow!("任务库未按原请求键取回同一记录"))?;
        ensure!(state == expected, "持久任务状态与 RPC 不符");
        let input =
            std::str::from_utf8(&input).map_err(|_| anyhow::anyhow!("任务库输入编码错误"))?;
        self.private(&input)?;
        if let Some(result) = result {
            let result =
                std::str::from_utf8(&result).map_err(|_| anyhow::anyhow!("任务库输出编码错误"))?;
            self.private(&result)?;
        }
        self.private(&error)?;
        let params: Json =
            serde_json::from_str(input).map_err(|_| anyhow::anyhow!("任务库输入不是 JSON"))?;
        ensure!(
            params.get("url").is_none()
                && !string(&params, "inputRef")?.is_empty()
                && !string(&params, "generation")?.is_empty()
                && !string(&params, "path")?.is_empty()
                && params["overwrite"].is_boolean(),
            "离线持久输入未保留目标、授权代次和不透明引用"
        );
        Ok(())
    }

    async fn inventory(&self, conn: &Connection) -> Result<()> {
        let mut client =
            p::plugin_management_service_client::PluginManagementServiceClient::new(conn.channel());
        let inventory = reply(
            timeout(WAIT, client.list_plugins(auth(conn, ()))).await?,
            "插件清单",
        )?;
        let installed = |id: &str| {
            inventory
                .installed
                .iter()
                .find(|item| item.metadata.as_ref().is_some_and(|m| m.plugin_id == id))
        };
        ensure!(
            installed(PLUGIN).is_some_and(|p| p.enabled),
            "文件插件未启用"
        );
        let network = installed(NETWORK);
        ensure!(
            match self.network {
                Network::Ready => network.is_some_and(|p| p.enabled),
                Network::Missing => network.is_none(),
                Network::Disabled => network.is_some_and(|p| !p.enabled),
            },
            "联网插件清单与指定场景不符"
        );
        Ok(())
    }

    fn rpc_args(&self, args: Json) -> Result<Json> {
        #[cfg(target_os = "linux")]
        {
            let mut args = args;
            let fields = args.as_object_mut().context("请求结构须为对象")?;
            for key in ["path", "source", "target"] {
                let Some(value) = fields.get_mut(key) else {
                    continue;
                };
                let host = Path::new(
                    value
                        .as_str()
                        .with_context(|| format!("{key} 须为路径字符串"))?,
                );
                ensure!(host.starts_with(&self.root), "RPC 文件路径须位于验收目录内");
                let relative = host
                    .strip_prefix(&self.auth_root)
                    .context("RPC 文件路径不在授权根内")?;
                ensure!(
                    relative
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                    "RPC 文件路径包含无效组件"
                );
                let resolved = Path::new("/").join(relative);
                *value = Json::String(
                    resolved
                        .to_str()
                        .context("RPC 文件路径不是 UTF-8")?
                        .to_owned(),
                );
            }
            Ok(args)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(args)
        }
    }

    async fn invoke_raw(
        &self,
        conn: &Connection,
        action: &str,
        key: &str,
        args: Json,
    ) -> Result<Result<Response<p::InvokeReply>, Status>> {
        let mut client = p::plugin_service_client::PluginServiceClient::new(conn.channel());
        let result = timeout(
            WAIT,
            client.invoke(auth(
                conn,
                p::InvokeRequest {
                    request_id: key.into(),
                    plugin_id: PLUGIN.into(),
                    action: action.into(),
                    input: Some(structure(self.rpc_args(args)?)?),
                },
            )),
        )
        .await
        .with_context(|| format!("{action} 超时"))?;
        match &result {
            Ok(r) => self.private(r.get_ref())?,
            Err(e) => self.private(e)?,
        }
        Ok(result)
    }

    async fn invoke(
        &self,
        conn: &Connection,
        action: &str,
        key: &str,
        args: Json,
    ) -> Result<p::InvokeReply> {
        let result = reply(self.invoke_raw(conn, action, key, args).await?, action)?;
        ensure!(
            result.request_id == key && result.generation > 0 && !result.plugin_version.is_empty(),
            "{action} 回执请求号或插件身份错误"
        );
        Ok(result)
    }

    async fn immediate(&self, conn: &Connection, action: &str, args: Json) -> Result<Json> {
        let result = self.invoke(conn, action, &id(), args).await?;
        ensure!(result.task.is_none(), "{action} 意外返回宿主任务");
        output(result.output)
    }

    async fn task(&self, conn: &Connection, key: &Task, by_key: bool) -> Result<p::TaskStatus> {
        let mut client = p::task_service_client::TaskServiceClient::new(conn.channel());
        let lookup = if by_key {
            Lookup::SubmissionKey(p::TaskSubmissionKey {
                plugin_id: PLUGIN.into(),
                action: key.action.into(),
                request_id: key.request.clone(),
            })
        } else {
            Lookup::TaskId(key.id.clone())
        };
        let result = timeout(
            WAIT,
            client.get_task(auth(
                conn,
                p::GetTaskRequest {
                    lookup: Some(lookup),
                },
            )),
        )
        .await?;
        match &result {
            Ok(r) => self.private(r.get_ref())?,
            Err(e) => self.private(e)?,
        }
        let status = reply(result, "GetTask")?;
        key.verify(&status)?;
        Ok(status)
    }

    async fn submit(
        &self,
        conn: &Connection,
        action: &'static str,
        request: String,
        args: Json,
    ) -> Result<Task> {
        let submit = if action == OFFLINE {
            "file.offline.submit".to_owned()
        } else {
            format!("{action}.submit")
        };
        let receipt = self.invoke(conn, &submit, &request, args).await?;
        ensure!(receipt.task.is_none(), "短提交不应把自身当作持久任务");
        let receipt = output(receipt.output)?;
        let task = Task {
            id: string(&receipt, "taskId")?.into(),
            action,
            request,
        };
        ensure!(!task.id.is_empty(), "提交未返回任务 ID");
        if action == OFFLINE {
            ensure!(
                matches!(
                    string(&receipt, "state")?,
                    "queued" | "running" | "succeeded" | "failed" | "outcomeUnknown" | "cancelled"
                ),
                "离线提交缺少合法状态"
            );
        }
        self.task(conn, &task, true).await?;
        Ok(task)
    }

    async fn wait(
        &self,
        conn: &Connection,
        task: &Task,
        expected: TaskState,
    ) -> Result<p::TaskStatus> {
        timeout(WAIT, async {
            loop {
                let status = self.task(conn, task, false).await?;
                let actual = state(&status)?;
                if !matches!(actual, TaskState::Queued | TaskState::Running) {
                    ensure!(
                        actual == expected,
                        "{} 预期 {expected:?}，实际 {actual:?}",
                        task.action
                    );
                    ensure!(
                        status.progress.is_none() && status.cancellation_requested.is_none(),
                        "终态不应携带瞬时进度或取消意图"
                    );
                    if task.action == OFFLINE {
                        let persisted_state = match actual {
                            TaskState::Succeeded => "succeeded",
                            TaskState::Failed => "failed",
                            TaskState::Cancelled => "cancelled",
                            TaskState::OutcomeUnknown => "outcome_unknown",
                            _ => bail!("任务终态无法映射到持久库"),
                        };
                        self.persisted(task, persisted_state)?;
                    }
                    return Ok(status);
                }
                sleep(POLL).await;
            }
        })
        .await
        .with_context(|| format!("{} 终态等待超时", task.action))?
    }

    async fn success(&self, conn: &Connection, action: &'static str, args: Json) -> Result<Json> {
        let task = self.submit(conn, action, id(), args).await?;
        let result = self.wait(conn, &task, TaskState::Succeeded).await?;
        ensure!(result.error.is_none(), "成功任务包含错误");
        output(result.output)
    }

    async fn cancel(&self, conn: &Connection, task: &Task) -> Result<TaskState> {
        let mut client = p::task_service_client::TaskServiceClient::new(conn.channel());
        let result = timeout(
            WAIT,
            client.cancel_task(auth(
                conn,
                p::CancelTaskRequest {
                    task_id: task.id.clone(),
                },
            )),
        )
        .await?;
        match &result {
            Ok(r) => self.private(r.get_ref())?,
            Err(e) => self.private(e)?,
        }
        let status = reply(result, "CancelTask")?;
        task.verify(&status)?;
        let state = state(&status)?;
        ensure!(
            match state {
                TaskState::Running => status.cancellation_requested == Some(true),
                TaskState::Cancelled => status.cancellation_requested.is_none(),
                _ => false,
            },
            "取消回执既不是已请求也不是已确认终态"
        );
        Ok(state)
    }
}

fn variable_path(name: &str) -> Result<PathBuf> {
    let path = PathBuf::from(env::var_os(name).with_context(|| format!("缺少 {name}"))?);
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        "{name} 须是无上级跳转的绝对路径"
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
    let mut req = Request::new(value);
    conn.authorize(&mut req);
    req
}

fn reply<T>(result: Result<Response<T>, Status>, label: &str) -> Result<T> {
    result
        .map(Response::into_inner)
        .map_err(|err| anyhow::anyhow!("{label}: gRPC {:?}", err.code()))
}

fn expect_code<T>(result: Result<Response<T>, Status>, code: Code, label: &str) -> Result<()> {
    ensure!(
        result.as_ref().err().map(Status::code) == Some(code),
        "{label}: 预期 gRPC {code:?}，实际 {:?}",
        result.as_ref().err().map(Status::code)
    );
    Ok(())
}

fn structure(value: Json) -> Result<Struct> {
    let Json::Object(fields) = value else {
        bail!("请求结构须为对象")
    };
    Ok(Struct {
        fields: fields
            .into_iter()
            .map(|(k, v)| Ok((k, proto_value(v)?)))
            .collect::<Result<_>>()?,
    })
}

fn proto_value(value: Json) -> Result<Value> {
    let kind = match value {
        Json::Null => Kind::NullValue(0),
        Json::Bool(v) => Kind::BoolValue(v),
        Json::Number(v) => Kind::NumberValue(v.as_f64().context("字段不是有限数字")?),
        Json::String(v) => Kind::StringValue(v),
        Json::Object(_) => Kind::StructValue(structure(value)?),
        Json::Array(v) => Kind::ListValue(ListValue {
            values: v.into_iter().map(proto_value).collect::<Result<_>>()?,
        }),
    };
    Ok(Value { kind: Some(kind) })
}

fn output(value: Option<Struct>) -> Result<Json> {
    let value = value.context("回执缺少输出对象")?;
    Ok(Json::Object(
        value
            .fields
            .into_iter()
            .map(|(k, v)| Ok((k, json_value(v)?)))
            .collect::<Result<_>>()?,
    ))
}

fn json_value(v: Value) -> Result<Json> {
    Ok(match v.kind.context("回执字段缺少类型")? {
        Kind::NullValue(_) => Json::Null,
        Kind::BoolValue(v) => json!(v),
        Kind::NumberValue(v) => {
            Json::Number(serde_json::Number::from_f64(v).context("回执数字不是有限值")?)
        }
        Kind::StringValue(v) => json!(v),
        Kind::StructValue(v) => output(Some(v))?,
        Kind::ListValue(v) => Json::Array(
            v.values
                .into_iter()
                .map(json_value)
                .collect::<Result<_>>()?,
        ),
    })
}

fn string<'a>(value: &'a Json, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("回执缺少字符串字段 {key}"))
}

fn state(value: &p::TaskStatus) -> Result<TaskState> {
    let state = TaskState::try_from(value.state)?;
    ensure!(state != TaskState::Unspecified, "任务状态未指定");
    Ok(state)
}

struct Task {
    id: String,
    action: &'static str,
    request: String,
}
impl Task {
    fn verify(&self, status: &p::TaskStatus) -> Result<()> {
        ensure!(
            status.task_id == self.id
                && status.action == self.action
                && status.request_id == self.request
                && status.plugin_id == PLUGIN,
            "任务回执串到其他请求或插件"
        );
        ensure!(
            status.created_at_ms > 0
                && status.updated_at_ms >= status.created_at_ms
                && !status.plugin_version.is_empty(),
            "任务快照身份或时间不合法"
        );
        Ok(())
    }
}

fn existing(path: &Path, expected: &[u8]) -> Result<()> {
    ensure!(fs::read(path)? == expected, "本地内容与期望不符");
    Ok(())
}

fn names(path: &Path) -> Result<BTreeSet<std::ffi::OsString>> {
    fs::read_dir(path)?.map(|e| Ok(e?.file_name())).collect()
}

async fn crud(test: &Test, conn: &Connection, root: &Path) -> Result<()> {
    let dir = root.join("crud");
    let file = dir.join("\u{6587}\u{4ef6}.txt");
    let other = dir.join("other.txt");
    let moved = root.join("moved.txt");
    let renamed = dir.join("renamed.txt");
    let copy = root.join("copy");
    test.immediate(
        conn,
        "file.create",
        json!({"path": dir, "kind":"directory"}),
    )
    .await?;
    for path in [&file, &other] {
        test.immediate(conn, "file.create", json!({"path": path, "kind":"file"}))
            .await?;
    }
    let mut seen = BTreeSet::new();
    let mut cursor = None;
    for page in 0..2 {
        let mut input = json!({"path":dir,"limit":1});
        if let Some(cursor) = cursor.take() {
            input["cursor"] = cursor;
        }
        let list = test.immediate(conn, "file.list", input).await?;
        let entries = list["entries"].as_array().context("分页条目不是列表")?;
        ensure!(
            entries.len() == 1 && !string(&list, "generation")?.is_empty(),
            "分页大小或授权代次错误"
        );
        ensure!(
            seen.insert(string(&entries[0], "name")?.to_owned()),
            "分页重复条目"
        );
        cursor = list.get("nextCursor").cloned();
        ensure!(
            cursor
                .as_ref()
                .and_then(Json::as_str)
                .is_some_and(|s| !s.is_empty())
                == (page == 0),
            "错误的分页继续字段"
        );
    }
    ensure!(
        seen == BTreeSet::from(["\u{6587}\u{4ef6}.txt".into(), "other.txt".into()]),
        "分页结果缺少原文件名"
    );
    let read = test
        .immediate(conn, "file.readText", json!({"path":file}))
        .await?;
    ensure!(string(&read, "text")?.is_empty(), "新文件不为空");
    let old_revision = string(&read, "revision")?;
    let write = test
        .immediate(
            conn,
            "file.writeText",
            json!({"path":file,"revision":old_revision,"text":UTF8}),
        )
        .await?;
    let revision = string(&write, "revision")?;
    ensure!(revision != old_revision, "文本写入未更新版本");
    expect_code(
        test.invoke_raw(
            conn,
            "file.writeText",
            &id(),
            json!({"path":file,"revision":old_revision,"text":"must not appear"}),
        )
        .await?,
        Code::InvalidArgument,
        "过期文本版本",
    )?;
    let read = test
        .immediate(conn, "file.readText", json!({"path":file}))
        .await?;
    ensure!(
        string(&read, "text")? == UTF8 && string(&read, "revision")? == revision,
        "UTF-8 或版本往返错误"
    );
    let stat = test
        .immediate(conn, "file.stat", json!({"path":file}))
        .await?;
    ensure!(
        string(&stat, "kind")? == "file"
            && string(&stat, "size")?.parse::<usize>()? == UTF8.len()
            && string(&stat, "revision")? == revision,
        "文件属性类型或值错误"
    );
    test.immediate(conn, "file.move", json!({"source":file,"target":renamed}))
        .await?;
    test.immediate(conn, "file.move", json!({"source":renamed,"target":moved}))
        .await?;
    ensure!(!file.exists() && !renamed.exists(), "改名或移动留下源文件");
    existing(&moved, UTF8.as_bytes())?;
    test.success(conn, "file.copy", json!({"source":dir,"target":copy}))
        .await?;
    existing(&copy.join("other.txt"), b"")?;
    test.immediate(conn, "file.delete", json!({"path":other}))
        .await?;
    ensure!(!other.exists(), "删除后文件仍存在");
    test.success(conn, "file.removeTree", json!({"path":copy,"confirm":true}))
        .await?;
    ensure!(!copy.exists(), "递归删除后目录仍存在");
    Ok(())
}

async fn archives(test: &Test, conn: &Connection, root: &Path) -> Result<()> {
    let source = root.join("moved.txt");
    for (suffix, format, magic) in [
        ("zip", "zip", b"PK\x03\x04".as_slice()),
        ("7z", "7z", b"7z\xbc\xaf\x27\x1c".as_slice()),
        ("tar", "tar", b"moved.txt".as_slice()),
        ("tgz", "tar.gz", b"\x1f\x8b".as_slice()),
    ] {
        let archive = root.join(format!("file.{suffix}"));
        let dest = root.join(format!("from-{suffix}"));
        let mut args = json!({"source":source,"target":archive});
        if suffix != "zip" {
            args["format"] = json!(suffix);
        }
        let created = test.success(conn, "file.archive.create", args).await?;
        let bytes = fs::read(&archive)?;
        ensure!(
            bytes.starts_with(magic)
                && string(&created, "format")? == format
                && string(&created, "size")?.parse::<usize>()? == bytes.len(),
            "归档格式、文件签名或大小错误：{suffix}"
        );
        test.success(
            conn,
            "file.archive.extract",
            json!({"source":archive,"target":dest}),
        )
        .await?;
        existing(&dest.join("moved.txt"), UTF8.as_bytes())?;
        let conflict = test
            .submit(
                conn,
                "file.archive.extract",
                id(),
                json!({"source":archive,"target":dest}),
            )
            .await?;
        test.wait(conn, &conflict, TaskState::Failed).await?;
        existing(&dest.join("moved.txt"), UTF8.as_bytes())?;
    }
    Ok(())
}

struct Origin {
    listener: TcpListener,
    marker: String,
}
impl Origin {
    async fn start(marker: &str) -> Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(("127.0.0.1", 0)).await?,
            marker: marker.into(),
        })
    }
    fn url(&self, scheme: &str, route: &str) -> Result<String> {
        Ok(format!(
            "{scheme}://{}/{route}?signature={}",
            self.listener.local_addr()?,
            self.marker
        ))
    }
    async fn accept(&self, route: &str, token: &str) -> Result<TcpStream> {
        timeout(WAIT, async {
            let (mut stream, peer) = self.listener.accept().await?;
            ensure!(peer.ip().is_loopback(), "源站接受了非环回连接");
            let mut raw = Vec::new();
            while !raw.ends_with(b"\r\n\r\n") {
                ensure!(raw.len() < 16 * 1024, "夹具请求头超过上限");
                raw.push(stream.read_u8().await?);
            }
            let headers =
                std::str::from_utf8(&raw).map_err(|_| anyhow::anyhow!("源站请求头编码无效"))?;
            let mut lines = headers.split("\r\n");
            let line = format!("GET /{route}?signature={} HTTP/1.1", self.marker);
            ensure!(
                lines.next() == Some(line.as_str()),
                "源站未收到预期 GET 和合成签名"
            );
            ensure!(
                !headers.contains(token)
                    && !lines.any(|line| line.split_once(':').is_some_and(|(key, _)| matches!(
                        key.to_ascii_lowercase().as_str(),
                        "authorization" | "proxy-authorization" | "cookie"
                    ))),
                "源站收到管理凭据或非预期授权头（值不输出）"
            );
            Ok(stream)
        })
        .await
        .context("源站接受请求超时")?
    }
}

async fn closed(stream: &mut TcpStream) -> Result<()> {
    match timeout(WAIT, stream.read_u8())
        .await
        .context("源站未观察到节点断开连接")?
    {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(())
        }
        _ => bail!("源站未观察到预期的 EOF 或连接重置"),
    }
}

async fn send(stream: &mut TcpStream, bytes: &[u8]) -> Result<()> {
    timeout(WAIT, stream.write_all(bytes)).await??;
    Ok(())
}

async fn progress(
    test: &Test,
    conn: &Connection,
    task: &Task,
    min: u64,
    total: Option<u64>,
) -> Result<()> {
    timeout(WAIT, async {
        loop {
            let snapshot = test.task(conn, task, false).await?;
            ensure!(
                state(&snapshot)? == TaskState::Running
                    && snapshot.cancellation_requested == Some(false),
                "下载没有处于可取消运行状态"
            );
            if let Some(p) = snapshot.progress {
                ensure!(
                    p.phase == "downloading" && p.total_bytes == total,
                    "在线进度混淆未知长度或下载阶段"
                );
                if p.bytes_transferred >= min {
                    return Ok(());
                }
            }
            sleep(POLL).await;
        }
    })
    .await
    .context("未观察到实际落盘进度")?
}

async fn complete_body(stream: &mut TcpStream) -> Result<()> {
    send(
        stream,
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            DATA.len()
        )
        .as_bytes(),
    )
    .await?;
    send(stream, DATA).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn offline(test: &Test, conn: &Connection, root: &Path) -> Result<()> {
    let origin = Origin::start(&test.marker).await?;
    let old = root.join("old.txt");
    fs::write(&old, OLD)?;
    let candidate = root.join("fresh.txt");
    let unchanged = names(root)?;
    if test.network != Network::Ready {
        let task = test
            .submit(
                conn,
                OFFLINE,
                id(),
                json!({"path":candidate,"url":origin.url("http", "unexpected")?}),
            )
            .await?;
        let result = test.wait(conn, &task, TaskState::Failed).await?;
        let reason = match test.network {
            Network::Missing => "\u{672a}\u{5b89}\u{88c5}",
            Network::Disabled => "\u{5df2}\u{7981}\u{7528}",
            Network::Ready => unreachable!(),
        };
        ensure!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains(reason)),
            "离线错误未区分联网插件缺失和禁用"
        );
        ensure!(
            timeout(Duration::from_millis(250), origin.listener.accept())
                .await
                .is_err(),
            "无联网插件时仍访问了源站"
        );
        ensure!(names(root)? == unchanged, "联网失败后出现目标或暂存残留");
        test.immediate(conn, "file.stat", json!({"path":old}))
            .await?;
        return Ok(());
    }

    // 开放未知长度正文；重新建 TLS 通道后依旧按提交键和任务 ID 查询。
    let digest = hex::encode(Sha256::digest(DATA));
    let unknown = test
        .submit(
            conn,
            OFFLINE,
            id(),
            json!({"path":candidate,"url":origin.url("http", "unknown")?,"sha256":digest}),
        )
        .await?;
    let mut wire = origin.accept("unknown", &test.access.token).await?;
    send(
        &mut wire,
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    )
    .await?;
    let reconnected = test.connect().await?;
    let found = test.task(&reconnected, &unknown, true).await?;
    ensure!(
        state(&found)? == TaskState::Running,
        "重连接后未取回同一运行任务"
    );
    progress(test, &reconnected, &unknown, 0, None).await?;
    ensure!(!candidate.exists(), "正文未完整便提前发布");
    send(&mut wire, format!("{:x}\r\n", DATA.len()).as_bytes()).await?;
    send(&mut wire, DATA).await?;
    send(&mut wire, b"\r\n0\r\n\r\n").await?;
    let done = test
        .wait(&reconnected, &unknown, TaskState::Succeeded)
        .await?;
    let receipt = output(done.output)?;
    ensure!(
        string(&receipt, "bytesWritten")?.parse::<usize>()? == DATA.len()
            && string(&receipt, "sha256")? == digest,
        "离线回执字节或校验和错误"
    );
    let mut task_client = p::task_service_client::TaskServiceClient::new(reconnected.channel());
    let late = timeout(
        WAIT,
        task_client.cancel_task(auth(
            &reconnected,
            p::CancelTaskRequest {
                task_id: unknown.id.clone(),
            },
        )),
    )
    .await?;
    match &late {
        Ok(r) => test.private(r.get_ref())?,
        Err(e) => test.private(e)?,
    }
    expect_code(late, Code::FailedPrecondition, "已发布任务才收到取消")?;
    ensure!(
        state(&test.task(&reconnected, &unknown, true).await?)? == TaskState::Succeeded,
        "迟到取消改写了已成功任务"
    );
    existing(&candidate, DATA)?;

    // 未同意覆盖时，源站成功响应也不能使既有目标被截断。
    let conflict = test
        .submit(
            conn,
            OFFLINE,
            id(),
            json!({"path":old,"url":origin.url("http", "destination-exists")?}),
        )
        .await?;
    let mut wire = origin
        .accept("destination-exists", &test.access.token)
        .await?;
    send(
        &mut wire,
        b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n",
    )
    .await?;
    let conflict = test.wait(conn, &conflict, TaskState::Failed).await?;
    ensure!(
        conflict
            .error
            .as_deref()
            .is_some_and(|reason| reason.contains("目标已存在")),
        "未返回目标已存在的明确错误"
    );
    closed(&mut wire).await?;
    existing(&old, OLD.as_bytes())?;

    let truncated = test
        .submit(
            conn,
            OFFLINE,
            id(),
            json!({"path":old,"overwrite":true,"url":origin.url("http", "truncated")?}),
        )
        .await?;
    let mut wire = origin.accept("truncated", &test.access.token).await?;
    send(
        &mut wire,
        b"HTTP/1.1 200 OK\r\nContent-Length: 9999\r\nConnection: close\r\n\r\nshort\r\n",
    )
    .await?;
    wire.shutdown().await?;
    let failed = test.wait(conn, &truncated, TaskState::Failed).await?;
    ensure!(
        failed.output.is_none() && failed.error.is_some(),
        "截断任务被记成有输出或无错误的失败"
    );
    existing(&old, OLD.as_bytes())?;

    // 同一受控端口接真实 TLS 握手并主动拒绝；检查 URL 不出现在失败回执。
    let https = test
        .submit(
            conn,
            OFFLINE,
            id(),
            json!({"path":old,"overwrite":true,"url":origin.url("https", "reject-tls")?}),
        )
        .await?;
    let (mut tls, _) = timeout(WAIT, origin.listener.accept()).await??;
    ensure!(
        timeout(WAIT, tls.read_u8()).await?? == 0x16,
        "HTTPS 源站未收到 TLS 握手"
    );
    drop(tls);
    let rejected = test.wait(conn, &https, TaskState::Failed).await?;
    ensure!(rejected.error.is_some(), "TLS 失败缺少可诊断错误");
    existing(&old, OLD.as_bytes())?;

    let baseline = names(root)?;
    ensure!(
        baseline
            == unchanged
                .union(&BTreeSet::from(["fresh.txt".into()]))
                .cloned()
                .collect(),
        "离线失败残留额外文件"
    );
    for writing in [false, true] {
        let route = if writing {
            "cancel-body"
        } else {
            "cancel-headers"
        };
        let path = if writing {
            old.clone()
        } else {
            root.join("not-published.txt")
        };
        let task = test
            .submit(
                conn,
                OFFLINE,
                id(),
                json!({"path":path,"overwrite":writing,"url":origin.url("http", route)?}),
            )
            .await?;
        let mut blocked = origin.accept(route, &test.access.token).await?;
        if writing {
            let start = Instant::now();
            send(
                &mut blocked,
                b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n",
            )
            .await?;
            // 跨过源插件进度节流窗口，再送出一块完整数据；不结束响应。
            progress(test, conn, &task, 0, Some(1_048_576)).await?;
            sleep(Duration::from_millis(600).saturating_sub(start.elapsed())).await;
            send(&mut blocked, &vec![b'x'; 64 * 1024]).await?;
            progress(test, conn, &task, 1, Some(1_048_576)).await?;
            existing(&old, OLD.as_bytes())?;
        } else {
            let current = test.task(conn, &task, false).await?;
            ensure!(
                state(&current)? == TaskState::Running && current.progress.is_none(),
                "等待响应头期间已经开始写入"
            );
        }
        let pending_path = root.join(format!("queued-{route}.txt"));
        let pending = test
            .submit(
                conn,
                OFFLINE,
                id(),
                json!({"path":pending_path,"url":origin.url("http", "never-started")?}),
            )
            .await?;
        let queued = test.task(conn, &pending, false).await?;
        ensure!(
            state(&queued)? == TaskState::Queued,
            "本插件执行槽占用时任务未保持排队"
        );
        ensure!(
            test.cancel(conn, &pending).await? == TaskState::Cancelled,
            "排队取消必须直接返回已取消，不能进入运行中协作取消"
        );
        test.wait(conn, &pending, TaskState::Cancelled).await?;

        let parallel_path = root.join(format!("parallel-{route}.txt"));
        let parallel = test
            .submit(
                conn,
                OFFLINE,
                id(),
                json!({"path":parallel_path,"url":origin.url("http", "parallel")?}),
            )
            .await?;
        ensure!(parallel.id != task.id, "不同任务复用了同一任务 ID");
        // 只卡住被取消的请求；允许旁路任务在取消前或之后才领取。
        let ((), ()) = tokio::try_join!(
            async {
                test.cancel(conn, &task).await?;
                closed(&mut blocked).await?;
                test.wait(conn, &task, TaskState::Cancelled).await?;
                test.cancel(conn, &task).await?;
                Ok::<_, anyhow::Error>(())
            },
            async {
                let mut wire = origin.accept("parallel", &test.access.token).await?;
                complete_body(&mut wire).await?;
                test.wait(conn, &parallel, TaskState::Succeeded).await?;
                Ok::<_, anyhow::Error>(())
            }
        )?;
        existing(&parallel_path, DATA)?;
        fs::remove_file(parallel_path)?;
        ensure!(
            names(root)? == baseline && !root.join("not-published.txt").exists(),
            "取消后仍有发布或暂存残留"
        );
        existing(&old, OLD.as_bytes())?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "需要已配置的同机隔离 HTTP(S) 节点；见文件头"]
async fn isolated_file_transfer_capability() -> Result<()> {
    let test = Test::settings()?;
    let conn = test.connect().await?;
    let mut node = p::node_service_client::NodeServiceClient::new(conn.channel());
    let capabilities = reply(
        timeout(WAIT, node.list_capabilities(auth(&conn, ()))).await?,
        "节点能力",
    )?;
    let providers: Vec<_> = capabilities
        .plugins
        .iter()
        .filter(|plugin| {
            plugin
                .streaming_methods
                .iter()
                .any(|method| method == "/gsm.agent.v1.FileTransferService")
        })
        .map(|plugin| plugin.plugin_id.as_str())
        .collect();
    ensure!(providers == [PLUGIN], "未公布唯一文件传输提供方");

    let directory = tempfile::tempdir_in(&test.root)?;
    let source = directory.path().join("example.bin");
    fs::write(&source, DATA)?;
    let input = test.rpc_args(json!({"path": source}))?;
    let mut client =
        p::file_transfer_service_client::FileTransferServiceClient::new(conn.channel());
    let ticket = reply(
        timeout(
            WAIT,
            client.create_transfer(auth(
                &conn,
                p::CreateTransferRequest {
                    request_id: format!("transfer-{}", Uuid::new_v4().simple()),
                    direction: p::TransferDirection::Download as i32,
                    path: string(&input, "path")?.to_owned(),
                    ..Default::default()
                },
            )),
        )
        .await?,
        "创建下载票据",
    )?;
    let prefix = format!(
        "{}/gsm/file-transfer/{}/",
        test.access.endpoint.trim_end_matches('/'),
        ticket.transfer_id
    );
    ensure!(
        ticket.https_url.starts_with(&prefix),
        "票据未使用实际管理端点的协议与地址"
    );
    directory.close()?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "需要已配置的同机隔离 HTTP(S) 节点；见文件头"]
async fn isolated_file_release() -> Result<()> {
    let test = Test::settings()?;
    let conn = test.connect().await?;
    test.inventory(&conn).await?;
    let directory = tempfile::Builder::new()
        .prefix("gsm-file-release-")
        .tempdir_in(&test.root)?;
    let root = directory.path();
    crud(&test, &conn, root)
        .await
        .context("文件管理与 UTF-8 验收")?;
    archives(&test, &conn, root).await.context("归档验收")?;
    offline(&test, &conn, root).await.context("离线下载验收")?;
    directory.close().context("验收临时目录清理失败")?;
    println!("文件管理、归档及所选联网场景的隔离节点断言通过");
    Ok(())
}
