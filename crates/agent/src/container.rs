//! Linux 容器启动边界。只有入口持有初始权限，节点、游戏和文件执行器分别降权。
mod supervisor;
mod update;
mod volumes;
use update::Pair;

use crate::{admin, lifecycle, privacy, store};
use anyhow::{Context, Result, ensure};
use gsm_node_api::Identity;
use gsm_release_package::{Package, build_public_key};
use gsm_runtime_log::Log;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read},
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

pub(crate) fn notify(stage: u8) -> Result<()> {
    use std::io::Write;
    let mut channel = io::stdout().lock();
    channel.write_all(&[stage])?;
    channel.flush().context("向容器入口确认启动阶段失败")
}

#[derive(clap::Args)]
pub(crate) struct Options {
    /// 镜像内不可变的构建标识文件，不使用镜像标签。
    #[arg(long)]
    image_id_file: PathBuf,
    /// 与入口和文件执行器同批的已签名 Linux 套件。
    #[arg(long)]
    archive: PathBuf,
    /// root 保护的文件组合整包 SHA-256 列表；省略时不授权网页组合更新。
    #[arg(long)]
    file_bundle_digests: Option<PathBuf>,
    #[arg(long)]
    agent_uid: u32,
    #[arg(long)]
    game_uid: u32,
    #[arg(long)]
    executor_uid: u32,
    #[arg(long)]
    data_gid: u32,
    #[arg(long)]
    listen: SocketAddr,
    #[arg(long)]
    advertise: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Bootstrap {
    pub(crate) image: String,
    pub(crate) archive: PathBuf,
    pub(crate) fingerprint: String,
    node: String,
    generation: String,
    pub(crate) boot_id: String,
    pub(crate) pair: Pair,
    pub(crate) previous: Option<String>,
}

impl Bootstrap {
    pub(crate) fn receive(node: &str) -> Result<Option<Self>> {
        if std::env::var("GSM_TERMINAL_ACTIVATION").as_deref() != Ok("container") {
            return Ok(None);
        }
        let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                0,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut peer as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        ensure!(
            rc == 0
                && len as usize == size_of::<libc::ucred>()
                && peer.uid == 0
                && peer.pid > 0
                && peer.pid == unsafe { libc::getppid() }
                && unsafe { libc::geteuid() } != 0,
            "容器启动参数只能来自管理入口的私有通道"
        );
        let mut size = [0; 4];
        io::stdin().read_exact(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        ensure!(size <= 16384, "容器启动参数过长");
        let mut bytes = vec![0; size];
        io::stdin().read_exact(&mut bytes)?;
        let boot: Self = serde_json::from_slice(&bytes)?;
        ensure!(boot.node == node, "节点身份在容器启动期间已改变");
        Ok(Some(boot))
    }

    pub(crate) async fn open(
        &self,
        state: &Path,
        boot_id: String,
        log: Log,
    ) -> Result<Arc<lifecycle::Runtime>> {
        let access = gsm_file_access::Access::for_node(&self.node)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match access.instance_capabilities() {
                Ok((generation, true, true)) if generation == self.generation => break,
                Ok(_) => anyhow::bail!("文件执行器实际代次或实例能力不匹配"),
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(e) => return Err(e).context("文件执行器未确认授权，节点未就绪"),
            }
        }
        lifecycle::image::open(state, boot_id, log, self).await
    }

    // 只有管理入口已核对执行器、写入持久提交点后才可对外提供服务。
    pub(crate) fn confirm(&self) -> Result<()> {
        ensure!(
            gsm_file_access::Access::for_node(&self.node)?.instance_capabilities()?
                == (self.generation.clone(), true, true),
            "提交时执行器授权代次或能力已改变，节点未就绪"
        );
        notify(b'C')?;
        let mut ack = [0];
        io::stdin()
            .read_exact(&mut ack)
            .context("容器入口未确认成组提交，保留原事务等待核对")?;
        ensure!(ack == [b'C'], "容器入口未确认本次提交，节点未就绪");
        Ok(())
    }
}

pub(crate) fn probe(state: Option<&Path>, initialize: bool) -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    ensure!(uid != 0, "禁止以 root 代替实际游戏或管理身份探测数据卷");
    volumes::writable(Path::new("/data")).with_context(|| format!("数据卷创建、替换或删除失败，实际 UID={uid} GID={}，请核对卷权限和用户命名空间映射后重试", unsafe { libc::getegid() }))?;
    if initialize {
        let state = privacy::open_existing(state.context("缺少节点目录")?)?;
        let _lease =
            admin::OfflineLease::acquire(&state)?.context("节点仍在运行，不能重复启动容器")?;
        let identity = Identity::load_or_create(&state, None)?;
        println!("{}", identity.node_id());
    }
    Ok(())
}

// 只检查本次镜像是否齐套，不限制额外插件和用户后装组件。
fn complete_batch(ids: &[&str]) -> Result<()> {
    #[derive(Deserialize)]
    struct Catalog {
        plugins: Vec<Item>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        id: String,
        #[serde(default)]
        supported_targets: Vec<gsm_plugin_manifest::Target>,
    }
    let catalog: Catalog =
        serde_json::from_str(include_str!("../../../plugins/build-manifest.json"))?;
    for item in catalog.plugins {
        // 示例插件不属于容器的默认载荷；镜像可选带上它们，但不能因未安装示例而拒绝完整宿主套件。
        if item.id.starts_with("demo.") {
            continue;
        }
        if item.supported_targets.is_empty()
            || item
                .supported_targets
                .iter()
                .any(|t| t.os == "linux" && t.arch == "x86_64")
        {
            ensure!(
                ids.contains(&item.id.as_str()),
                "镜像签名套件缺少本平台组件 {}，请更换完整套件后重试",
                item.id
            );
        }
    }
    Ok(())
}

#[test]
fn container_requires_complete_batch_but_allows_extra_plugins() {
    let mut ids = vec!["process.native", "file.manager", "terminal.pty"];
    assert!(complete_batch(&ids).is_err());
    ids.extend([
        "java.runtime",
        "steam.deployment",
        "network.egress",
        "node.monitor",
        "minecraft.deployment",
        "process.docker",
        "extra.plugin",
    ]);
    complete_batch(&ids).unwrap();
    // 示例插件即使未随镜像安装，也不影响非示例组件的完整性；额外携带时同样允许。
    ids.extend(["demo.echo", "demo.identity"]);
    complete_batch(&ids).unwrap();
}

pub(crate) async fn run(state: PathBuf, options: Options) -> Result<()> {
    ensure!(
        cfg!(target_arch = "x86_64") && unsafe { libc::geteuid() } == 0,
        "容器入口要求 Linux amd64 初始管理身份；不需要特权容器"
    );
    ensure!(
        unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) } == 0,
        "容器入口已继承 no_new_privs，内核无法保留独立 Runner 所需的双身份；未启动，请核对镜像运行环境"
    );
    let ids = [options.agent_uid, options.game_uid, options.executor_uid];
    ensure!(
        ids.iter()
            .chain([&options.data_gid])
            .all(|&id| id != 0 && id != u32::MAX)
            && ids[0] != ids[1]
            && ids[0] != ids[2]
            && ids[1] != ids[2],
        "管理、游戏、文件执行器 UID 必须互异且 UID/GID 均为非零有效值"
    );
    let exe = std::env::current_exe()?;
    let executor = exe.with_file_name("gsm-file-executor");
    for path in [&options.image_id_file, &options.archive, &exe, &executor] {
        volumes::protected(path, false)?;
    }
    for key in ["GSM_CONTAINER_JDK_ROOT", "GSM_CONTAINER_STEAMCMD_DIRECTORY"] {
        if let Some(dir) = std::env::var_os(key) {
            volumes::protected(Path::new(&dir), true)
                .with_context(|| format!("镜像工具目录 {key} 不受保护，请核对封装后重试"))?;
        }
    }
    ensure!(
        fs::metadata(&options.image_id_file)?.len() <= 256,
        "镜像构建标识文件过长"
    );
    let image = fs::read_to_string(&options.image_id_file)?
        .trim()
        .to_owned();
    ensure!(
        Uuid::parse_str(&image).is_ok_and(|id| !id.is_nil() && id.to_string() == image),
        "镜像构建标识必须为封装时生成的非空标准 UUID，不能使用标签或插件批次摘要"
    );
    let package =
        Package::open_verified_for(&options.archive, "linux", "x86_64", &[build_public_key()?])?;
    let components = &package.manifest().components;
    for (id, path) in [("gsm-agent", &exe), ("gsm-file-executor", &executor)] {
        let item = components
            .iter()
            .find(|c| c.id == id)
            .with_context(|| format!("签名套件缺少 {id}"))?;
        ensure!(
            store::sha256_file(path)? == item.files[0].sha256,
            "{id} 与镜像签名清单不符"
        );
    }
    complete_batch(
        &components
            .iter()
            .filter(|c| c.kind == "plugin")
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
    )?;
    let _lease = volumes::prepare(&state, &options)?;
    let mut node = String::new();
    for uid in [options.game_uid, options.executor_uid, options.agent_uid] {
        let mut cmd = supervisor::unprivileged(&exe, uid, uid, options.data_gid);
        cmd.arg("container-probe");
        if uid == options.agent_uid {
            cmd.arg("--state").arg(&state).arg("--initialize");
        }
        let result = cmd.stderr(std::process::Stdio::inherit()).output()?;
        ensure!(
            result.status.success(),
            "UID={uid} 的卷或节点初始化探测失败：{}",
            result.status
        );
        if uid == options.agent_uid {
            node = String::from_utf8(result.stdout)?.trim().into();
        }
    }
    let id = Uuid::parse_str(&node)?;
    let root = fs::symlink_metadata("/data")?;
    let generation = volumes::register(&state, id, root.dev(), root.ino())?;
    let pair = Pair::from_package(&package, &image, &generation, None)?;
    let boot = Bootstrap {
        image,
        archive: options.archive.clone(),
        fingerprint: package.fingerprint().into(),
        node,
        generation,
        pair,
        previous: None,
        boot_id: Uuid::new_v4().to_string(),
    };
    drop(package);
    supervisor::run(&options, &state, &boot, &executor, &root).await
}
