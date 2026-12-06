//! 最终包 R5 实测驱动：只连接明示的隔离环回节点，不控制宿主安装。
use anyhow::{Context, Result, bail, ensure};
use gsm_node_api::{AccessInfo, Connection, proto as p};
use prost_types::{ListValue, Struct, Value as Pv, value::Kind};
use serde_json::{Value, json};
use std::{
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout};
use tonic::{Request, Streaming};
use uuid::Uuid;

struct Site {
    access: AccessInfo,
    connection: Connection,
    node: p::NodeInfo,
}

impl Site {
    async fn open() -> Result<Self> {
        ensure!(
            env::var("GSM_R5_ISOLATED").as_deref() == Ok("yes"),
            "必须明确声明隔离测试节点"
        );
        let path = PathBuf::from(env::var_os("GSM_R5_ACCESS").context("缺少隔离节点接入文件")?);
        ensure!(path.is_absolute(), "请提供绝对接入文件路径");
        let access = AccessInfo::read(&path)?;
        let address: SocketAddr = access
            .endpoint
            .split_once("://")
            .and_then(|(_, a)| a.trim_end_matches('/').parse().ok())
            .context("必须是环回数字地址")?;
        ensure!(
            address.ip().is_loopback() && !matches!(address.port(), 0 | 4941),
            "禁止用默认端口或远程宿主运行验收"
        );
        let connection = Connection::connect(&access).await?;
        let node = info(&connection).await?;
        ensure!(
            node.node_id == env::var("GSM_R5_NODE")?,
            "节点不是本次验收明确选中的身份"
        );
        Ok(Self {
            access,
            connection,
            node,
        })
    }

    fn request<T>(&self, body: T) -> Request<T> {
        auth(&self.connection, body)
    }

    async fn invoke(&self, plugin: &str, action: &str, input: Value) -> Result<p::InvokeReply> {
        let mut client =
            p::plugin_service_client::PluginServiceClient::new(self.connection.channel());
        let response = client
            .invoke(self.request(p::InvokeRequest {
                request_id: Uuid::new_v4().to_string(),
                plugin_id: plugin.into(),
                action: action.into(),
                input: Some(as_struct(input)),
            }))
            .await?
            .into_inner();
        Ok(response)
    }

    async fn operation(&self, plugin: &str, action: &str, input: Value) -> Result<Value> {
        let response = self.invoke(plugin, action, input).await?;
        let output = if let Some(task) = response.task {
            task_succeeded(wait_task(&self.access, &task.task_id).await?)?.output
        } else {
            response.output
        };
        Ok(from_struct(output.context("缺少操作结果")?))
    }

    async fn watch(
        &self,
        plugin: &str,
        instance_id: &str,
        run_id: &str,
    ) -> Result<Streaming<p::ResourceReading>> {
        let mut client =
            p::resource_service_client::ResourceServiceClient::new(self.connection.channel());
        Ok(client
            .watch(self.request(p::ResourceWatchRequest {
                plugin_id: plugin.into(),
                run: Some(p::RunRef {
                    instance_id: instance_id.into(),
                    run_id: run_id.into(),
                }),
            }))
            .await?
            .into_inner())
    }
}

fn auth<T>(connection: &Connection, body: T) -> Request<T> {
    let mut request = Request::new(body);
    connection.authorize(&mut request);
    request
}

async fn info(connection: &Connection) -> Result<p::NodeInfo> {
    Ok(
        p::node_service_client::NodeServiceClient::new(connection.channel())
            .get_node_info(auth(connection, ()))
            .await?
            .into_inner(),
    )
}

async fn wait_task(access: &AccessInfo, id: &str) -> Result<p::TaskStatus> {
    let start = Instant::now();
    let mut connection = None;
    loop {
        ensure!(
            start.elapsed() < Duration::from_secs(90),
            "等待原任务终态超时：{id}"
        );
        if connection.is_none() {
            connection = Connection::connect(access).await.ok();
        }
        if let Some(peer) = &connection {
            let mut client = p::task_service_client::TaskServiceClient::new(peer.channel());
            match client
                .get_task(auth(
                    peer,
                    p::GetTaskRequest {
                        lookup: Some(p::get_task_request::Lookup::TaskId(id.into())),
                    },
                ))
                .await
            {
                Ok(response) => {
                    let task = response.into_inner();
                    if !matches!(task.state(), p::TaskState::Queued | p::TaskState::Running) {
                        return Ok(task);
                    }
                }
                Err(error)
                    if matches!(
                        error.code(),
                        tonic::Code::Unavailable | tonic::Code::Cancelled
                    ) =>
                {
                    connection = None
                }
                Err(error) => return Err(error.into()),
            }
        }
        sleep(Duration::from_millis(300)).await;
    }
}

fn task_succeeded(task: p::TaskStatus) -> Result<p::TaskStatus> {
    ensure!(
        task.state() == p::TaskState::Succeeded,
        "任务 {} {:?}：{:?}",
        task.task_id,
        task.state(),
        task.error
    );
    Ok(task)
}

fn as_struct(value: Value) -> Struct {
    Struct {
        fields: value
            .as_object()
            .expect("测试请求是对象")
            .iter()
            .map(|(k, v)| (k.clone(), pv(v.clone())))
            .collect(),
    }
}

fn pv(value: Value) -> Pv {
    Pv {
        kind: Some(match value {
            Value::Null => Kind::NullValue(0),
            Value::Bool(v) => Kind::BoolValue(v),
            Value::Number(v) => Kind::NumberValue(v.as_f64().unwrap()),
            Value::String(v) => Kind::StringValue(v),
            Value::Array(v) => Kind::ListValue(ListValue {
                values: v.into_iter().map(pv).collect(),
            }),
            value @ Value::Object(_) => Kind::StructValue(as_struct(value)),
        }),
    }
}

fn from_struct(value: Struct) -> Value {
    Value::Object(
        value
            .fields
            .into_iter()
            .map(|(k, v)| (k, from_pv(v)))
            .collect(),
    )
}

fn from_pv(value: Pv) -> Value {
    match value.kind.expect("测试回执有类型") {
        Kind::NullValue(_) => Value::Null,
        Kind::BoolValue(v) => v.into(),
        Kind::NumberValue(v) => v.into(),
        Kind::StringValue(v) => v.into(),
        Kind::ListValue(v) => Value::Array(v.values.into_iter().map(from_pv).collect()),
        Kind::StructValue(v) => from_struct(v),
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("回执缺少 {key}"))
}

#[tokio::test]
#[ignore = "隔离正式包已安装并配置所需 Engine 与 Runner 后手动运行"]
async fn real_resource_limit_and_watch() -> Result<()> {
    let site = Site::open().await?;
    let provider = env::var("GSM_R5_RESOURCE_PLUGIN")?;
    let mode = match provider.as_str() {
        "process.native" => "native",
        "process.docker" => "docker",
        _ => bail!("非资源测试插件"),
    };
    // 除主 Shell 外有一个持续占用 CPU 的子进程，另有定时 sleep。停止任务只针对本次新建实例。
    let body = "(while :; do :; done) & child=$!; trap 'kill \"$child\" 2>/dev/null; exit 0' TERM INT; while kill -0 \"$child\"; do echo GSM_R5_HEARTBEAT; sleep 1; done";
    let cpu_limit = env::var("GSM_R5_CPU_MILLICORES")
        .ok()
        .map(|value| value.parse::<u32>())
        .transpose()?
        .unwrap_or(500);
    ensure!(
        (250..=750).contains(&cpu_limit),
        "隔离资源负载仅使用不超过一个逻辑核的测试限额"
    );
    let limits = json!({"cpuMillicores":cpu_limit,"memoryBytes":"67108864","taskLimit":24});
    let image = env::var("GSM_R5_DOCKER_IMAGE").unwrap_or_else(|_| "busybox:1.37.0".into());
    let config = if mode == "docker" {
        json!({"mode":mode,"image":image,"args":["/bin/sh","-c",body],"limits":limits})
    } else if cfg!(windows) {
        let probe = PathBuf::from(
            env::var_os("GSM_R5_NATIVE_PROBE").context("需先编译 Windows 原生父子负载")?,
        );
        ensure!(
            probe.is_absolute() && probe.is_file(),
            "父子负载路径必须为隔离目录的绝对可执行文件路径"
        );
        json!({"mode":mode,"program":probe,"args":[],"limits":limits})
    } else {
        json!({"mode":mode,"program":"/bin/sh","args":["-c",body],"limits":limits})
    };
    let saved = site
        .operation(
            &provider,
            "instance.save",
            json!({"name":format!("R5-proof-{}", Uuid::new_v4()),"config":config}),
        )
        .await?;
    let instance = str_field(&saved, "instanceId")?;
    let mut run_to_stop = None;
    let result: Result<()> = async {
        let started = site.operation(&provider, "instance.start", json!({"instanceId":instance})).await?;
        let run = str_field(&started["run"], "runId")?.to_owned();
        run_to_stop = Some(run.clone());
        let mut watch = site.watch(&provider, instance, &run).await?;
        let mut observed_cpu = false;
        for _ in 0..5 {
            let sample = timeout(Duration::from_secs(12), watch.message()).await??.context("未收到真实采样")?;
            ensure!(sample.run.as_ref().is_some_and(|r| r.instance_id == instance && r.run_id == run), "采样运行代次不匹配");
            let caps = sample.limits.as_ref().context("未回传实际生效限额")?;
            ensure!(caps.cpu_millicores == Some(cpu_limit) && caps.memory_bytes == Some(67_108_864) && caps.task_limit == Some(24), "实际生效限额不符：{caps:?}");
            ensure!(sample.memory_bytes.is_some_and(|bytes| bytes > 0 && bytes < 67_108_864), "实际内存采样无效");
            if let Some(cpu) = sample.cpu_percent {
                ensure!(cpu < f64::from(cpu_limit) / 10.0 + 28.0, "实测 CPU 明显超过设置的配额：{cpu}");
                if cpu > 15.0 && sample.task_count.is_some_and(|count| count >= 2) {
                    println!("{provider}: cpu={cpu:.2}% memory={:?} count={:?} limits={caps:?} run={run}", sample.memory_bytes, sample.task_count);
                    observed_cpu = true;
                    break;
                }
            }
        }
        ensure!(observed_cpu, "未观测到真实父子进程的受限 CPU 负载");
        drop(watch);
        let current = site.operation(&provider, "instance.resources.get", json!({"instanceId":instance,"runId":run})).await?;
        ensure!(current["limits"]["memoryBytes"] == "67108864", "取消订阅后同一运行不可查询");
        let bad = site.watch(&provider, instance, &Uuid::new_v4().to_string()).await;
        match bad {
            Err(_) => (),
            Ok(mut stream) => ensure!(timeout(Duration::from_secs(10), stream.message()).await?.is_err(), "不同运行代次不应取得样本"),
        }
        if let Some(archive) = env::var_os("GSM_R5_CONTINUITY_ARCHIVE") {
            let expectation = env::var("GSM_R5_PACKAGE_EXPECT").unwrap_or_else(|_| "apply".into());
            package_case(&site, &PathBuf::from(archive), "gsm-agent", &expectation).await?;
            let resumed = Site::open().await?;
            let resumed_run = resumed.operation(&provider, "instance.get", json!({"instanceId":instance})).await?;
            for identity in ["runId", "containerId", "startedAt", "startedAtMs", "pid"] {
                ensure!(started["run"][identity] == resumed_run["run"][identity], "更新后原实例标识 {identity} 改变");
            }
            let mut stream = resumed.watch(&provider, instance, &run).await?;
            let sample = timeout(Duration::from_secs(12), stream.message()).await??.context("更新后未接回同一运行")?;
            ensure!(sample.task_count.is_some_and(|count| count >= 2) && sample.limits.as_ref().is_some_and(|lim| lim.cpu_millicores == Some(cpu_limit)), "更新后未接回原进程树和限额");
            println!("{provider}: 更新或回退后接回同一运行 {run}");
        }
        Ok(())
    }.await;
    let stop = match run_to_stop {
        Some(run) => site
            .operation(
                &provider,
                "instance.stop",
                json!({"instanceId":instance,"runId":run}),
            )
            .await
            .map(|_| ()),
        None => Ok(()),
    };
    let delete = site
        .operation(&provider, "instance.delete", json!({"instanceId":instance}))
        .await
        .map(|_| ());
    result.and(stop).and(delete)
}

fn check_ticket(url: &str, access: &AccessInfo, id: &str) -> Result<()> {
    let prefix = format!(
        "{}/gsm/package-upload/{id}/",
        access.endpoint.trim_end_matches('/')
    );
    let ticket = url
        .strip_prefix(&prefix)
        .context("票据不属于同一节点维护传输入口")?;
    ensure!(
        ticket.len() == 32 && ticket.bytes().all(|b| b.is_ascii_hexdigit()),
        "无效票据格式"
    );
    Ok(())
}

async fn prepare(site: &Site, path: &Path) -> Result<(String, String)> {
    let mut client =
        p::package_service_client::PackageServiceClient::new(site.connection.channel());
    let size = std::fs::metadata(path)?.len();
    let ticket = client
        .begin_upload(site.request(p::BeginPackageUploadRequest {
            request_id: Uuid::new_v4().to_string(),
            size,
            archive_sha256: None,
        }))
        .await?
        .into_inner();
    check_ticket(&ticket.https_url, &site.access, &ticket.transfer_id)?;
    let mut command = tokio::process::Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    command
        .args(["--silent", "--fail", "--max-time", "120", "--upload-file"])
        .arg(path);
    if ticket.https_url.starts_with("https://") {
        let ca = env::var_os("GSM_R5_TLS_CA").context("隔离 TLS 验收须提供可信测试 CA")?;
        command.arg("--cacert").arg(ca);
    }
    ensure!(
        command.arg(&ticket.https_url).status().await?.success(),
        "直接上传失败"
    );
    let upload = client
        .get_upload(site.request(p::TransferQuery {
            transfer_id: ticket.transfer_id.clone(),
        }))
        .await?
        .into_inner();
    ensure!(upload.transfer.is_some_and(|v| v.state() == p::TransferState::Complete && v.bytes_transferred == size), "上传未封存");
    let digest = upload.archive_sha256.context("上传无实际摘要")?;
    let submitted = client
        .prepare(site.request(p::PreparePackageRequest {
            request_id: Uuid::new_v4().to_string(),
            upload_id: ticket.transfer_id,
        }))
        .await?
        .into_inner();
    Ok((submitted.task_id, digest))
}

#[tokio::test]
#[ignore = "使用候选正式安装包在隔离节点手动验收"]
async fn real_package_maintenance() -> Result<()> {
    let site = Site::open().await?;
    let path = PathBuf::from(env::var_os("GSM_R5_ARCHIVE").context("缺少真实发行候选")?);
    let component = env::var("GSM_R5_COMPONENT")?;
    let expectation = env::var("GSM_R5_PACKAGE_EXPECT").unwrap_or_else(|_| "apply".into());
    package_case(&site, &path, &component, &expectation).await
}

async fn package_case(site: &Site, path: &Path, component: &str, expectation: &str) -> Result<()> {
    let mut client =
        p::package_service_client::PackageServiceClient::new(site.connection.channel());
    let policy = client.get_policy(site.request(())).await?.into_inner();
    ensure!(
        policy.accepts_unsigned_archives,
        "节点仍未支持免签名包"
    );
    let (preparation, archive_sha256) = prepare(site, path).await?;
    let prepared = wait_task(&site.access, &preparation).await?;
    if expectation == "reject" {
        ensure!(
            prepared.state() == p::TaskState::Failed
                && info(&site.connection).await?.boot_id == site.node.boot_id,
            "拒绝包改变了原节点，或预检没有失败"
        );
        println!("已拒绝无效或不兼容的包，原节点未重启：{:?}", prepared.error);
        return Ok(());
    }
    let preview = from_struct(task_succeeded(prepared)?.output.context("缺少真实预览")?);
    ensure!(
        preview["archiveSha256"] == archive_sha256
            && preview["components"].as_array().is_some_and(|v| v
                .iter()
                .any(|c| c["id"] == component && c["selectable"] == true)),
        "预览缺少所选组件：{preview}"
    );
    let apply = p::ApplyPackageRequest {
        request_id: Uuid::new_v4().to_string(),
        preparation_task_id: preparation,
        archive_sha256,
        component_ids: vec![component.into()],
    };
    let accepted = client
        .apply(site.request(apply.clone()))
        .await?
        .into_inner();
    let task = wait_task(&site.access, &accepted.task_id).await?;
    let peer = Connection::connect(&site.access).await?;
    let after = info(&peer).await?;
    ensure!(after.node_id == site.node.node_id, "更新后的节点身份改变");
    let changed = after.boot_id != site.node.boot_id;
    if expectation == "rollback" {
        ensure!(
            task.state() == p::TaskState::Failed
                && changed
                && task
                    .output
                    .clone()
                    .is_some_and(|output| from_struct(output)["rolledBack"] == true),
            "故障候选未确认回退：{:?}",
            task.error
        );
    } else {
        ensure!(
            task.state() == p::TaskState::Succeeded,
            "更新任务失败：{:?}",
            task.error
        );
        ensure!(
            changed == (component == "gsm-agent" && expectation != "no-op"),
            "更新后的启动标识不符合所选范围"
        );
        if expectation == "no-op" {
            ensure!(
                task.output
                    .clone()
                    .is_some_and(|output| from_struct(output)["agentRestarted"] == false),
                "相同构建不能报告已重启"
            );
        }
    }
    let replay = p::package_service_client::PackageServiceClient::new(peer.channel())
        .apply(auth(&peer, apply))
        .await?
        .into_inner();
    ensure!(
        task.task_id == replay.task_id && replay.state() == task.state(),
        "回执重试改变了原任务"
    );
    println!(
        "{component}: task={} agent_restart={}",
        task.task_id,
        after.boot_id != site.node.boot_id
    );
    Ok(())
}
