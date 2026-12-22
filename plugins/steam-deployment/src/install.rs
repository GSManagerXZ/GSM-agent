//! 安装锁跨 Worker；读者只看已发布目录，不等待下载或初始化。
use crate::{
    config::{Config, Environment, Snapshot},
    drive,
    host::{self, Tool},
    service::{Result, host_start_error, unavailable},
    storage::Storage,
};
use anyhow::ensure;
use gsm_network_sdk::{NetworkClient, NetworkError, RequestOptions};
use gsm_plugin_sdk::{CallCode, CallError, PluginConfig, TaskContext};
use gsm_steam_maintenance::protocol::Stage;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Cursor, Read},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

#[cfg(windows)]
const URL: &str = "https://steamcdn-a.akamaihd.net/client/installer/steamcmd.zip";
#[cfg(target_os = "linux")]
const URL: &str = "https://steamcdn-a.akamaihd.net/client/installer/steamcmd_linux.tar.gz";
const ARCHIVE_LIMIT: usize = 16 << 20;
const EXE_LIMIT: u64 = 32 << 20;

async fn download(context: &TaskContext) -> std::result::Result<Vec<u8>, NetworkError> {
    // request 不自动跟随下载重定向，入口和最终来源均由插件固定。
    let request = RequestOptions::new(URL, concat!("GSManager/", env!("CARGO_PKG_VERSION")));
    let (mut sender, receiver) = NetworkClient::new(context)
        .request_stream(request, "GET", false, None)
        .await?;
    sender.finish().await?;
    let mut response = receiver.response().await?;
    if response.head.status != 200 {
        return Err(NetworkError::Status(response.head.status));
    }
    let length = response.head.content_length;
    if length.is_some_and(|len| len > ARCHIVE_LIMIT as u64) {
        return Err(NetworkError::Limit);
    }
    let mut bytes = Vec::new();
    while let Some(data) = response.next_chunk().await? {
        if data.len() > ARCHIVE_LIMIT - bytes.len() {
            return Err(NetworkError::Limit);
        }
        bytes.extend_from_slice(&data);
    }
    if bytes.is_empty() || length.is_some_and(|len| len != bytes.len() as u64) {
        return Err(NetworkError::Integrity("下载为空或长度不一致"));
    }
    Ok(bytes)
}

fn download_error(error: NetworkError) -> CallError {
    let reason = match error {
        NetworkError::Status(status) => format!("官方入口返回 HTTP {status}"),
        NetworkError::Limit => "安装包超过 16 MiB".into(),
        NetworkError::Integrity(_) | NetworkError::Protocol(_) => "响应不完整或长度不符".into(),
        NetworkError::Bridge { code, .. }
            if matches!(
                code.as_str(),
                "missing" | "disabled" | "notReady" | "incompatible"
            ) =>
        {
            "出站联网插件 network.egress 未就绪或不兼容".into()
        }
        _ => "出站联网、TLS 或响应传输失败".into(),
    };
    unavailable(format!(
        "[STEAM_INSTALL_DOWNLOAD] 下载 SteamCMD 失败：{reason}；请检查联网插件与网络后重试"
    ))
}

#[cfg(windows)]
fn extract(archive: Vec<u8>, seed: &Path) -> anyhow::Result<Tool> {
    let mut zip = zip::ZipArchive::new(Cursor::new(archive))?;
    // 官方引导包仅含一个根级程序。不使用包内名称拼路径，也不允许夹带 DLL。
    ensure!(zip.len() == 1, "引导包条目数量错误");
    zip.validate_header_consistency()?;
    let mut file = zip.by_index(0)?;
    let size = file.size();
    ensure!(
        file.name()?.eq_ignore_ascii_case("steamcmd.exe")
            && !file.encrypted()
            && !file.is_dir()
            && !file.is_symlink()
            && matches!(file.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000)
            && (2..=EXE_LIMIT).contains(&size),
        "引导程序名称、类型或大小不符"
    );
    fs::create_dir(seed)?;
    let mut exe = fs::File::create_new(seed.join("steamcmd.exe"))?;
    ensure!(
        io::copy(&mut file.by_ref().take(size + 1), &mut exe)? == size,
        "引导程序长度不符"
    );
    exe.sync_all()?;
    drop(exe);
    Tool::locate(seed, false)
}

#[cfg(target_os = "linux")]
fn extract(archive: Vec<u8>, seed: &Path) -> anyhow::Result<Tool> {
    extract_linux(archive, seed)?;
    Tool::locate(seed, false)
}

#[cfg(any(test, target_os = "linux"))]
fn extract_linux(archive: Vec<u8>, seed: &Path) -> anyhow::Result<()> {
    use std::path::Component;

    // 限制整个展开流（包含 tar 元数据），校验 gzip 尾部后才创建文件。
    let mut expanded = Vec::new();
    flate2::read::GzDecoder::new(Cursor::new(archive))
        .take(2 * EXE_LIMIT + 1)
        .read_to_end(&mut expanded)?;
    ensure!(expanded.len() as u64 <= 2 * EXE_LIMIT, "引导包解压后过大");
    fs::create_dir(seed)?;
    for (index, entry) in tar::Archive::new(expanded.as_slice())
        .entries()?
        .enumerate()
    {
        let mut entry = entry?;
        let name = entry.path()?;
        ensure!(
            index < 256
                && name
                    .components()
                    .all(|part| matches!(part, Component::CurDir | Component::Normal(_))),
            "引导包路径越界或条目过多"
        );
        let destination = seed.join(name.as_ref());
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(destination)?;
            continue;
        }
        let size = entry.size();
        ensure!(
            kind.is_file() && size <= EXE_LIMIT,
            "引导包包含链接、特殊文件或超大文件"
        );
        fs::create_dir_all(destination.parent().expect("引导包文件有父目录"))?;
        let mut file = fs::File::create_new(destination)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if entry.header().mode()? & 0o111 != 0 {
                0o700
            } else {
                0o600
            };
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        ensure!(io::copy(&mut entry, &mut file)? == size, "引导程序长度不符");
        file.sync_all()?;
    }
    Ok(())
}

fn check_cancel(context: &TaskContext) -> Result<()> {
    if context.is_cancellation_requested() {
        return Err(context.complete_cancelled());
    }
    Ok(())
}

async fn probe(tool: &Tool, profile: &Path, bootstrap: bool, context: &TaskContext) -> Result<()> {
    let args = Stage::Probe.args(None, None).expect("探测不需账号和目录");
    let prepared = tokio::task::block_in_place(|| {
        tool.prepare_run(Uuid::new_v4(), profile, args, || {
            context.is_cancellation_requested()
        })
    });
    check_cancel(context)?;
    let mut run = prepared
        .and_then(|p| p.spawn())
        .map(drive::Run::Host)
        .map_err(host_start_error)?;
    match tokio::time::timeout(
        Duration::from_secs(600),
        drive::check_probe(&mut run, context, bootstrap),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(drive::stop(
            &mut run,
            unavailable("SteamCMD 初始化或检测超时，请检查联网后重试"),
        )
        .await),
    }
}

fn step(code: &str, mut failure: CallError) -> CallError {
    if !matches!(failure.code, CallCode::Cancelled | CallCode::OutcomeUnknown) {
        failure.message = format!("[STEAM_INSTALL_{code}] {}", failure.message);
    }
    failure
}

async fn prepare(
    storage: &Storage,
    snapshot: &Snapshot,
    root: &Path,
    context: &TaskContext,
) -> Result<()> {
    drive::phase(context, "downloading").await;
    let archive = tokio::select! {
        biased;
        _ = context.cancelled() => return Err(context.complete_cancelled()),
        result = tokio::time::timeout(Duration::from_secs(120), download(context)) => result
            .map_err(|_| unavailable("[STEAM_INSTALL_DOWNLOAD] 下载 SteamCMD 超时，请检查联网后重试"))?
            .map_err(download_error)?,
    };
    let seed =
        tokio::task::block_in_place(|| extract(archive, &root.join("seed"))).map_err(|e| {
            let reason = e
                .downcast_ref::<io::Error>()
                .and_then(|e| e.raw_os_error())
                .map(|code| format!("写入引导程序失败，系统错误 {code}"))
                .unwrap_or_else(|| "归档损坏或引导程序格式不符".into());
            unavailable(format!(
                "[STEAM_INSTALL_ARCHIVE] {reason}；请检查磁盘、权限和官方安装包后重试"
            ))
        })?;
    let candidate = root.join("candidate");
    let verify = root.join("verify");
    for path in [&candidate, &verify] {
        crate::storage::private_dir(path).map_err(stage_error)?;
    }
    // 首次只在空白私有副本中允许引导程序自更新。第二次用正式策略独立复制并严格探测。
    snapshot.begin()?;
    drive::phase(context, "initializing").await;
    probe(&seed, &candidate, true, context)
        .await
        .map_err(|e| step("INIT", e))?;
    check_cancel(context)?;
    Tool::locate(&candidate, true).map_err(|_| {
        unavailable(format!(
            "[STEAM_INSTALL_INIT] 初始化后缺少有效的 SteamCMD 程序或 {}，请检查网络与磁盘后重试",
            host::LIBRARY
        ))
    })?;
    let disabled = snapshot.settings.disable_steamcmd_self_update;
    let locate = || {
        Tool::locate(&candidate, disabled).map_err(|_| {
            unavailable("[STEAM_INSTALL_VERIFY] 候选 SteamCMD 无法读取，请检查磁盘后重试")
        })
    };
    let tool = locate()?;
    let key = tool
        .probe_key_at(&storage.managed_path())
        .map_err(stage_error)?;
    drive::phase(context, "probing").await;
    probe(&tool, &verify, false, context)
        .await
        .map_err(|e| step("VERIFY", e))?;
    if locate()?
        .probe_key_at(&storage.managed_path())
        .map_err(stage_error)?
        != key
    {
        return Err(unavailable(
            "[STEAM_INSTALL_VERIFY] 探测期间候选文件改变，未发布，请检查后重试",
        ));
    }
    snapshot.check_current()?;
    if !host::missing(snapshot.settings.steamcmd_directory.as_deref()) {
        return Err(unavailable(
            "[STEAM_INSTALL_SOURCE] 原目录已不再明确缺失，未发布，请刷新环境",
        ));
    }
    check_cancel(context)?;
    storage.publish(&candidate, &key).map_err(stage_error)
}

fn stage_error(cause: impl std::fmt::Display) -> CallError {
    unavailable(format!(
        "[STEAM_INSTALL_PUBLISH] 准备或发布 SteamCMD 目录失败：{cause}；请检查磁盘和权限后刷新环境再重试"
    ))
}

pub(crate) async fn run(
    storage: &Storage,
    source: &PluginConfig<Config>,
    input: Environment,
    context: &TaskContext,
) -> Result<Value> {
    check_cancel(context)?;
    if input.runtime.docker() {
        return Err(CallError::invalid(
            "Linux 安装宿主 SteamCMD 需要 runtime: native",
        ));
    }
    let _lock = storage.lock_install().map_err(|e| {
        unavailable(format!(
            "[STEAM_INSTALL_BUSY] 无法独占安装目录：{e}；请核对原任务后刷新环境"
        ))
    })?;
    let snapshot = Snapshot::capture(source, input, storage, true)?;
    let path = snapshot.settings.steamcmd_directory.as_deref();
    if let Some(path) = path.filter(|p| !host::missing(Some(p))) {
        if !snapshot.managed {
            return Err(unavailable(
                "[STEAM_INSTALL_SOURCE] 人工目录已有来源或无法确认缺失，未安装；请刷新环境并检查原目录",
            ));
        }
        let ready = Tool::locate(path, snapshot.settings.disable_steamcmd_self_update)
            .and_then(|tool| tool.probe_key())
            .and_then(|key| storage.probe_matches(&key, snapshot.managed))
            .map_err(|e| {
                unavailable(format!(
                    "[STEAM_INSTALL_SOURCE] 核对现有来源失败：{e}；请检查后重试"
                ))
            })?;
        if !ready {
            return Err(unavailable(
                "[STEAM_INSTALL_SOURCE] 现有来源未通过探测或不可读，未重复安装；请核对目录并重新探测",
            ));
        }
        return Ok(json!({"installed":true,"steamcmdDirectory":path}));
    }
    let target = storage.managed_path();
    let stage = tempfile::Builder::new()
        .prefix(".steamcmd-")
        .tempdir_in(target.parent().expect("受管目录有父目录"))
        .map_err(stage_error)?;
    let result = prepare(storage, &snapshot, stage.path(), context).await;
    if matches!(&result, Err(e) if matches!(e.code, CallCode::OutcomeUnknown)) {
        // 无法确认进程树已停止，不能删除仍在使用的目录；也不再复用该暂存树。
        let _ = stage.keep();
    }
    result?;
    Ok(json!({"installed":true,"steamcmdDirectory":host::tool_path(&target)}))
}

#[cfg(test)]
#[test]
fn linux_archive_is_bounded_and_never_follows_links_or_escapes() -> anyhow::Result<()> {
    use flate2::{Compression, write::GzEncoder};
    for (name, kind, allowed) in [
        ("linux32/steamcmd", tar::EntryType::Regular, true),
        ("../escape", tar::EntryType::Regular, false),
        ("link", tar::EntryType::Symlink, false),
        ("link", tar::EntryType::Link, false),
        ("fifo", tar::EntryType::Fifo, false),
        ("steamcmd.sh", tar::EntryType::Regular, false),
    ] {
        let temp = tempfile::tempdir()?;
        let seed = temp.path().join("seed");
        let mut tar = tar::Builder::new(GzEncoder::new(vec![], Compression::fast()));
        for (path, kind, contents) in [
            (
                "steamcmd.sh",
                tar::EntryType::Regular,
                b"#!/bin/sh".as_slice(),
            ),
            (name, kind, b"\x7fELF".as_slice()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
            header.set_mode(0o6755);
            header.set_entry_type(kind);
            header.set_size(contents.len() as u64);
            header.set_cksum();
            tar.append(&header, contents)?;
        }
        let archive = tar.into_inner()?.finish()?;
        assert_eq!(extract_linux(archive, &seed).is_ok(), allowed, "{name:?}");
        assert!(!temp.path().join("escape").exists());
        if allowed {
            assert_eq!(fs::read(seed.join(name))?, b"\x7fELF");
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(seed.join(name))?.permissions().mode() & 0o7777,
                    0o700
                );
                Tool::locate(&seed, false)?;
                assert!(Tool::locate(&seed, true).is_err());
            }
        }
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn archive_only_supplies_a_single_root_program() {
        for (names, link, ok) in [
            (vec!["steamcmd.exe"], false, true),
            (vec!["steamcmd.exe"], true, false),
            (vec!["steamcmd.exe", "sibling.dll"], false, false),
            (vec!["..\\steamcmd.exe"], false, false),
            (vec!["steamcmd.exe:stream"], false, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for name in names {
                let options = zip::write::SimpleFileOptions::default();
                if link {
                    zip.add_symlink(name, "MZfixture", options).unwrap();
                } else {
                    zip.start_file(name, options).unwrap();
                    zip.write_all(b"MZfixture").unwrap();
                }
            }
            assert_eq!(
                extract(zip.finish().unwrap().into_inner(), &dir.path().join("seed")).is_ok(),
                ok
            );
            assert!(!dir.path().join("steamcmd.exe").exists());
        }
    }

    #[test]
    fn only_confirmed_absence_can_change_sources() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path();
        let storage = Storage::open(dir).unwrap();
        assert!(host::missing(Some(&dir.join("absent"))));
        assert!(!host::missing(Some(&dir.join("absent").join("bad*"))));
        let file = dir.join("not-directory");
        fs::write(&file, b"data").unwrap();
        assert!(!host::missing(Some(&file)));
        let target = storage.managed_path();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("steamcmd.exe"), b"MZfixture").unwrap();
        fs::write(target.join("steam.dll"), b"MZfixture").unwrap();
        assert!(storage.published().is_err());
        fs::write(target.join("windows-probe.txt"), b"a".repeat(64)).unwrap();
        assert!(storage.published().unwrap().is_some());
    }
}
