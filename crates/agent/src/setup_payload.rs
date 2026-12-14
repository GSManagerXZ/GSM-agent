use crate::{
    admin::OfflineLease,
    lifecycle::{self, Change, Status},
    plugin_release::StagedPlugins,
    store,
};
use anyhow::{Context, Result, ensure};
use gsm_release_package::{
    Package, build_public_key,
    policy::{self, OfflineSelection, SetupPayload},
};
use serde::Deserialize;
use std::{
    io::{self, Read},
    path::Path,
};

const RECORD_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Build {
    digest: String,
}

#[derive(Deserialize)]
struct Record {
    agent: Build,
    revision: u64,
}

#[derive(Deserialize)]
struct Transaction {
    applying: bool,
    old: Option<Record>,
    next: Record,
    plugin_change: bool,
    new_plugins: Vec<String>,
    offline_selection: Option<OfflineSelection>,
    guarded_switch_started: Option<bool>,
}

pub(crate) async fn run(state: &Path) -> Result<Status> {
    let operation = read_operation()?;
    let lease =
        OfflineLease::acquire(state)?.context("受管载荷事务必须在 Agent 停止后执行；未写入载荷")?;
    let root = policy::installation_root(state)?;
    let current = std::env::current_exe()?.canonicalize()?;
    ensure!(
        current
            == root
                .join("bin")
                .join(format!("gsm-agent{}", std::env::consts::EXE_SUFFIX))
                .canonicalize()?,
        "受管载荷事务仅允许由已登记位置的 Agent 执行"
    );
    let digest = store::sha256_file(&current)?;
    if let SetupPayload::Remove { id } = operation {
        let intent: Record = read(&root, policy::SETUP_REMOVAL)?;
        ensure!(
            intent.revision != 0 && intent.agent.digest == digest,
            "整体卸载登记与当前 Agent 构建不一致"
        );
        #[cfg(windows)]
        {
            let installed: Record = read(&root, "install.json")?;
            ensure!(
                intent.revision == installed.revision && installed.agent.digest == digest,
                "整体卸载登记与当前安装不一致"
            );
        }
        return lifecycle::setup_change(&lease, Change::Uninstall { id }).await;
    }
    let tx: Transaction = read(&root, "transaction.json")?;
    ensure!(
        tx.applying && tx.plugin_change && tx.guarded_switch_started == Some(true),
        "没有正在进行的受管插件切换事务"
    );
    let change = match operation {
        SetupPayload::Apply { archive } => {
            let selection = tx
                .offline_selection
                .context("原事务未登记所选离线归档和组件")?;
            ensure!(
                digest == tx.next.agent.digest,
                "载荷切换的 Agent 构建与事务不一致"
            );
            let (package, signature) = Package::open_classified_for(
                &archive,
                std::env::consts::OS,
                std::env::consts::ARCH,
                &build_public_key()?,
            )?;
            signature.require(false, false)?;
            ensure!(
                package.fingerprint() == selection.archive_sha256,
                "离线覆盖归档与已确认事务不一致"
            );
            ensure!(
                package
                    .manifest()
                    .components
                    .iter()
                    .any(|item| item.id == "gsm-agent"
                        && item.kind == "agent"
                        && item.files.first().is_some_and(|file| file.sha256 == digest)),
                "离线覆盖必须选中与实际运行构建一致的受信 Agent 本体"
            );
            let staged =
                StagedPlugins::new(&package, signature, &selection.plugin_ids, state, None)?;
            return lifecycle::setup_change(
                &lease,
                Change::ApplyAuthorized {
                    packages: staged.sources(),
                },
            )
            .await;
        }
        SetupPayload::Restore => {
            ensure!(
                tx.offline_selection.is_some()
                    && tx.old.is_some_and(|old| old.agent.digest == digest),
                "恢复目标不是此事务的原 Agent 构建"
            );
            Change::Restore {
                snapshot: read(&root, policy::SETUP_SNAPSHOT)?,
            }
        }
        SetupPayload::Cleanup { id } => {
            ensure!(
                tx.offline_selection.is_some() && tx.new_plugins.contains(&id),
                "不能清理未在原事务中登记的新插件"
            );
            let snapshot = store::Store::new(state).load()?;
            if let Some(old) = tx.old {
                ensure!(
                    old.agent.digest == digest && !snapshot.plugins.contains_key(&id),
                    "不能移除原安装的活动插件"
                );
            } else {
                ensure!(
                    tx.next.agent.digest == digest,
                    "清理目标不是此次未完成首装的 Agent"
                );
            }
            Change::Uninstall { id }
        }
        SetupPayload::Remove { .. } => unreachable!(),
    };
    lifecycle::setup_change(&lease, change).await
}

fn read<T: serde::de::DeserializeOwned>(root: &Path, name: &str) -> Result<T> {
    serde_json::from_slice(&policy::read_setup_file(root, name, RECORD_LIMIT)?)
        .context("无法核对受管安装事务记录")
}

fn read_operation() -> Result<SetupPayload> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // 安装器先以 root 建立本次私有 socketpair，再以节点账号启动子命令。
        let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                io::stdin().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut peer as *mut libc::ucred).cast(),
                &mut size,
            )
        };
        ensure!(
            result == 0
                && size as usize == std::mem::size_of_val(&peer)
                && peer.uid == 0
                && peer.pid > 0,
            "受管载荷命令只接受本机管理员安装器的私有通道"
        );
    }
    let mut data = Vec::new();
    io::stdin().take(16 * 1024 + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= 16 * 1024, "受管载荷命令超出大小限制");
    serde_json::from_slice(&data).context("缺少本次受管载荷命令")
}
