mod imports;
mod nodes;
#[cfg(test)]
mod package_browser_tests;
mod package_ticket;
#[cfg(windows)]
mod private_windows;
mod resources;
mod rpc;
mod session;
mod terminal;
mod web;

use std::{
    io::{self, IsTerminal, Write},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::ExitCode,
};

use clap::Parser;
use gsm_node_api::AccessInfo;
use gsm_runtime_log::{Level, Log};
use imports::{DEFAULT_DIR, Imports};
use nodes::Nodes;
use session::Source;

#[derive(Parser)]
#[command(version, about = "GSM 节点临时调试客户端")]
struct Args {
    #[arg(long, conflicts_with = "connection_info")]
    state: Option<PathBuf>,
    #[arg(long)]
    connection_info: Option<PathBuf>,
    /// 从交互终端私下输入启动节点（令牌隐藏且不保存）
    #[arg(long, conflicts_with_all = ["state", "connection_info"])]
    enter_node: bool,
    /// 客户端本机的专用接入信息导入目录
    #[arg(long)]
    import_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 0)]
    listen_port: u16,
    #[arg(long)]
    log_dir: Option<PathBuf>,
    #[arg(long, default_value = "info")]
    log_level: String,
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
    log_retention_days: u32,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("启动客户端失败：{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), String> {
    let source = match (&args.state, &args.connection_info) {
        (Some(path), _) => Some(Source::State(path.clone())),
        (_, Some(path)) => Some(Source::File(path.clone())),
        _ if args.enter_node && !io::stdin().is_terminal() => {
            return Err("--enter-node 需要交互终端；也可安全导出后在网页选择接入文件".to_owned());
        }
        _ if args.enter_node => Some(Source::Entered(prompt_access()?)),
        _ => None,
    };
    let client_home = client_home();
    let import_dir = args.import_dir.unwrap_or_else(|| {
        args.state
            .as_deref()
            .or_else(|| {
                args.connection_info
                    .as_deref()
                    .and_then(std::path::Path::parent)
            })
            .map(|path| path.join(DEFAULT_DIR))
            .unwrap_or_else(|| client_home.join(DEFAULT_DIR))
    });
    let imports =
        Imports::new(import_dir).map_err(|_| "无法解析客户端的导入目录；可用 --import-dir 指定")?;
    let min = args
        .log_level
        .parse::<Level>()
        .map_err(|_| "日志级别应为 TRACE、DEBUG、INFO、WARN 或 ERROR")?;
    let log_dir = args.log_dir.unwrap_or_else(|| {
        args.state.map(|path| path.join("logs")).unwrap_or_else(|| {
            if args.connection_info.is_some() {
                PathBuf::from("logs")
            } else {
                client_home.join("logs")
            }
        })
    });
    let log = Log::open(log_dir, "dev-client", min, args.log_retention_days)
        .map_err(|error| format!("打开日志目录失败（{error}）"))?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, args.listen_port))
        .await
        .map_err(|error| format!("无法监听本地界面（{error}）"))?;
    let local = listener.local_addr().map_err(|_| "无法确认本地监听端口")?;
    let host = format!("127.0.0.1:{}", local.port());
    let nodes = Nodes::open(source, imports, log.clone()).await?;
    let maintenance = tokio::spawn({
        let log = log.clone();
        async move {
            let mut timer = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                timer.tick().await;
                if log.maintain().is_err() {
                    log.warn("日志归档维护失败");
                }
            }
        }
    });
    log.info(format!("本地界面已监听 http://{host}/"));
    println!("http://{host}/");
    let (stop_resources, resource_shutdown) = tokio::sync::watch::channel(false);
    let outcome = axum::serve(
        listener,
        web::router(nodes, host)
            .layer(axum::Extension(resources::Shutdown(resource_shutdown)))
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown().await;
        let _ = stop_resources.send(true);
    })
    .await;
    maintenance.abort();
    log.info("客户端已退出");
    outcome.map_err(|error| format!("本地界面已停止（{error}）"))
}

fn client_home() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")));
    base.unwrap_or_else(|| PathBuf::from("."))
        .join("gsm-dev-client")
}

fn read_line(prompt: &str) -> Result<String, String> {
    print!("{prompt}");
    io::stdout().flush().map_err(|_| "无法显示终端提示")?;
    let mut value = String::new();
    if io::stdin()
        .read_line(&mut value)
        .map_err(|_| "无法读取终端输入")?
        == 0
    {
        return Err("接入信息输入已结束".to_owned());
    }
    Ok(value.trim().to_owned())
}

fn prompt_access() -> Result<AccessInfo, String> {
    let endpoint = read_line("节点接入地址（默认 https://）：")?;
    let fingerprint = if endpoint
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        eprintln!("明文连接不会加密令牌或数据，也无法验证节点身份。仅建议用于可信内网或加密隧道。");
        None
    } else {
        let text = read_line("自签证书 SHA-256 指纹（使用系统信任证书留空）：")?;
        (!text.is_empty()).then_some(text)
    };
    let token = rpassword::prompt_password("节点令牌（隐藏输入）：")
        .map_err(|_| "无法安全读取节点令牌；可改用 --connection-info")?;
    Ok(AccessInfo {
        endpoint,
        fingerprint,
        token,
    })
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut signal) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = signal.recv() => {} }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
