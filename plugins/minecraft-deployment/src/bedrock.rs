use crate::{
    archive::{self, Kind},
    model::{BedrockRequest, Core, error, invalid},
    net::{self, Expected},
    paths,
    state::{Artifact, Eula, Properties, Record, Status, Store, now_ms},
};
use gsm_network_sdk::NetworkClient;
use gsm_plugin_sdk::{CallCode, CallError, TaskContext, TaskProgress};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

const LINKS_API: &str = "https://net-secondary.web.minecraft-services.net/api/v1.0/download/links";
const LICENSE_URL: &str = "https://www.minecraft.net/eula";
const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const DOWNLOAD_FAILED: &str = "[MC_BEDROCK_DOWNLOAD_FAILED] 下载或暂存基岩版归档失败；未发布，请检查节点联网、目录权限和剩余空间后重试";
const ARCHIVE_FAILED: &str = "[MC_BEDROCK_ARCHIVE_FAILED] 读取、校验或解包基岩版归档失败；未发布，请检查归档、目录权限和剩余空间后重试";

fn download_error(cause: CallError) -> CallError {
    match cause.code {
        CallCode::Cancelled | CallCode::OutcomeUnknown => cause,
        _ => error(cause.code, DOWNLOAD_FAILED),
    }
}

fn archive_error(cause: anyhow::Error) -> CallError {
    let message = if cause.is::<archive::UnsafeEntry>() {
        "[MC_BEDROCK_ARCHIVE_UNSAFE] 基岩版归档有不安全或不支持的条目，或超过解包上限；未发布，请核对官方归档后重试"
    } else {
        ARCHIVE_FAILED
    };
    error(CallCode::Unavailable, message)
}

struct Release {
    version: String,
    url: String,
    source: &'static str,
}

pub(crate) async fn catalog(client: &NetworkClient) -> Result<Value, CallError> {
    let release = latest(client).await?;
    Ok(json!({
        "edition": "bedrock",
        "serverVersion": release.version,
        "channel": "stable",
        "platform": platform_name(),
        "source": release.source,
        "downloadUrl": release.url,
        "eulaUrl": LICENSE_URL,
        "note": "官方发布 API 只提供当前稳定版；本动作不提供 Preview 或历史版本。",
    }))
}

pub(crate) async fn deploy(
    store: &Store,
    request: BedrockRequest,
    context: &TaskContext,
) -> Result<Value, CallError> {
    request.validate()?;
    if std::env::consts::ARCH != "x86_64" {
        return Err(error(
            CallCode::Unavailable,
            "Bedrock Dedicated Server 插件包仅支持 x86_64 节点",
        ));
    }
    phase(context, "checking").await;
    checked(context)?;
    let target = paths::prepare(&request.directory, store.data_root())?;
    let _lock = store.lock(&target)?;
    let filesystem_target = paths::unsuffixed(&target);

    if let Some(record) = store.record(&target)? {
        if record.core != Core::Bedrock || record.minecraft_version != request.server_version {
            return Err(invalid(format!(
                "目标目录已有 {} {} 部署记录；未覆盖。请继续使用原版本或选择空目录",
                record.core.label(),
                record.minecraft_version
            )));
        }
        if !crate::deploy::verify_artifact(&target, &record.artifact)
            || record.status != Status::Deployed
            || record.template.is_none()
        {
            return Err(error(
                CallCode::Unavailable,
                "Bedrock 部署记录与服务端文件不一致；保留目录内容，请核对后使用新空目录",
            ));
        }
        phase(context, "completed").await;
        return output(&record, Some(true));
    }
    if !directory_empty(&filesystem_target)? {
        return Err(invalid(format!(
            "目标目录 {} 非空且没有本插件的 Bedrock 部署记录；为避免覆盖世界或配置，未开始部署",
            target.display()
        )));
    }

    let client = NetworkClient::new(context);
    phase(context, "resolving").await;
    let release = latest(&client).await?;
    if release.version != request.server_version {
        return Err(error(
            CallCode::Unavailable,
            format!(
                "官方当前稳定版已更新为 {}；请重新读取 bedrock.catalog 后提交",
                release.version
            ),
        ));
    }

    checked(context)?;
    phase(context, "downloading").await;
    let parent = filesystem_target
        .parent()
        .ok_or_else(|| invalid("部署目录缺少父目录"))?;
    let staged = tempfile::Builder::new()
        .prefix(".gsm-bedrock-")
        .tempdir_in(parent)
        .map_err(|_| error(CallCode::Unavailable, DOWNLOAD_FAILED))?;
    let archive_path = staged.path().join("server.zip");
    let downloaded = net::download_bounded(
        &client,
        &release.url,
        &archive_path,
        Expected::None,
        net::Publish::NewPrivate,
        MAX_ARCHIVE_BYTES,
        context,
    )
    .await
    .map_err(download_error)?;
    checked(context)?;
    phase(context, "extracting").await;
    let package = staged.path().join("package");
    let archive_file = archive_path.clone();
    let package_path = package.clone();
    tokio::task::spawn_blocking(move || archive::extract(&archive_file, Kind::Zip, &package_path))
        .await
        .map_err(|_| error(CallCode::Internal, ARCHIVE_FAILED))?
        .map_err(archive_error)?;
    checked(context)?;

    let server_binary = binary_path(&package)?;
    let hash_path = server_binary.clone();
    let binary_hash = tokio::task::spawn_blocking(move || hash_file(&hash_path))
        .await
        .map_err(|cause| {
            error(
                CallCode::Internal,
                format!("Bedrock 服务端摘要任务失败：{cause}"),
            )
        })??;
    let binary_size = std::fs::metadata(&server_binary)
        .map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("读取 Bedrock 服务端文件大小失败：{cause}"),
            )
        })?
        .len();
    write_properties(&package.join("server.properties"), &request.settings)?;
    let (program, args) = launch_command(&filesystem_target);
    let name = request
        .instance_name
        .clone()
        .unwrap_or_else(|| format!("Minecraft Bedrock {0}", release.version));
    let template = json!({
        "provider": "process.native",
        "action": "instance.save",
        "createIdRequired": true,
        "name": name,
        "input": {
            "name": name,
            "config": {
                "mode": "native",
                "program": program,
                "args": args,
                "cwd": filesystem_target,
                "managedStdin": true,
                "recordLogs": true
            }
        }
    });
    let record = Record {
        directory: target.clone(),
        core: Core::Bedrock,
        minecraft_version: release.version.clone(),
        build: None,
        runtime: None,
        launch: None,
        java_major: 0,
        java_program: target.join(binary_path_name()),
        artifact: Artifact {
            file: binary_path_name().into(),
            url: Some(release.url.clone()),
            sha1: Some(downloaded.sha1),
            sha256: Some(binary_hash.clone()),
            size: binary_size,
            source: "mojang-bedrock".into(),
        },
        status: Status::Deployed,
        eula: Eula::Accepted,
        server_properties: Properties::Written,
        template: Some(template),
        notes: vec![
            format!("BDS 归档 SHA-256: {}", downloaded.sha256),
            format!("BDS 归档字节数: {}", downloaded.size),
        ],
        updated_at_ms: now_ms(),
        task_id: context.task_id.clone(),
    };

    checked(context)?;
    phase(context, "publishing").await;
    if !directory_empty(&filesystem_target)? {
        return Err(error(
            CallCode::Unavailable,
            "部署期间目标目录出现其他文件；未覆盖目标，请核对目录后重试",
        ));
    }
    std::fs::remove_dir(&filesystem_target).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("发布前确认目标仍为空失败：{cause}；未覆盖目录"),
        )
    })?;
    if let Err(cause) = rename_noreplace(&package, &filesystem_target) {
        let _ = std::fs::create_dir(&filesystem_target);
        return Err(error(
            CallCode::Unavailable,
            format!("将已校验的 Bedrock 文件发布到目标目录失败：{cause}；未替换并发创建的目标"),
        ));
    }
    if let Err(cause) = store.save(&record) {
        return Err(error(
            CallCode::OutcomeUnknown,
            format!(
                "BDS 文件已发布，但部署记录写入失败：{}；不要重发本次任务或覆盖目标目录，请核对目录后再处理",
                cause.message
            ),
        ));
    }
    phase(context, "completed").await;
    output(&record, Some(false))
}

async fn latest(client: &NetworkClient) -> Result<Release, CallError> {
    let body = net::get_json(client, LINKS_API, "Mojang Bedrock 稳定版链接获取").await?;
    let links = body
        .pointer("/result/links")
        .and_then(Value::as_array)
        .ok_or_else(|| error(CallCode::Unavailable, "官方 Bedrock 下载目录缺少 links"))?;
    let (download_type, path_prefix) = if cfg!(windows) {
        (
            "serverBedrockWindows",
            "/bedrockdedicatedserver/bin-win/bedrock-server-",
        )
    } else if cfg!(target_os = "linux") {
        (
            "serverBedrockLinux",
            "/bedrockdedicatedserver/bin-linux/bedrock-server-",
        )
    } else {
        return Err(error(
            CallCode::Unavailable,
            "Bedrock Dedicated Server 仅支持 Windows 或 Linux 节点",
        ));
    };
    let url = links
        .iter()
        .find(|item| item.get("downloadType").and_then(Value::as_str) == Some(download_type))
        .and_then(|item| item.get("downloadUrl").and_then(Value::as_str))
        .ok_or_else(|| {
            error(
                CallCode::Unavailable,
                format!("官方目录没有当前平台稳定版 {download_type}"),
            )
        })?;
    let version = parse_release_url(url, path_prefix)?;
    Ok(Release {
        version,
        url: url.into(),
        source: "mojang",
    })
}

fn parse_release_url(url: &str, path_prefix: &str) -> Result<String, CallError> {
    let Some(path) = url.strip_prefix("https://www.minecraft.net") else {
        return Err(error(
            CallCode::Unavailable,
            "官方 Bedrock 下载链接主机或协议不受预期；拒绝下载",
        ));
    };
    if path.contains(['?', '#']) {
        return Err(error(
            CallCode::Unavailable,
            "官方 Bedrock 下载链接不能带查询参数或片段",
        ));
    }
    let version = path
        .strip_prefix(path_prefix)
        .and_then(|value| value.strip_suffix(".zip"))
        .filter(|value| crate::model::bedrock_version(value))
        .ok_or_else(|| error(CallCode::Unavailable, "官方 Bedrock 下载路径或版本格式无效"))?;
    Ok(version.to_owned())
}

fn binary_path(package: &Path) -> Result<PathBuf, CallError> {
    let path = package.join(binary_path_name());
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| {
        error(
            CallCode::Unavailable,
            "[MC_BEDROCK_EXECUTABLE_INVALID] 基岩版服务端程序缺失或无法读取属性；未发布，请核对归档和权限后重试",
        )
    })?;
    if !metadata.is_file() || paths::redirected(&metadata) {
        return Err(error(
            CallCode::InvalidArgument,
            "[MC_BEDROCK_EXECUTABLE_INVALID] 基岩版服务端程序不是普通文件；未发布，请核对官方归档后重试",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(error(
                CallCode::Unavailable,
                "[MC_BEDROCK_EXECUTABLE_INVALID] Linux 基岩版服务端程序缺少可执行位；未发布，请核对官方归档和文件系统权限后重试",
            ));
        }
    }
    Ok(path)
}

fn binary_path_name() -> &'static str {
    if cfg!(windows) {
        "bedrock_server.exe"
    } else {
        "bedrock_server"
    }
}

fn launch_command(target: &Path) -> (PathBuf, Vec<String>) {
    #[cfg(windows)]
    {
        (target.join(binary_path_name()), Vec::new())
    }
    #[cfg(target_os = "linux")]
    {
        (
            PathBuf::from("/usr/bin/env"),
            vec![
                "LD_LIBRARY_PATH=.".into(),
                target.join(binary_path_name()).display().to_string(),
            ],
        )
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        (target.join(binary_path_name()), Vec::new())
    }
}

fn write_properties(
    path: &Path,
    settings: &crate::model::BedrockSettings,
) -> Result<(), CallError> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && (!meta.is_file() || paths::redirected(&meta))
    {
        return Err(error(
            CallCode::InvalidArgument,
            "Bedrock server.properties 不是普通文件；拒绝替换",
        ));
    }
    if path.exists() {
        std::fs::remove_file(path).map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("替换 Bedrock server.properties 失败：{cause}"),
            )
        })?;
    }
    let contents = format!(
        "server-name={}\ngamemode={}\ndifficulty={}\nallow-cheats={}\nmax-players={}\nonline-mode={}\nallow-list={}\nserver-port={}\nserver-portv6={}\ntransport={}\nenable-lan-visibility={}\nlevel-name={}\n",
        settings.server_name,
        settings.gamemode,
        settings.difficulty,
        settings.allow_cheats,
        settings.max_players,
        settings.online_mode,
        settings.allow_list,
        settings.server_port,
        settings.server_port_v6,
        settings.transport,
        settings.enable_lan_visibility,
        settings.level_name,
    );
    let mut file = std::fs::File::create_new(path).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("创建 Bedrock server.properties 失败：{cause}"),
        )
    })?;
    use std::io::Write;
    file.write_all(contents.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("写入 Bedrock server.properties 失败：{cause}"),
            )
        })
}

pub(crate) fn record_view(record: &Record) -> Result<Value, CallError> {
    output(record, None)
}

fn output(record: &Record, reused: Option<bool>) -> Result<Value, CallError> {
    let template = record
        .template
        .as_ref()
        .ok_or_else(|| error(CallCode::Unavailable, "Bedrock 部署记录缺少实例模板"))?;
    let transport = property_value(&record.directory.join("server.properties"), "transport");
    let protocols = match transport.as_deref() {
        Some("nethernet") => json!(["tcp", "udp"]),
        Some("raknet") => json!(["udp"]),
        _ => Value::Null,
    };
    let mut output = json!({
        "status":"deployed",
        "edition":"bedrock",
        "serverVersion":record.minecraft_version,
        "platform":platform_name(),
        "directory":record.directory,
        "executable":record.directory.join(binary_path_name()),
        "serverProperties":record.directory.join("server.properties"),
        "eula":{"accepted":record.eula == Eula::Accepted,"url":LICENSE_URL},
        "ports":{"ipv4":property_port(&record.directory.join("server.properties"), "server-port"),"ipv6":property_port(&record.directory.join("server.properties"), "server-portv6"),"transport":transport,"protocols":protocols},
        "archive":{"url":record.artifact.url,"size":record.notes.get(1).and_then(|n|n.strip_prefix("BDS 归档字节数: ")).and_then(|v|v.parse::<u64>().ok()),"sha1":record.artifact.sha1,"sha256":record.notes.first().and_then(|n|n.strip_prefix("BDS 归档 SHA-256: "))},
        "executableSha256":record.artifact.sha256,
        "instanceTemplate":template,
        "recommendedStopInput":"stop\n",
        "message":"部署完成但没有启动游戏。创建实例后由调用方按需启动；正常停机向当前运行代次发送 stop 加回车。",
    });
    if let Some(reused) = reused {
        output["reused"] = json!(reused);
    }
    Ok(output)
}

fn platform_name() -> &'static str {
    if cfg!(windows) {
        "windows-x86_64"
    } else {
        "linux-x86_64"
    }
}

fn hash_file(path: &Path) -> Result<String, CallError> {
    let mut file = std::fs::File::open(path).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("读取 Bedrock 服务端程序失败：{cause}"),
        )
    })?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let size = file.read(&mut buffer).map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("计算 Bedrock 服务端摘要失败：{cause}"),
            )
        })?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn directory_empty(path: &Path) -> Result<bool, CallError> {
    let entries = std::fs::read_dir(path).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("读取 Bedrock 部署目录失败：{cause}"),
        )
    })?;
    for entry in entries {
        let _entry = entry.map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("读取 Bedrock 部署目录失败：{cause}"),
            )
        })?;
        return Ok(false);
    }
    Ok(true)
}

fn property_port(path: &Path, key: &str) -> Option<u16> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name == key).then(|| value.parse::<u16>().ok()).flatten()
    })
}

fn property_value(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name == key).then(|| value.to_owned())
    })
}

fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // Linux 明确使用 NOREPLACE，避免空目录移除后被并发创建的目标覆盖。
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
        // flags=0 不允许替换并发创建的目标路径。
        let result = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
        if result == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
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

fn checked(context: &TaskContext) -> Result<(), CallError> {
    if context.is_cancellation_requested() {
        Err(context.complete_cancelled())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn zip_executable_and_data_permissions() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        for mode in [0o755, 0o644] {
            let zip = root.path().join("server.zip");
            let mut writer = ZipWriter::new(fs::File::create(&zip)?);
            for (name, perms) in [(binary_path_name(), mode), ("server.properties", 0o644)] {
                writer.start_file(name, SimpleFileOptions::default().unix_permissions(perms))?;
                writer.write_all(b"test")?;
            }
            writer.finish()?;
            let package = root.path().join(format!("{mode:o}"));
            archive::extract(&zip, Kind::Zip, &package)?;
            let data = package.join("server.properties");
            assert_eq!(fs::read(&data)?, b"test");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(data)?.permissions().mode() & 0o111, 0);
                if mode == 0o644 {
                    let failure = binary_path(&package).unwrap_err();
                    assert!(matches!(failure.code, CallCode::Unavailable));
                    assert!(
                        failure
                            .message
                            .starts_with("[MC_BEDROCK_EXECUTABLE_INVALID] ")
                    );
                    continue;
                }
                let file = fs::metadata(package.join(binary_path_name()))?;
                assert_eq!(file.permissions().mode() & 0o7777, 0o755);
            }
            assert_eq!(
                binary_path(&package).ok(),
                Some(package.join(binary_path_name()))
            );
        }
        Ok(())
    }

    #[test]
    fn archive_failures_are_distinct_and_safe() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let zip = root.path().join("server.zip");
        let mut writer = ZipWriter::new(fs::File::create(&zip)?);
        writer.add_symlink(
            binary_path_name(),
            "../target",
            SimpleFileOptions::default(),
        )?;
        writer.finish()?;
        let package = root.path().join("package");
        let unsafe_entry = archive::extract(&zip, Kind::Zip, &package).unwrap_err();
        assert!(
            archive_error(unsafe_entry)
                .message
                .starts_with("[MC_BEDROCK_ARCHIVE_UNSAFE] ")
        );
        assert!(fs::symlink_metadata(package.join(binary_path_name())).is_err());
        let missing = binary_path(&package).unwrap_err();
        assert!(
            missing
                .message
                .starts_with("[MC_BEDROCK_EXECUTABLE_INVALID] ")
        );
        assert!(!missing.message.contains(&*package.to_string_lossy()));

        // 仅改坏本地头的文件名，不能绕过与中央目录的一致性校验。
        let mut bytes = fs::read(&zip)?;
        bytes[30] ^= 1;
        fs::write(&zip, bytes)?;
        let corrupt = archive::extract(&zip, Kind::Zip, &root.path().join("bad")).unwrap_err();
        assert_eq!(archive_error(corrupt).message, ARCHIVE_FAILED);
        Ok(())
    }

    #[test]
    fn download_failure_redacts_details_without_changing_outcomes() {
        let failed = download_error(error(
            CallCode::ResourceExhausted,
            "https://example.invalid",
        ));
        assert!(matches!(failed.code, CallCode::ResourceExhausted));
        assert_eq!(failed.message, DOWNLOAD_FAILED);
        assert!(!failed.message.contains("https://"));
        for code in [CallCode::Cancelled, CallCode::OutcomeUnknown] {
            let preserved = download_error(error(code, "原回执"));
            assert_eq!(preserved.message, "原回执");
            assert_eq!(
                std::mem::discriminant(&preserved.code),
                std::mem::discriminant(&code)
            );
        }
    }
}
