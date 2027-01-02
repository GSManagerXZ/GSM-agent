mod offline;
mod transfer;

use gsm_plugin_file_manager::{clone, instance, management, quota, run_decoder, saves};

use anyhow::Context;
use gsm_file_access::Access;
use gsm_plugin_sdk::{Hooks, StreamMethod, serve_with_streams};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};

const PLUGIN_ID: &str = "file.manager";

fn node_id(state: &std::path::Path) -> anyhow::Result<uuid::Uuid> {
    use std::io::Read;
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Node {
        node_id: uuid::Uuid,
    }
    // 只取节点 ID；注册记录与套接字身份仍由 file-access 独立验证。
    let file = std::fs::File::open(state.join("node-identity.json")).context("无法读取节点身份")?;
    let node: Node = serde_json::from_reader(std::io::BufReader::new(file.take(1 << 20)))
        .map_err(|_| anyhow::anyhow!("节点身份格式无效"))?;
    anyhow::ensure!(!node.node_id.is_nil(), "节点身份为空");
    Ok(node.node_id)
}

fn main() -> anyhow::Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let [mode, format, parent] = args.as_slice()
        && mode == "--decode-archive"
    {
        return run_decoder(format, parent.parse()?);
    }
    anyhow::ensure!(args.is_empty(), "未知文件插件参数");
    serve()
}

#[tokio::main]
async fn serve() -> anyhow::Result<()> {
    let state = std::env::var_os("GSM_NODE_STATE_DIRECTORY")
        .map(PathBuf::from)
        .context("缺少节点状态目录")?;
    let node = node_id(&state)?;
    #[cfg(target_os = "linux")]
    let access = Access::for_node(&node.to_string()).context("无法初始化文件访问")?;
    #[cfg(windows)]
    let access = Access::from_env().context("无法初始化文件访问")?;
    let offline = Arc::new(offline::Offline::new(
        access.clone(),
        state.join("file-manager").join("offline-inputs"),
    )?);
    let quota = quota::Quota::open(&state)?;
    let hooks = quota.hooks(Hooks::default());
    let manager = Arc::new(management::Manager::new(access, node).with_quota(quota.clone()));
    let transfers = Arc::new(transfer::Transfers::new(manager.clone()));
    let cleanup = manager.clone();
    let bridge_manager = Arc::clone(&manager);
    let transfer_control = Arc::clone(&transfers);
    let mut actions = management::actions();
    actions.extend(quota::actions());
    actions.push(management::action(
        "file.offline.submit",
        &[
            ("url", "string"),
            ("path", "string"),
            ("overwrite", "boolean"),
            ("sha256", "string"),
        ],
        &["url", "path"],
        json!({"taskId":{"type":"string"}}),
    ));
    actions.push(management::action(
        "file.offline.download",
        &[
            ("path", "string"),
            ("overwrite", "boolean"),
            ("generation", "string"),
            ("inputRef", "string"),
        ],
        &["path", "generation", "inputRef"],
        json!({}),
    ));
    let mut tasks = management::TASKS
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    tasks.push("file.offline.download".into());
    tasks.push(quota::TASK.into());
    let serving = serve_with_streams(
        PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        actions,
        tasks,
        vec![StreamMethod::FileTransfer],
        move |call, context| {
            let manager = Arc::clone(&manager);
            let offline = Arc::clone(&offline);
            let transfer_control = Arc::clone(&transfer_control);
            let quota = Arc::clone(&quota);
            async move {
                match call.action.as_str() {
                    action if action.starts_with("file.storageQuota.") => {
                        quota.handle(&manager, call, context).await
                    }
                    instance::REVOKE | instance::RENEW => {
                        transfer_control.control(&call.action, &call.input)
                    }
                    "file.offline.submit" => {
                        offline.submit(context, call.request_id, call.input).await
                    }
                    "file.offline.download" => {
                        offline.download(context, call.request_id, call.input).await
                    }
                    _ => manager.handle(call, context).await,
                }
            }
        },
        move |method, payload, peer| {
            let transfers = Arc::clone(&transfers);
            async move { transfers.handle(method, payload, peer).await }
        },
        hooks
            .with_bridge_imports(vec![gsm_plugin_sdk::BridgeCapability {
                operations: vec!["download".into()],
                ..gsm_network_sdk::import()
            }])
            .with_bridge_exports(
                vec![gsm_file_sdk::import()],
                move |operation, params, stream| {
                    let manager = Arc::clone(&bridge_manager);
                    async move {
                        gsm_plugin_file_manager::bridge::serve(&manager, &operation, params, stream)
                            .await
                    }
                },
            )
            // 存档任务与离线下载、目录克隆一样协商协作取消：运行中的备份、
            // 导入、切换或克隆才能被 Panel 的 CancelTask 停止，而不是直接被拒绝。
            .with_cooperative_task_cancellation([
                quota::TASK,
                "file.offline.download",
                saves::TASK,
                clone::TASK,
                clone::remote::EXPORT,
                clone::remote::IMPORT,
            ]),
    );
    tokio::pin!(serving);
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
    loop {
        tokio::select! {
            result = &mut serving => return result,
            _ = tick.tick() => cleanup.remote.expire(),
        }
    }
}
