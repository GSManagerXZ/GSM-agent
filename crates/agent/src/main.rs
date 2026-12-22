mod admin;
#[cfg(target_os = "linux")]
mod container;
mod lifecycle;
mod node;
mod package_maintenance;
mod plugin_management;
mod plugin_release;
mod privacy;
mod setup_payload;
mod store;
mod tasks;
mod worker;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use gsm_node_api::{AccessInfo, ConfiguredTls, Connection, DESCRIPTOR_SET, Identity, proto};
use gsm_runtime_log::{DEFAULT_RETENTION, Level, Log};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tokio::sync::oneshot;
use tonic::Request;
use uuid::Uuid;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(version, about = "GSManager R1 Agent")]
struct Cli {
    #[arg(long, global = true)]
    state: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 运行 Linux 容器节点，负责独立执行器与整容器停机。
    #[cfg(target_os = "linux")]
    Container(container::Options),
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    ContainerProbe {
        #[arg(long)]
        initialize: bool,
    },
    Serve {
        #[arg(long, default_value = "127.0.0.1:4941")]
        listen: SocketAddr,
        #[arg(long)]
        advertise: Option<String>,
        #[arg(long, requires = "tls_key")]
        tls_cert: Option<PathBuf>,
        #[arg(long, requires = "tls_cert")]
        tls_key: Option<PathBuf>,
        #[arg(long, requires = "tls_cert")]
        tls_pin: bool,
        /// 启用管理 gRPC 明文（仅可信内网或加密隧道；默认 HTTPS）。
        #[arg(long, conflicts_with_all = ["tls_cert", "tls_key", "tls_pin"])]
        plaintext: bool,
        #[arg(long)]
        log_dir: Option<PathBuf>,
        #[arg(long, default_value = "info")]
        log_level: Level,
        #[arg(long, default_value_t = DEFAULT_RETENTION)]
        log_retention_days: u32,
        /// 节点可发现的本地离线包目录，默认是状态目录下的 plugin-packages。
        #[arg(long)]
        plugin_package_dir: Option<PathBuf>,
    },
    Health,
    ReleaseInfo,
    #[command(hide = true)]
    PackageUpdatePreflight,
    #[command(hide = true)]
    SetupPayloadTransaction,
    ConnectionInfo,
    RotateToken,
    ResignTls,
    Stop {
        #[arg(long)]
        boot_id: Option<String>,
    },
    Plugin {
        #[command(subcommand)]
        command: Plugin,
    },
    Invoke {
        #[arg(long)]
        plugin_id: String,
        #[arg(long)]
        action: String,
        #[arg(long, default_value = "{}")]
        input: String,
        #[arg(long)]
        request_id: Option<String>,
    },
    Descriptor {
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum Plugin {
    Status,
    Apply {
        #[command(flatten)]
        archive: PluginArchiveArgs,
    },
    Preflight {
        #[command(flatten)]
        archive: PluginArchiveArgs,
        #[arg(long)]
        snapshot: Option<PathBuf>,
    },
    Enable {
        #[arg(long)]
        id: String,
    },
    Disable {
        #[arg(long)]
        id: String,
    },
    ForceStop {
        #[arg(long)]
        id: String,
        #[arg(long)]
        generation: u64,
        #[arg(long)]
        boot_id: String,
    },
    Reload {
        #[arg(long)]
        id: String,
    },
    Uninstall {
        #[arg(long)]
        id: String,
    },
    #[command(hide = true)]
    RemovalPreflight,
    #[command(hide = true)]
    StopOwners {
        #[arg(long)]
        check: bool,
        #[arg(long = "id", required = true)]
        ids: Vec<String>,
    },
    Rollback {
        #[arg(long)]
        id: String,
    },
    Snapshot {
        path: PathBuf,
        #[arg(long, hide = true)]
        verify_id: Option<String>,
    },
    Restore {
        path: PathBuf,
    },
}

#[derive(clap::Args)]
struct PluginArchiveArgs {
    #[arg(long, requires_all = ["archive_sha256", "component"])]
    archive: Option<PathBuf>,
    #[arg(long, requires = "archive")]
    archive_sha256: Option<String>,
    #[arg(long, requires = "archive")]
    component: Vec<String>,
    #[arg(long, hide = true, requires = "archive")]
    unsigned_policy_generation: Option<String>,
}

impl PluginArchiveArgs {
    fn selection(self) -> Result<Option<plugin_release::ArchiveSelection>> {
        self.archive
            .map(|archive| {
                Ok(plugin_release::ArchiveSelection {
                    archive: std::path::absolute(archive)?,
                    archive_sha256: self.archive_sha256.context("缺少原归档 SHA-256")?,
                    component_ids: self.component,
                    unsigned_policy_generation: self.unsigned_policy_generation,
                })
            })
            .transpose()
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("\u{64cd}\u{4f5c}\u{5931}\u{8d25}: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    if let Command::Descriptor { output } = cli.command {
        std::fs::write(output, DESCRIPTOR_SET)?;
        return Ok(());
    }
    let standard_protocol = gsm_release_package::policy::STANDARD_DEPLOYMENT_PROTOCOL;
    if matches!(cli.command, Command::ReleaseInfo) {
        return print_json(
            json!({"version":VERSION,"standardDeploymentProtocol":standard_protocol}),
        );
    }
    if matches!(cli.command, Command::PackageUpdatePreflight) {
        let key = gsm_release_package::build_public_key()?;
        return print_json(
            json!({"handoffVersion":1,"pluginSigningProtocol":1,"pluginSigningKeyId":gsm_release_package::release_key_id(&key),"standardDeploymentProtocol":standard_protocol}),
        );
    }
    #[cfg(target_os = "linux")]
    match cli.command {
        Command::Container(options) => {
            return container::run(cli.state.context("容器入口必须指定 --state")?, options).await;
        }
        Command::ContainerProbe { initialize } => {
            return container::probe(cli.state.as_deref(), initialize);
        }
        _ => (),
    }
    let state_path = cli.state.map(Ok).unwrap_or_else(default_state)?;
    match &cli.command {
        Command::RotateToken | Command::ResignTls => {
            let state_path = privacy::open_existing(&state_path)?;
            let _lease = admin::OfflineLease::acquire(&state_path)?
                .context("Agent 仍在运行或进程状态无法确认；未修改节点身份")?;
            match &cli.command {
                Command::RotateToken => {
                    Identity::rotate_token(&state_path)?;
                    println!("Agent 连接令牌已轮换。请从安装管理入口查看新的接入信息。");
                }
                Command::ResignTls => {
                    Identity::resign_self_signed(&state_path)?;
                    println!("Agent 本机自签 TLS 证书已重新签发。请查看新指纹并更新客户端信任。");
                }
                _ => unreachable!(),
            }
            return Ok(());
        }
        _ => (),
    }
    if let Command::Plugin {
        command: Plugin::Preflight { archive, snapshot },
    } = cli.command
    {
        let store = store::Store::new(&state_path);
        let snapshot = match snapshot {
            Some(path) => store::read_json(&path)?,
            None => store.load()?,
        };
        let staged = archive
            .selection()?
            .map(|selection| selection.stage(&state_path))
            .transpose()?;
        let sources: Vec<_> = staged
            .as_ref()
            .map_or_else(Vec::new, |item| item.sources().into_keys().collect());
        lifecycle::preflight(&store, snapshot, &sources)?;
        return print_json(json!({"compatible":true}));
    }
    let state = privacy::open(&state_path)?;
    match cli.command {
        Command::Serve {
            listen,
            advertise,
            tls_cert,
            tls_key,
            tls_pin,
            plaintext,
            log_dir,
            log_level,
            log_retention_days,
            plugin_package_dir,
        } => {
            let security = if plaintext {
                ListenSecurity::Plaintext
            } else {
                ListenSecurity::Tls(tls_cert.zip(tls_key).map(|(cert_path, key_path)| {
                    ConfiguredTls {
                        cert_path,
                        key_path,
                        publish_fingerprint: tls_pin,
                    }
                }))
            };
            let log_dir = log_dir.unwrap_or_else(|| state.join("logs"));
            serve(
                &state,
                listen,
                advertise,
                security,
                LogOptions {
                    directory: log_dir,
                    level: log_level,
                    retention: log_retention_days,
                },
                plugin_package_dir,
            )
            .await
        }
        Command::ConnectionInfo => print_json(AccessInfo::from_state(&state)?),
        #[cfg(target_os = "linux")]
        Command::Container(_) | Command::ContainerProbe { .. } => unreachable!(),
        Command::Health => health(&state).await,
        Command::Stop { boot_id } => {
            let active = online(&state)?;
            ensure!(
                boot_id.is_none_or(|expected| expected == active.boot_id),
                "Agent boot ID changed; refusing to stop a different session"
            );
            admin::send::<()>(&state, &active, admin::Request::Stop).await
        }
        Command::Plugin { command } => plugin(&state, command).await,
        Command::SetupPayloadTransaction => print_json(setup_payload::run(&state).await?),
        Command::Invoke {
            plugin_id,
            action,
            input,
            request_id,
        } => invoke(&state, plugin_id, action, input, request_id).await,
        Command::Descriptor { .. }
        | Command::ReleaseInfo
        | Command::PackageUpdatePreflight
        | Command::RotateToken
        | Command::ResignTls => unreachable!(),
    }
}

fn default_state() -> Result<PathBuf> {
    #[cfg(windows)]
    let root = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let root = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")));
    Ok(root
        .context("cannot locate default state directory; specify --state")?
        .join("GSM-agent"))
}

enum ListenSecurity {
    Plaintext,
    Tls(Option<ConfiguredTls>),
}

struct LogOptions {
    directory: PathBuf,
    level: Level,
    retention: u32,
}

async fn serve(
    state: &Path,
    listen: SocketAddr,
    advertise: Option<String>,
    security: ListenSecurity,
    logging: LogOptions,
    plugin_package_dir: Option<PathBuf>,
) -> Result<()> {
    #[cfg(windows)]
    protect_standard_handles()?;
    let _lease = admin::take_lease(state)?.context("this state directory is already in use")?;
    admin::forget_active(state)?;
    let log = Log::open(
        &logging.directory,
        "agent",
        logging.level,
        logging.retention,
    )?;
    let catalog = match plugin_package_dir {
        Some(path) => std::path::absolute(path)?,
        None => {
            let path = state.join("plugin-packages");
            match std::fs::create_dir(&path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(error) => log.warn(format!("无法创建默认插件包目录：{error}")),
            }
            path
        }
    };
    let listener = tokio::net::TcpListener::from_std(
        gsm_node_api::bind_tcp_listener(listen)
            .with_context(|| format!("bind Agent at {listen}"))?,
    )?;
    let addr = listener.local_addr()?;
    let plaintext = matches!(security, ListenSecurity::Plaintext);
    let scheme = if plaintext { "http" } else { "https" };
    let bound = format!("{scheme}://{addr}");
    let local = if addr.ip().is_unspecified() {
        let host = if addr.is_ipv6() { "[::1]" } else { "127.0.0.1" };
        format!("{scheme}://{host}:{}", addr.port())
    } else {
        bound.clone()
    };
    let endpoint = advertise.unwrap_or_else(|| local.clone());
    let (identity, can_probe_direct) = match security {
        ListenSecurity::Plaintext => (Identity::load_or_create_plaintext(state)?, true),
        ListenSecurity::Tls(tls) => {
            let can_pin = tls.as_ref().is_none_or(|value| value.publish_fingerprint);
            (Identity::load_or_create(state, tls)?, can_pin)
        }
    };
    let local_endpoint = (can_probe_direct && endpoint != local).then_some(local);
    log.set_redactor(identity.log_redactor())?;
    #[cfg(target_os = "linux")]
    let bootstrap = container::Bootstrap::receive(identity.node_id())?;
    let boot_id = Uuid::new_v4().to_string();
    #[cfg(target_os = "linux")]
    let boot_id = bootstrap
        .as_ref()
        .map_or(boot_id, |boot| boot.boot_id.clone());
    log.info(format!(
        "starting Agent version={VERSION} boot_id={boot_id}"
    ));
    let info = proto::NodeInfo {
        node_id: identity.node_id().into(),
        boot_id: boot_id.clone(),
        agent_version: VERSION.into(),
        api_major: 1,
        api_minor: 8,
    };
    let build = store::sha256_file(&std::env::current_exe()?)?;
    #[cfg(target_os = "linux")]
    let runtime = match &bootstrap {
        Some(boot) => boot
            .open(state, boot_id.clone(), log.clone())
            .await
            .context("容器启动批次未通过，节点未就绪；请保留原卷并使用上一个兼容镜像恢复")?,
        None => lifecycle::Runtime::open_with_boot_id(state, boot_id.clone(), log.clone()).await?,
    };
    #[cfg(not(target_os = "linux"))]
    let runtime =
        lifecycle::Runtime::open_with_boot_id(state, boot_id.clone(), log.clone()).await?;
    identity.publish_access(state, &endpoint)?;
    let control_dir = admin::publish(state, boot_id.clone(), build.clone(), local_endpoint)?;
    let packages = match package_maintenance::Packages::open(
        state,
        runtime.clone(),
        endpoint.clone(),
        identity.node_id().to_owned(),
        boot_id.clone(),
        build,
    ) {
        Ok(packages) => Some(packages),
        Err(error) => {
            log.warn(format!("无法初始化包维护，其他节点功能不受影响：{error:#}"));
            None
        }
    };
    let dispatcher = tasks::Dispatcher::start(runtime.clone(), packages.clone());
    let package_recovery = packages.clone();
    let (shutdown, stop) = oneshot::channel();
    let api = gsm_node_api::serve(
        listener,
        identity,
        node::AgentApi {
            info,
            runtime: runtime.clone(),
            file_endpoint: endpoint,
            packages,
            management: plugin_management::PluginAdmin::new(
                runtime.clone(),
                catalog,
                boot_id.clone(),
            ),
        },
        async {
            let _ = stop.await;
        },
    );
    tokio::pin!(api);
    let control = admin::serve(control_dir.path().to_owned(), runtime.clone(), log.clone());
    tokio::pin!(control);
    let maintenance_log = log.clone();
    let maintenance = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(20));
        loop {
            interval.tick().await;
            if let Err(error) = maintenance_log.maintain() {
                maintenance_log.warn(format!("could not clean old logs: {error}"));
            }
        }
    });
    let updates = package_recovery.map(|packages| {
        let log = log.clone();
        tokio::spawn(async move {
            if let Err(error) = packages.recover_executor() {
                log.warn(format!("无法恢复包更新执行器：{error:#}"));
            }
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            let mut reported = false;
            loop {
                interval.tick().await;
                match packages.reconcile().await {
                    Ok(()) => reported = false,
                    Err(error) if !reported => {
                        log.warn(format!("无法对账 Agent 更新回执：{error:#}"));
                        reported = true;
                    }
                    Err(_) => (),
                }
            }
        })
    });
    if plaintext {
        log.warn("管理 gRPC 已启用明文：令牌和数据未加密，无法验证节点身份。仅建议用于可信内网或加密隧道。");
    }
    log.info(format!("gRPC listening at {bound} boot_id={boot_id}"));
    #[cfg(target_os = "linux")]
    if bootstrap.is_some() {
        container::notify(b'R')?;
    }
    let (api_done, initial_result) = tokio::select! {
        result = &mut api => (true, result.map_err(anyhow::Error::from)),
        result = &mut control => (false, match result {
            Ok(acknowledgement) => { acknowledgement.delivered().await; Ok(()) },
            Err(error) => Err(error.context("local control service stopped")),
        }),
        result = interrupt() => (false, result),
    };
    log.info(format!("stopping Agent boot_id={boot_id}"));
    maintenance.abort();
    if let Some(updates) = updates {
        updates.abort();
        let _ = updates.await;
    }
    dispatcher.stop_claiming();
    let _ = shutdown.send(());
    let worker_stop = runtime.shutdown();
    let api_stop = async {
        if !api_done {
            tokio::time::timeout(Duration::from_secs(18), &mut api)
                .await
                .context("gRPC shutdown exceeded time budget")??;
        }
        Ok::<_, anyhow::Error>(())
    };
    let (workers, grpc, dispatch) = tokio::join!(worker_stop, api_stop, dispatcher.join());
    let db = runtime
        .task_store()
        .clone()
        .close()
        .await
        .map_err(|error| anyhow::anyhow!("关闭任务数据库失败：{}", error.message));
    drop(control_dir);
    let forget = admin::forget_active(state);
    initial_result
        .and(workers)
        .and(grpc)
        .and(dispatch)
        .and(db)
        .and(forget.map_err(Into::into))?;
    log.info(format!("Agent stopped boot_id={boot_id}"));
    Ok(())
}

#[cfg(windows)]
fn protect_standard_handles() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    // 安装器用标准输入持有启动保护；只取消继承，不释放本进程持有的保护。
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let handle = unsafe { GetStdHandle(id) };
        if !handle.is_null()
            && handle != INVALID_HANDLE_VALUE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(std::io::Error::last_os_error()).context("无法清除后台标准句柄的继承标志");
        }
    }
    Ok(())
}

async fn interrupt() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => result?, _ = terminate.recv() => () }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn online(state: &Path) -> Result<admin::Active> {
    admin::read_active(state)
}

async fn local_connection(state: &Path, session: &admin::Active) -> Result<Connection> {
    let mut access = AccessInfo::from_state(state)?;
    if let Some(endpoint) = &session.probe_endpoint {
        access.endpoint.clone_from(endpoint);
    }
    Ok(Connection::connect(&access).await?)
}

async fn health(state: &Path) -> Result<()> {
    let active = online(state)?;
    let connection = local_connection(state, &active).await?;
    let mut client = proto::node_service_client::NodeServiceClient::new(connection.channel());
    let mut req = Request::new(());
    connection.authorize(&mut req);
    req.set_timeout(Duration::from_secs(5));
    let node = tokio::time::timeout(Duration::from_secs(5), client.get_node_info(req))
        .await
        .context("health RPC timed out")??
        .into_inner();
    ensure!(
        node.boot_id == active.boot_id,
        "gRPC answered for a different boot ID"
    );
    print_json(
        json!({"nodeId":node.node_id,"bootId":node.boot_id,"agentVersion":node.agent_version,"apiMajor":node.api_major,"apiMinor":node.api_minor,"buildId":active.build_id,"pid":active.pid}),
    )
}

async fn invoke(
    state: &Path,
    plugin_id: String,
    action: String,
    input: String,
    request_id: Option<String>,
) -> Result<()> {
    let input: Map<String, Value> =
        serde_json::from_str(&input).context("input must be a JSON object")?;
    let active = online(state)?;
    let connection = local_connection(state, &active).await?;
    let mut client = proto::plugin_service_client::PluginServiceClient::new(connection.channel());
    let request_id = request_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    let mut req = Request::new(proto::InvokeRequest {
        request_id,
        plugin_id,
        action,
        input: Some(node::to_struct(input)),
    });
    connection.authorize(&mut req);
    req.set_timeout(Duration::from_secs(20));
    let reply = tokio::time::timeout(Duration::from_secs(20), client.invoke(req))
        .await
        .context("Invoke timed out; result unknown, request was not retried")??
        .into_inner();
    let output = node::from_struct(reply.output.unwrap_or_default())
        .context("invalid Struct returned by Agent")?;
    print_json(
        json!({"requestId":reply.request_id,"pluginVersion":reply.plugin_version,"generation":reply.generation,"output":output}),
    )
}

async fn plugin(state: &Path, command: Plugin) -> Result<()> {
    use lifecycle::{Change, Status};
    use store::Snapshot;
    let store = store::Store::new(state);
    let owner = admin::node_busy(state)?;
    let change = match command {
        Plugin::Status => {
            let (status, boot_id) = match owner {
                admin::Owner::Online(active) => (
                    admin::send::<Status>(state, &active, admin::Request::Status).await?,
                    Some(active.boot_id),
                ),
                admin::Owner::Offline(_lease) => (lifecycle::offline_status(&store.load()?), None),
            };
            return print_json(json!({"plugins":status.plugins,"bootId":boot_id}));
        }
        Plugin::RemovalPreflight => {
            lifecycle::removal_preflight(&store).await?;
            return print_json(json!({"removable":true}));
        }
        Plugin::StopOwners { check, ids } => {
            ensure!(
                check || matches!(&owner, admin::Owner::Offline(_)),
                "须先停止 Agent，才能关停独立进程"
            );
            lifecycle::stop_owners(&store, &ids, check).await?;
            return print_json(json!({"checked":true,"stopped":!check}));
        }
        Plugin::Snapshot { path, verify_id } => {
            let snapshot: Snapshot = match owner {
                admin::Owner::Online(active) => {
                    admin::send(state, &active, admin::Request::Snapshot).await?
                }
                admin::Owner::Offline(_lease) => store.load()?,
            };
            if let Some(id) = verify_id {
                let item = snapshot.plugins.get(&id).context("待核对的插件未安装")?;
                ensure!(!item.uninstall_pending, "待核对的插件正在卸载");
                store.verify(&item.active)?;
                if let Some(previous) = &item.previous {
                    store.verify(previous)?;
                }
            }
            // 安装器可直接读取快照，不必让 root 打开节点账号可换名的暂存文件。
            return if path.as_os_str() == "-" {
                print_json(snapshot)
            } else {
                store::write_json(&path, &snapshot)
            };
        }
        Plugin::Apply { archive } => Change::ApplyArchive {
            selection: archive
                .selection()?
                .context("必须提供 --archive、--archive-sha256 及 --component，不能使用裸目录")?,
        },
        Plugin::Preflight { .. } => unreachable!(),
        Plugin::Enable { id } => Change::SetEnabled { id, enabled: true },
        Plugin::Disable { id } => Change::SetEnabled { id, enabled: false },
        Plugin::ForceStop {
            id,
            generation,
            boot_id,
        } => {
            let admin::Owner::Online(active) = &owner else {
                anyhow::bail!("Agent 未运行，没有可强制停止的 Worker");
            };
            ensure!(
                boot_id == active.boot_id,
                "Agent 已重启，请刷新插件状态；未强停任何 Worker"
            );
            Change::ForceStop { id, generation }
        }
        Plugin::Reload { id } => Change::Reload { id },
        Plugin::Rollback { id } => Change::Rollback { id },
        Plugin::Uninstall { id } => Change::Uninstall { id },
        Plugin::Restore { path } => Change::Restore {
            snapshot: store::read_json(&path)?,
        },
    };
    let status = match owner {
        admin::Owner::Online(active) => {
            admin::send::<Status>(state, &active, admin::Request::Change { change }).await?
        }
        admin::Owner::Offline(lease) => lifecycle::offline_change(&lease, change).await?,
    };
    print_json(status)
}

fn print_json(data: impl Serialize) -> Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &data)?;
    writeln!(out)?;
    Ok(())
}
