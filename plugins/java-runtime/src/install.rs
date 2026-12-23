use crate::{
    archive,
    catalog::{self, Asset, Target, UA},
    star::Broker,
};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use gsm_java_home::{self as home, Installation};
use gsm_network_sdk::{DownloadOptions, Field, NetworkClient, NetworkError, RequestOptions};
use gsm_plugin_sdk::{TaskContext, TaskProgress};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub target: Target,
    #[serde(default)]
    pub key_mode: KeyMode,
}
#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum KeyMode {
    #[default]
    Public,
    Plaintext,
    Challenge,
}

fn lock(dir: &Path, target: &Target) -> Result<fs::File> {
    let path = dir.join(format!(
        ".{}-{}-{}.lock",
        target.provider, target.major, target.channel
    ));
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    FileExt::try_lock_exclusive(&file).context("该 JDK 正在安装或无法加锁，请先查询原任务")?;
    Ok(file)
}
fn ready(item: &Installation) -> Value {
    json!({"state":"ready","environmentId":item.environment_id,"version":item.version,"major":item.major,"provider":item.provider,"channel":item.channel,"os":item.os,"arch":item.arch,"archiveSha256":item.archive_sha256})
}
fn installed(state: &Path) -> Result<Vec<(Uuid, Result<Installation>)>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(home::installations(state)?)? {
        let entry = entry?;
        if let Ok(id) = Uuid::parse_str(&entry.file_name().to_string_lossy()) {
            items.push((id, home::read(state, id)))
        }
    }
    Ok(items)
}
pub fn list(state: &Path) -> Result<Value> {
    let items:Vec<_>=installed(state)?.into_iter().map(|(id,r)|match r{Ok(item)=>ready(&item),Err(_)=>json!({"environmentId":id,"state":"unavailable","reason":"JDK 目录、清单或可执行文件校验失败，请核对安装"})}).collect();
    Ok(json!({"installations":items}))
}
async fn phase(ctx: &TaskContext, name: &str) {
    if let Some(id) = &ctx.task_id {
        let _ = ctx
            .tasks
            .report_progress(
                id,
                TaskProgress {
                    phase: name.into(),
                    bytes_transferred: 0,
                    total_bytes: None,
                    bytes_per_second: None,
                },
            )
            .await;
    }
}
// 任务错误会持久化；第三方归档、文件名和子进程输出均不进入错误链。
fn stage(message: &'static str, cause: impl Into<anyhow::Error>) -> anyhow::Error {
    let cause = cause.into();
    let Some(io) = cause.downcast_ref::<std::io::Error>() else {
        return anyhow::anyhow!(message);
    };
    use std::io::ErrorKind;
    let reason = match io.kind() {
        ErrorKind::NotFound => "文件或目录不存在",
        ErrorKind::PermissionDenied => "权限不足",
        ErrorKind::StorageFull => "存储空间不足",
        ErrorKind::AlreadyExists => "文件或目录已存在",
        ErrorKind::WouldBlock => "资源正被占用",
        ErrorKind::UnexpectedEof => "数据提前结束",
        ErrorKind::InvalidData => "数据无效",
        _ => "文件读写或系统调用失败",
    };
    match io.raw_os_error() {
        Some(code) => anyhow::anyhow!("{message}（{reason}，系统错误码 {code}）"),
        None => anyhow::anyhow!("{message}（{reason}）"),
    }
}

async fn download(
    net: &NetworkClient,
    asset: &Asset,
    path: &Path,
    cookie: Option<&str>,
) -> Result<String> {
    let mut opts = RequestOptions::new(&asset.url, UA);
    if let Some(cookie) = cookie {
        ensure!(
            asset.url.starts_with(&format!("{}/d/", catalog::STAR)),
            "星辰会话不能用于其他来源"
        );
        opts.headers.push(Field::new("Cookie", cookie));
    }
    let mut request = DownloadOptions::new(opts, path);
    request.sha256 = asset.sha;
    match tokio::time::timeout(Duration::from_secs(1800), net.download(request, |_| {}))
        .await
        .context("JDK 下载超时，请检查网络后重试")?
    {
        Ok(result) => result.sha256.context("下载未返回摘要，未发布"),
        Err(NetworkError::Status(s)) => bail!("JDK 下载返回 HTTP {s}，请核对源后重试"),
        Err(NetworkError::Integrity(_)) => bail!("JDK 长度或摘要与上游不符，未安装，请刷新后重试"),
        Err(NetworkError::File { source, .. }) => {
            Err(stage("下载文件暂存失败，请检查磁盘和权限后重试", source))
        }
        Err(_) => bail!("JDK 下载未完成，请检查 network.egress、TLS 与网络后重试"),
    }
}
async fn output(dir: &Path, tool: &str, args: &[&str]) -> Result<String> {
    let mut cmd = tokio::process::Command::new(home::tool(dir, tool));
    cmd.args(args)
        .current_dir(dir)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("验证 {tool} 超时，请检查节点负载后重试"))?
        .map_err(|e| stage("无法运行 JDK 工具，请检查系统兼容性和执行权限后重试", e))?;
    ensure!(
        out.status.success(),
        "{tool} 验证失败（{}），请检查系统兼容性",
        out.status
    );
    Ok(format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}
fn versions(java: &str, javac: &str, major: u16) -> Result<String> {
    let prop = |key: &str| {
        java.lines()
            .filter_map(|s| s.trim().split_once(" = "))
            .find_map(|(k, v)| (key == k).then_some(v))
    };
    ensure!(
        matches!(prop("os.arch"), Some("amd64" | "x86_64"))
            && prop("sun.arch.data.model") == Some("64"),
        "JDK 不是 x86_64，未发布"
    );
    let v = prop("java.version").context("无法识别 Java 版本")?;
    let actual = v
        .strip_prefix("1.")
        .unwrap_or(v)
        .split(['.', '-', '_', '+'])
        .next()
        .unwrap()
        .parse::<u16>()?;
    ensure!(
        actual == major
            && javac
                .lines()
                .any(|s| s.trim().strip_prefix("javac ") == Some(v)),
        "Java 与 javac 版本或目标主版本不符，未发布"
    );
    let version = prop("java.runtime.version").unwrap_or(v);
    ensure!(
        version.len() <= 128
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)),
        "JDK 版本格式无效"
    );
    Ok(version.into())
}

#[cfg(target_os = "linux")]
fn protect_for_game(jdk: &Path, dir: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let root = fs::symlink_metadata(dir)?;
    ensure!(
        root.is_dir() && root.mode() & 0o7777 == 0o750,
        "JDK 发布目录权限异常"
    );
    // 容器共享组的 umask 为 0007；在私有暂存区收紧整个新包，不改存量安装，也不跟随链接。
    let mut pending = vec![jdk.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_symlink() {
            continue;
        }
        ensure!(
            meta.uid() == root.uid()
                && meta.gid() == root.gid()
                && (meta.is_dir() || meta.is_file()),
            "JDK 暂存文件类型或身份异常"
        );
        let mode = if meta.is_dir() || meta.mode() & 0o111 != 0 {
            0o750
        } else {
            0o640
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(())
}

fn publish(state: &Path, jdk: &Path, item: &Installation) -> Result<()> {
    let dir = home::installations(state)?;
    let mut manifest = fs::File::create_new(jdk.join(home::MANIFEST))?;
    serde_json::to_writer(&mut manifest, item)?;
    manifest.sync_all()?;
    drop(manifest);
    #[cfg(target_os = "linux")]
    if dir != home::root(state) {
        protect_for_game(jdk, &dir)?;
    }
    let dest = dir.join(item.environment_id.to_string());
    ensure!(!dest.try_exists()?, "环境编号已存在，未覆盖");
    fs::rename(jdk, dest)?;
    Ok(())
}

pub async fn run(state: &Path, broker: &Broker, ctx: &TaskContext, req: Request) -> Result<Value> {
    let target = req.target;
    target.validate().context("[JDK_RESOLVE] 安装目标无效")?;
    ensure!(
        target.provider == "sponsor" || req.key_mode == KeyMode::Public,
        "[JDK_PREPARE] 只有星辰下载可以请求挑战"
    );
    let dir = home::root(state);
    let _lock = lock(&dir, &target).map_err(|e| {
        stage(
            "[JDK_PREPARE] 安装目标加锁失败，请核对原任务及目录权限后重试",
            e,
        )
    })?;
    let net = NetworkClient::new(ctx);
    phase(ctx, "resolving").await;
    let asset = catalog::resolve(&net, &target)
        .await
        .map_err(|_| anyhow::anyhow!("[JDK_RESOLVE] 无法核实下载源元数据，请检查网络和源后重试"))?
        .context("[JDK_RESOLVE] 没有匹配节点平台、版本和通道的 JDK 资产，请换用其他选项")?;
    let prior = installed(state)
        .map_err(|e| stage("[JDK_PREPARE] 无法读取安装目录，请检查权限后重试", e))?
        .into_iter()
        .filter_map(|(_, v)| v.ok())
        .find(|i| {
            i.major == target.major
                && i.channel == target.channel
                && i.provider == target.provider
                && asset.sha.is_none_or(|h| hex::encode(h) == i.archive_sha256)
        });
    if let Some(item) = prior {
        return Ok(json!({"installation":ready(&item),"downloadChannel":"existing"}));
    }
    let temp = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(&dir)
        .map_err(|e| stage("[JDK_PREPARE] 无法创建暂存目录，请检查空间和权限后重试", e))?;
    let file = temp.path().join("jdk");
    let mut reason = None;
    let cookie = match req.key_mode {
        KeyMode::Challenge => {
            phase(ctx, "awaitingKey").await;
            let task = ctx
                .task_id
                .as_ref()
                .and_then(|s| Uuid::parse_str(s).ok())
                .context("[JDK_PREPARE] 缺少有效安装任务编号，请先检查原任务")?;
            if let Some(key) = broker.wait(task).await {
                let c = crate::star::cookie(&net, key).await;
                if c.is_none() {
                    reason = Some("sessionUnavailable")
                }
                c
            } else {
                reason = Some("challengeExpired");
                None
            }
        }
        KeyMode::Plaintext => {
            reason = Some("plaintext");
            None
        }
        KeyMode::Public => {
            if target.provider == "sponsor" {
                reason = Some("noKey")
            }
            None
        }
    };
    let mut accelerated = None;
    if let Some(cookie) = cookie {
        match download(&net, &asset, &file, Some(&cookie)).await {
            Ok(h) => accelerated = Some(h),
            Err(_) => reason = Some("acceleratorUnavailable"),
        }
    }
    let (channel, digest) = match accelerated {
        Some(h) => ("accelerated", h),
        None => (
            "public",
            download(&net, &asset, &file, None)
                .await
                .context("[JDK_DOWNLOAD] 公开通道失败")?,
        ),
    };
    phase(ctx, "extracting").await;
    let unpack = temp.path().join("unpack");
    let jdk = tokio::task::spawn_blocking(move || archive::extract(&file, &unpack, cfg!(windows)))
        .await
        .map_err(|_| anyhow::anyhow!("[JDK_ARCHIVE] 解包中断，请核实节点状态后重试"))?
        .map_err(|e| {
            stage(
                "[JDK_ARCHIVE] 解包或归档校验失败，请检查空间、权限及下载源后重试",
                e,
            )
        })?;
    phase(ctx, "verifying").await;
    let fingerprint = home::fingerprint(&jdk).map_err(|e| {
        stage(
            "[JDK_VERIFY] 启动文件或版本文件校验失败，请核对安装包和权限后重试",
            e,
        )
    })?;
    let java = output(&jdk, "java", &["-XshowSettings:properties", "-version"])
        .await
        .context("[JDK_VERIFY] java 验证失败")?;
    let javac = output(&jdk, "javac", &["-version"])
        .await
        .context("[JDK_VERIFY] javac 验证失败")?;
    let version = versions(&java, &javac, target.major)
        .context("[JDK_VERIFY] 架构或版本核验失败，请核对安装目标后重试")?;
    let item = Installation {
        schema: 1,
        environment_id: Uuid::new_v4(),
        version,
        major: target.major,
        channel: target.channel,
        provider: target.provider,
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        archive_sha256: digest,
        fingerprint,
    };
    publish(state, &jdk, &item).map_err(|e| {
        stage(
            "[JDK_PUBLISH] 清单写入或发布失败，请核对已安装环境、空间及权限后重试",
            e,
        )
    })?;
    Ok(json!({"installation":ready(&item),"downloadChannel":channel,"fallbackReason":reason}))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn container_jdk_only_publishes_group_readable_tree() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        if std::env::var_os("GSM_CONTAINER_ACTIVATION").is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .env("GSM_CONTAINER_ACTIVATION", "1")
                .env_remove("GSM_CONTAINER_JDK_ROOT")
                .args([
                    "--exact",
                    "install::tests::container_jdk_only_publishes_group_readable_tree",
                ])
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        assert!(!home::image_managed());
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let dir = tmp.path().join("java-v1");
        let jdk = home::root(&state).join(".pending-test/jdk");
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
        fs::create_dir_all(jdk.join("bin"))?;
        fs::create_dir(jdk.join("lib"))?;
        fs::write(jdk.join("lib/modules"), "lib")?;
        fs::set_permissions(jdk.join("lib/modules"), fs::Permissions::from_mode(0o660))?;
        symlink("modules", jdk.join("lib/link"))?;
        for tool in ["java", "javac"] {
            let path = home::tool(&jdk, tool);
            fs::write(&path, tool)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o770))?;
        }
        fs::write(jdk.join("release"), "JAVA_VERSION=21")?;
        let id = Uuid::new_v4();
        let item = Installation {
            schema: 1,
            environment_id: id,
            version: "21".into(),
            provider: "azul".into(),
            channel: "ga".into(),
            major: 21,
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            archive_sha256: String::new(),
            fingerprint: home::fingerprint(&jdk)?,
        };
        assert_eq!(list(&state)?["installations"], json!([]));
        publish(&state, &jdk, &item)?;
        let root = home::Java::resolve(&state, id)?.home;
        assert_eq!(root, dir.join(id.to_string()));
        for file in ["", "bin", "bin/java", "bin/javac", "lib"] {
            assert_eq!(fs::metadata(root.join(file))?.mode() & 0o7777, 0o750);
        }
        for file in ["release", home::MANIFEST, "lib/modules", "lib/link"] {
            assert_eq!(fs::metadata(root.join(file))?.mode() & 0o7777, 0o640);
        }
        assert_eq!(list(&state)?["installations"][0]["state"], "ready");
        fs::set_permissions(root.join("bin"), fs::Permissions::from_mode(0o770))?;
        assert!(home::Java::resolve(&state, id).is_err());
        Ok(())
    }

    #[test]
    fn task_errors_keep_stage_but_not_untrusted_details() {
        let err = std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "/private/jdk https://example.org/ Cookie=secret",
        );
        let safe = stage(
            "[JDK_ARCHIVE] 解包失败",
            anyhow::Error::new(err).context("/secret"),
        );
        assert_eq!(
            format!("{safe:#}"),
            "[JDK_ARCHIVE] 解包失败（文件或目录不存在）"
        );
        let safe = stage(
            "[JDK_VERIFY] 验证失败",
            anyhow::anyhow!("/private/bin/java"),
        );
        assert_eq!(format!("{safe:#}"), "[JDK_VERIFY] 验证失败");
    }

    #[test]
    fn competing_install_is_rejected_until_release() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Target {
            major: 21,
            provider: "azul".into(),
            channel: "ga".into(),
        };
        let first = lock(tmp.path(), &t).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| assert!(lock(tmp.path(), &t).is_err()))
                .join()
                .unwrap()
        });
        drop(first);
        assert!(lock(tmp.path(), &t).is_ok());
    }
    #[test]
    fn verify_real_major_arch_and_compiler() {
        let data = "os.arch = amd64\nsun.arch.data.model = 64\njava.version = 21.0.1";
        assert!(versions(data, "javac 21.0.1", 21).is_ok());
        assert!(versions(data, "javac 17", 21).is_err());
        assert!(versions(&data.replace("amd64", "x86"), "javac 21.0.1", 21).is_err());
    }
}
