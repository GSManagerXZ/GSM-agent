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
        true,
        context,
    )
    .await?;
    let extracted = staging.join("extracted");
    archive::extract(&archive_path, asset.kind, &extracted).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("解压 Java 运行时失败：{cause:#}"),
        )
    })?;
    let root = locate(&extracted)?;
    make_executable(&root);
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
    let url = format!(
        "{ADOPTIUM_LATEST}/{required_major}/hotspot?architecture=x64&image_type=jre&os={os}&vendor=eclipse"
    );
    let body = net::get_json(client, &url, "Adoptium JRE 清单获取").await?;
    let package = body
        .as_array()
        .and_then(|items| items.first())
        .and_then(|item| item.pointer("/binary/package"))
        .ok_or_else(|| {
            error(
                CallCode::Unavailable,
                format!("Adoptium 没有 Java {required_major} 的 {os} x64 JRE"),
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

fn make_executable(root: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(entries) = std::fs::read_dir(root.join("bin")) {
            for entry in entries.flatten() {
                let _ =
                    std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o755));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = root;
    }
}

pub(crate) async fn probe(program: &Path) -> Result<(u32, String), CallError> {
    if !std::fs::metadata(program).is_ok_and(|meta| meta.is_file()) {
        return Err(error(
            CallCode::Unavailable,
            format!("Java 可执行文件不存在：{}", program.display()),
        ));
    }
    let mut command = tokio::process::Command::new(program);
    command
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
    let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    let major = parse_major(&text).ok_or_else(|| {
        error(
            CallCode::Unavailable,
            format!(
                "无法从 Java {} 的输出解析版本号：{}",
                program.display(),
                text.lines().next().unwrap_or_default().trim()
            ),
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
