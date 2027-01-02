#[cfg(target_os = "linux")]
mod engine;
#[cfg(any(target_os = "linux", test))]
mod launch_events;
#[cfg(any(target_os = "linux",test))]
mod image;
#[cfg(target_os = "linux")]
mod events;
#[cfg(target_os = "linux")]
mod limits;
#[cfg(target_os = "linux")]
mod model;
#[cfg(target_os = "linux")]
mod owner;
#[cfg(target_os = "linux")]
mod reconcile;
#[cfg(target_os = "linux")]
mod resources;
#[cfg(target_os = "linux")]
mod steam_helper;
#[cfg(target_os = "linux")]
mod stop_control;
#[cfg(target_os = "linux")]
#[path = "../../storage_gate.rs"]
mod storage_gate;
#[cfg(target_os = "linux")]
mod store;
#[cfg(target_os = "linux")]
mod supervisor;
#[cfg(target_os = "linux")]
mod terminal;
#[cfg(all(target_os = "linux", test))]
mod tests;
#[cfg(target_os = "linux")]
mod worker;

#[cfg(target_os = "linux")]
const PLUGIN_ID: &str = "process.docker";

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    worker::main().await
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Docker 实例插件只支持 Linux");
    std::process::exit(1);
}
