#[cfg(any(windows, target_os = "linux"))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("worker") | None => gsm_plugin_minecraft_deployment::run().await,
        _ => anyhow::bail!("未知 Minecraft 部署插件运行模式"),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    eprintln!("Minecraft 部署插件只支持 Windows 或 Linux 节点");
    std::process::exit(1);
}
