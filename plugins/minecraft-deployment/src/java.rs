use crate::{
    archive::{self, Kind},
    model::{error, invalid},
    net::{self, Expected},
    state::{Store, now_ms},
};
use gsm_network_sdk::NetworkClient;
use gsm_plugin_sdk::{CallCode, CallError, TaskContext, TaskProgress};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use uuid::Uuid;

const ADOPTIUM_LATEST: &str = "https://api.adoptium.net/v3/assets/latest";

pub(crate) struct Runtime {
    pub(crate) program: PathBuf,
    pub(crate) major: u32,
    pub(crate) source: &'static str,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Marker {
    major: u32,
    version: String,
    program: PathBuf,
    installed_at_ms: i64,
}

struct Asset {
    url: String,
    sha256: String,
    file_name: String,
    kind: Kind,
}

pub(crate) const JDK_UNAVAILABLE: &str =
    "[MC_JDK_UNAVAILABLE] 所选受管 JDK 或其维护锁不可用；请检查节点环境，待维护结束后重新选择";
pub(crate) const MAJOR_MISMATCH: &str =
    "[MC_JAVA_MAJOR_MISMATCH] 实际 Java 主版本与本次部署要求不完全一致；请选择匹配版本";

pub(crate) struct Managed {
    pub(crate) java: gsm_java_home::Java,
    _lock: std::fs::File,
}

impl Managed {
    pub(crate) async fn verify(
        state: &Path,
        id: Uuid,
        required: u32,
        context: &TaskContext,
    ) -> Result<Self, CallError> {
        let locked = Self::open(state, id, required)?;
        let program = locked.java.program("java");
        let (actual, _) = tokio::select! {
            result = probe_in(&program, Some(&locked.java)) => result.map_err(|_| error(CallCode::Unavailable, JDK_UNAVAILABLE))?,
            _ = context.cancelled() => return Err(context.complete_cancelled()),
        };
        if actual != required {
            return Err(error(CallCode::Unavailable, MAJOR_MISMATCH));
        }
        Ok(locked)
    }

    fn open(state: &Path, id: Uuid, required: u32) -> Result<Self, CallError> {
        let unavailable = |_| error(CallCode::Unavailable, JDK_UNAVAILABLE);
        let before = gsm_java_home::read(state, id).map_err(unavailable)?;
        let root = gsm_java_home::root(state);
        if !matches!(&*before.provider, "sponsor" | "adoptium" | "azul")
            || !matches!(&*before.channel, "ga" | "ea")
            || before.major == 0
            || !std::fs::symlink_metadata(&root)
                .is_ok_and(|meta| meta.is_dir() && !crate::paths::redirected(&meta))
        {
            return Err(error(CallCode::Unavailable, JDK_UNAVAILABLE));
        }
        // 与 java.install 和 Runner 侧 java.uninstall 使用同一文件及排它锁。
        let path = root.join(format!(
            ".{}-{}-{}.lock",
            before.provider, before.major, before.channel
        ));
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let lock = options
            .open(path)
            .map_err(|_| error(CallCode::Unavailable, JDK_UNAVAILABLE))?;
        if !lock
            .metadata()
            .is_ok_and(|meta| meta.is_file() && !crate::paths::redirected(&meta))
            || lock.try_lock().is_err()
        {
            return Err(error(CallCode::Unavailable, JDK_UNAVAILABLE));
        }
        let current = gsm_java_home::read(state, id).map_err(unavailable)?;
        if current.fingerprint != before.fingerprint
            || current.provider != before.provider
            || current.channel != before.channel
            || current.major != before.major
        {
            return Err(error(CallCode::Unavailable, JDK_UNAVAILABLE));
        }
        if u32::from(current.major) != required {
            return Err(error(CallCode::Unavailable, MAJOR_MISMATCH));
        }
        let java = gsm_java_home::Java::resolve(state, id).map_err(unavailable)?;
        Ok(Self { java, _lock: lock })
    }
}

/// 用户指定 Java 优先，其次复用已准备的 Temurin，最后按需下载。
pub(crate) async fn ensure(
    client: &NetworkClient,
    store: &Store,
    requested: Option<&Path>,
    configured: Option<&Path>,
    required_major: u32,
    context: &TaskContext,
) -> Result<Runtime, CallError> {
    if let Some(program) = requested.or(configured) {
        let source = if requested.is_some() {
            "request"
        } else {
            "config"
        };
        let (major, _) = probe(program).await?;
        if major != required_major {
            return Err(error(
                CallCode::InvalidArgument,
                format!(
                    "指定的 Java 主版本为 {major}（{}），但该 Minecraft 版本需要 Java {required_major}；未自动改用其他 Java",
                    program.display()
                ),
            ));
        }
        return Ok(Runtime {
            program: program.to_owned(),
            major,
            source,
        });
    }
    let home = store.runtimes().join(format!("temurin-{required_major}"));
    if let Some(runtime) = cached(&home, required_major).await {
        return Ok(runtime);
    }
    let _lock = reserve_runtime(store, &home)?;
    phase(context, "preparingJava").await;
    let asset = adoptium_asset(client, required_major).await?;
    let nonce = Uuid::new_v4();
    let staging = store.staging(nonce)?;
    let archive_path = staging.join(&asset.file_name);
    net::download(
        client,
        &asset.url,
        &archive_path,
        Expected::Sha256(&asset.sha256),
        net::Publish::ReplacePrivate,
        context,
    )
    .await?;
    let extracted = staging.join("extracted");
    let unpack = tokio::task::spawn_blocking(move || {
        archive::extract(&archive_path, asset.kind, &extracted)
    })
    .await;
    if let Err(cause) = unpack
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
    {
        let _ = store.clear_staging(nonce);
        return Err(error(
            CallCode::Unavailable,
            archive::extraction_error(cause),
        ));
    }
    if context.is_cancellation_requested() {
        let _ = store.clear_staging(nonce);
        return Err(context.complete_cancelled());
    }
    let root = locate(&store.staging(nonce)?.join("extracted"))?;
    let program = root.join(bin_java());
    let (major, version) = probe(&program).await?;
    if major != required_major {
        let _ = store.clear_staging(nonce);
        return Err(error(
            CallCode::Unavailable,
            format!(
                "下载的 Temurin JRE 主版本为 {major}，与要求的 {required_major} 不一致；已丢弃该运行时"
            ),
        ));
    }
    let marker = Marker {
        major,
        version: version.clone(),
        program: home.join(bin_java()),
        installed_at_ms: now_ms(),
    };
    let bytes = serde_json::to_vec(&marker)
        .map_err(|_| error(CallCode::Internal, "Java 运行时标记无法编码"))?;
    // 标记和可执行文件一并发布，其他任务不会读到未完成的安装。
    let marker_path = root.join("runtime.json");
    let mut file = std::fs::File::create_new(&marker_path).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("写入 Java 运行时标记失败：{cause}"),
        )
    })?;
    file.write_all(&bytes).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("写入 Java 运行时标记失败：{cause}"),
        )
    })?;
    file.sync_all().map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("写入 Java 运行时标记失败：{cause}"),
        )
    })?;
    drop(file);
    std::fs::rename(&root, &home).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("提交 Java 运行时到 {} 失败：{cause}", home.display()),
        )
    })?;
    store.clear_staging(nonce)?;
    Ok(Runtime {
        program: home.join(bin_java()),
        major,
        source: "temurin",
    })
}

fn reserve_runtime(store: &Store, home: &Path) -> Result<std::fs::File, CallError> {
    let lock = store.lock(home)?;
    // 缓存探测失败不能证明原运行时已闲置，同版实例仍可能依赖它。
    match std::fs::symlink_metadata(home) {
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(lock),
        Err(cause) => Err(error(
            CallCode::Unavailable,
            format!("无法检查 Java 运行时目录：{cause}；请检查目录权限后重试"),
        )),
        Ok(_) => Err(error(
            CallCode::Unavailable,
            "Java 运行时目录已存在但本次未确认可复用；已保留原目录，请核对运行时后重试",
        )),
    }
}

async fn cached(home: &Path, required_major: u32) -> Option<Runtime> {
    let program = home.join(bin_java());
    if !program.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(home.join("runtime.json")).ok()?;
    let marker: Marker = serde_json::from_str(&text).ok()?;
    if marker.major != required_major {
        return None;
    }
    let (major, _) = probe(&program).await.ok()?;
    if major != required_major {
        return None;
    }
    Some(Runtime {
        program,
        major,
        source: "temurin",
    })
}

async fn adoptium_asset(client: &NetworkClient, required_major: u32) -> Result<Asset, CallError> {
    let os = if cfg!(windows) { "windows" } else { "linux" };
    let url = |image_type: &str| {
        format!(
            "{ADOPTIUM_LATEST}/{required_major}/hotspot?architecture=x64&image_type={image_type}&os={os}&vendor=eclipse"
        )
    };
    let mut body = net::get_json(client, &url("jre"), "Adoptium JRE 清单获取").await?;
    // Adoptium 不发布 Java 16 的 JRE；该主版本回退到同版本 JDK，解包和启动方式不变。
    if body.as_array().is_none_or(|items| items.is_empty()) {
        body = net::get_json(client, &url("jdk"), "Adoptium JDK 清单获取").await?;
    }
    let package = body
        .as_array()
        .and_then(|items| items.first())
        .and_then(|item| item.pointer("/binary/package"))
        .ok_or_else(|| {
            error(
                CallCode::Unavailable,
                format!("Adoptium 没有 Java {required_major} 的 {os} x64 JRE 或 JDK"),
            )
        })?;
    let link = package
        .get("link")
        .and_then(Value::as_str)
        .filter(|url| url.starts_with("https://"))
        .ok_or_else(|| error(CallCode::Unavailable, "Adoptium 缺少 JRE 下载地址"))?;
    let sha256 = package
        .get("checksum")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| error(CallCode::Unavailable, "Adoptium 缺少 JRE 的 SHA-256"))?;
    let file_name = package
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| link.rsplit('/').next().map(str::to_owned))
        .ok_or_else(|| error(CallCode::Unavailable, "Adoptium 缺少 JRE 文件名"))?;
    if file_name.len() > 200 || file_name.contains(['/', '\\']) || file_name.starts_with('.') {
        return Err(error(
            CallCode::Unavailable,
            "Adoptium 返回了不可用的 JRE 文件名",
        ));
    }
    let kind = if file_name.ends_with(".zip") {
        Kind::Zip
    } else if file_name.ends_with(".tar.gz") {
        Kind::TarGz
    } else {
        return Err(error(
            CallCode::Unavailable,
            format!("Adoptium JRE 归档格式不受支持：{file_name}"),
        ));
    };
    Ok(Asset {
        url: link.to_owned(),
        sha256,
        file_name,
        kind,
    })
}

fn locate(extracted: &Path) -> Result<PathBuf, CallError> {
    if extracted.join(bin_java()).is_file() {
        return Ok(extracted.to_owned());
    }
    let mut candidates = Vec::new();
    let entries = std::fs::read_dir(extracted)
        .map_err(|cause| error(CallCode::Unavailable, format!("读取解压目录失败：{cause}")))?;
    for entry in entries {
        let entry = entry
            .map_err(|cause| error(CallCode::Unavailable, format!("读取解压目录失败：{cause}")))?;
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            candidates.push(entry.path());
        }
    }
    if candidates.len() == 1 && candidates[0].join(bin_java()).is_file() {
        return Ok(candidates[0].clone());
    }
    Err(error(
        CallCode::Unavailable,
        format!(
            "解压后的 JRE 缺少 {}；归档结构不符合预期",
            bin_java().display()
        ),
    ))
}

fn bin_java() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from("bin/java.exe")
    } else {
        PathBuf::from("bin/java")
    }
}

pub(crate) async fn probe(program: &Path) -> Result<(u32, String), CallError> {
    probe_in(program, None).await
}

pub(crate) async fn probe_in(
    program: &Path,
    java: Option<&gsm_java_home::Java>,
) -> Result<(u32, String), CallError> {
    if !std::fs::metadata(program).is_ok_and(|meta| meta.is_file()) {
        return Err(error(
            CallCode::Unavailable,
            format!("Java 可执行文件不存在：{}", program.display()),
        ));
    }
    let mut command = tokio::process::Command::new(program);
    command
        .arg("-version")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(java) = java {
        command.envs(java.overrides());
    }
    #[cfg(windows)]
    {
        command.creation_flags(0x08000000);
    }
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| {
            error(
                CallCode::Unavailable,
                format!("读取 Java 版本超时：{}", program.display()),
            )
        })?
        .map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("无法执行 Java {}：{cause}", program.display()),
            )
        })?;
    if !output.status.success() {
        return Err(error(
            CallCode::Unavailable,
            "执行 Java -version 失败；请检查运行时",
        ));
    }
    let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    let major = parse_major(&text).ok_or_else(|| {
        error(
            CallCode::Unavailable,
            format!("无法从 Java {} 的输出解析版本号", program.display()),
        )
    })?;
    Ok((
        major,
        text.lines().next().unwrap_or_default().trim().to_owned(),
    ))
}

pub(crate) fn parse_major(text: &str) -> Option<u32> {
    let start = text.find("version \"")? + "version \"".len();
    let rest = &text[start..];
    let end = rest.find('"')?;
    let version = &rest[..end];
    let mut parts = version.split(['.', '_', '-']);
    let first = parts.next()?;
    if first == "1" {
        return parts.next().and_then(|value| value.parse().ok());
    }
    first.parse().ok()
}

pub(crate) fn find_system() -> Option<PathBuf> {
    let name = if cfg!(windows) { "java.exe" } else { "java" };
    if let Some(home) = std::env::var_os("JAVA_HOME") {
        let candidate = PathBuf::from(home).join("bin").join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let path = std::env::var_os("PATH")?;
    for entry in std::env::split_paths(&path) {
        if entry.as_os_str().is_empty() {
            continue;
        }
        let candidate = entry.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn check_required(required: u32) -> Result<(), CallError> {
    if required == 0 || required > 64 {
        return Err(invalid(format!(
            "该 Minecraft 版本要求的 Java 主版本 {required} 不受支持"
        )));
    }
    Ok(())
}

async fn phase(context: &TaskContext, name: &str) {
    if let Some(task_id) = context.task_id.as_ref() {
        let _ = context
            .tasks
            .report_progress(
                task_id,
                TaskProgress {
                    phase: name.to_owned(),
                    bytes_transferred: 0,
                    total_bytes: None,
                    bytes_per_second: None,
                },
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn running_installer_holds_original_jdk_maintenance_lock_until_cancellation()
    -> anyhow::Result<()> {
        use std::fs;
        let temp = tempfile::Builder::new()
            .prefix("jdk with spaces ")
            .tempdir()?;
        let state = temp.path();
        let id = Uuid::new_v4();
        let home = gsm_java_home::root(state).join(id.to_string());
        fs::create_dir_all(home.join("bin"))?;
        for name in ["java", "javac"] {
            let tool = gsm_java_home::tool(&home, name);
            fs::write(&tool, name)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(tool, fs::Permissions::from_mode(0o755))?;
            }
        }
        fs::write(home.join("release"), b"JAVA_VERSION=\"21\"")?;
        let item = gsm_java_home::Installation {
            schema: 1,
            environment_id: id,
            version: "21".into(),
            provider: "adoptium".into(),
            channel: "ga".into(),
            major: 21,
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            archive_sha256: String::new(),
            fingerprint: gsm_java_home::fingerprint(&home)?,
        };
        fs::write(
            home.join(gsm_java_home::MANIFEST),
            serde_json::to_vec(&item)?,
        )?;
        assert_eq!(
            Managed::open(state, id, 25).err().unwrap().message,
            MAJOR_MISMATCH
        );
        let (cancel, signal) = tokio::sync::oneshot::channel();
        #[cfg(windows)]
        let (program, args) = (
            PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
            [
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[IO.File]::WriteAllText('ready',$env:JAVA_HOME); Start-Sleep -Seconds 25",
            ]
            .map(str::to_owned),
        );
        #[cfg(unix)]
        let (program, args) = (
            PathBuf::from("/bin/sh"),
            ["-c", "printf '%s' \"$JAVA_HOME\" > ready; exec sleep 25"].map(str::to_owned),
        );
        let log = state.join("installer.log");
        let execute = async {
            let jdk =
                Managed::open(state, id, 21).map_err(|cause| anyhow::anyhow!(cause.message))?;
            let result = crate::installer::run_with_signal(
                &program,
                Some(&jdk.java),
                &args,
                state,
                Duration::from_secs(20),
                &log,
                async {
                    let _ = signal.await;
                },
            )
            .await
            .map_err(|cause| anyhow::anyhow!(cause.message))?;
            assert!(result.is_none());
            drop(jdk);
            anyhow::Ok(())
        };
        let maintain = async {
            let ready = state.join("ready");
            tokio::time::timeout(Duration::from_secs(12), async {
                while !fs::metadata(&ready).is_ok_and(|meta| meta.len() > 0) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            assert_eq!(PathBuf::from(fs::read_to_string(ready)?), home);
            // Runner 卸载用 fs2 文件锁；这里独立打开真实同名文件并在安装器正在执行时争抢。
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(gsm_java_home::root(state).join(".adoptium-21-ga.lock"))?;
            assert!(fs2::FileExt::try_lock_exclusive(&file).is_err());
            cancel.send(()).unwrap();
            anyhow::Ok(file)
        };
        let (ended, other) = tokio::join!(execute, maintain);
        ended?;
        fs2::FileExt::try_lock_exclusive(&other?)?;
        Ok(())
    }

    #[test]
    fn runtime_publication_serializes_per_major_and_preserves_existing_home() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let home = store.runtimes().join("temurin-21");
        let guard = reserve_runtime(&store, &home).unwrap_or_else(|err| panic!("{}", err.message));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let other = Store::open(temp.path()).unwrap();
                let err = reserve_runtime(&other, &home).unwrap_err();
                assert!(err.message.contains("正在准备"));
                assert!(reserve_runtime(&other, &other.runtimes().join("temurin-17")).is_ok());
            });
        });
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("runtime.json"), b"original").unwrap();
        drop(guard);
        let err = reserve_runtime(&store, &home).unwrap_err();
        assert!(err.message.contains("保留原目录"));
        assert_eq!(
            std::fs::read(home.join("runtime.json")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn java_version_output_is_parsed_for_legacy_and_modern_schemes() {
        assert_eq!(
            parse_major("openjdk version \"21.0.5\" 2024-10-15"),
            Some(21)
        );
        assert_eq!(
            parse_major("openjdk version \"1.8.0_412\"\nOpenJDK Runtime"),
            Some(8)
        );
        assert_eq!(parse_major("java version \"17\" 2021"), Some(17));
        assert_eq!(parse_major("no version here"), None);
    }

    #[test]
    fn locate_requires_bin_java_in_the_archive_root_or_single_child() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("jdk-21.0.5-jre");
        std::fs::create_dir_all(nested.join("bin")).unwrap();
        std::fs::write(nested.join(bin_java()), b"stub").unwrap();
        assert_eq!(
            locate(temp.path()).unwrap_or_else(|failure| panic!("{}", failure.message)),
            nested
        );
        assert!(locate(&nested).is_ok());
        let empty = tempfile::tempdir().unwrap();
        assert!(locate(empty.path()).is_err());
    }
}
