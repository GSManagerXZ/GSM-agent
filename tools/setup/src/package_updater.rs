//! 独立于 Agent 进程存续的本机更新执行器。

#[cfg(target_os = "linux")]
mod file_bundle;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(windows)]
use windows as os;

use crate::{
    install::{Installation, component_build, running},
    platform::{self, Service},
    state::{self, AGENT, Build, Record},
};
use anyhow::{Context, Result, ensure};
use gsm_release_package::{
    Package, VerifiedPackage, build_public_key,
    maintenance::{
        MAX_HANDOFF_BYTES, REQUEST_DIRECTORY, REQUEST_FILE, UPDATER_FILENAME,
        UPDATER_RESULTS_DIRECTORY, UPDATER_SIGNING_REGISTRATION, UpdateReceipt, UpdateRequest,
        UpdaterSigningRegistration, canonical_task_id,
    },
    policy::{self, require_plugin_mode},
    release_key_id,
};
use serde::{Deserialize, Serialize};
use std::{
    env::consts::{ARCH, OS},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const INTENT: &str = "package-updater-intent.json";
const UPLOADS: &str = "package-uploads";
const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    request: UpdateRequest,
    previous: Record,
    candidate: Build,
    node_id: String,
}

pub(super) fn has_pending(service: &Service) -> Result<bool> {
    if state::regular(&service.management().join(INTENT))? {
        return Ok(true);
    }
    #[cfg(target_os = "linux")]
    if file_bundle::has_pending(service)? {
        return Ok(true);
    }
    if !os::verify_results(service)? {
        return Ok(false);
    }
    let Some(file) = os::open_input(service, REQUEST_DIRECTORY, REQUEST_FILE)? else {
        return Ok(false);
    };
    let request = decode_request(file)?;
    Ok(!already_reported(service, &request)?)
}

pub(super) fn ensure_unclaimed(service: &Service) -> Result<()> {
    ensure!(
        !has_pending(service)?
            && !state::regular(&binary(service))?
            && !state::directory(&results(service))?,
        "未登记目录已有同名远程更新执行器数据，不会接管"
    );
    Ok(())
}

fn binary(service: &Service) -> PathBuf {
    service.management().join(UPDATER_FILENAME)
}

fn results(service: &Service) -> PathBuf {
    service.management().join(UPDATER_RESULTS_DIRECTORY)
}

/// 装机或手动更新运行环境调用，调用方持有安装锁。
pub(super) fn deploy(service: &Service) -> Result<()> {
    let key = build_public_key()?;
    os::verify_management(service)?;
    ensure!(
        !state::regular(&service.management().join(INTENT))?,
        "上次远程更新未收尾"
    );
    let exe = std::env::current_exe()?;
    let mut input = File::open(&exe)?;
    let mut sha = sha2::Sha256::default();
    use sha2::Digest;
    io::copy(&mut input, &mut sha)?;
    let digest = format!("{:x}", sha.finalize());
    os::check_registration(service)?;
    let target = binary(service);
    let exists = os::verify_binary(service, &target)?;
    if !exists || state::verify_digest(&target, &digest).is_err() {
        ensure!(
            !exists || os::verify_results(service)?,
            "存在未登记的同名更新执行器，不会覆盖"
        );
        state::publish_binary(&exe, &target, &digest, exists)?;
    }
    let deployed = (|| -> Result<()> {
        os::register(service)?;
        os::ensure_results(service)?;
        #[cfg(target_os = "linux")]
        file_bundle::deploy(service)?;
        state::write_settings(
            &results(service).join(UPDATER_SIGNING_REGISTRATION),
            &UpdaterSigningRegistration {
                version: 1,
                key_id: release_key_id(&key),
                updater_sha256: digest,
            },
        )?;
        Ok(())
    })();
    if let Err(error) = deployed {
        if !exists {
            // 不把只有部分单元或程序的首装当成已部署；已有部署则保留管理状态供本机恢复。
            let cleanup = uninstall(service);
            if let Err(cleanup) = cleanup {
                return Err(error).context(format!("更新执行器部署失败且未能收尾：{cleanup:#}"));
            }
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn quiesce(service: &Service) -> Result<()> {
    os::quiesce(service)
}

pub(super) fn uninstall(service: &Service) -> Result<()> {
    os::verify_management(service)?;
    ensure!(
        !state::regular(&service.management().join(INTENT))?,
        "远程更新交接未收尾"
    );
    let binary = binary(service);
    let have_binary = os::verify_binary(service, &binary)?;
    let have_results = os::verify_results(service)?;
    if !have_binary && !have_results {
        return Ok(());
    }
    os::unregister(service)?;
    if have_binary {
        state::remove_file(&binary)?;
    }
    if have_results {
        #[cfg(target_os = "linux")]
        file_bundle::remove_policy(service)?;
        let directory = results(service);
        state::remove_file(&directory.join(UPDATER_SIGNING_REGISTRATION))?;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .is_some_and(canonical_task_id)
            {
                state::remove_file(&entry.path())?;
            }
        }
        state::remove_empty_dir(&directory)?;
    }
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let _lock = platform::installation_lock()?;
    let Some(service) = platform::discover()? else {
        return Ok(());
    };
    os::verify_management(&service)?;
    let path = binary(&service);
    ensure!(
        os::verify_binary(&service, &path)?,
        "独立执行器未由安装入口部署"
    );
    ensure!(
        std::env::current_exe()?.canonicalize()? == path.canonicalize()?,
        "仅允许从已登记的执行器运行"
    );
    let installation = Installation::new(service);
    if !recover_locked(&installation)? {
        process_request_locked(&installation)?;
    }
    #[cfg(target_os = "linux")]
    file_bundle::refresh_policy(&installation.service)?;
    Ok(())
}

/// 本机菜单可对账未到执行器的交接，复用原安装身份和包字节核验。
pub(super) fn process_request_locked(installation: &Installation) -> Result<()> {
    os::verify_management(&installation.service)?;
    // 安装未提交或执行器部署未完成，不能消费交接。
    if !os::verify_results(&installation.service)? {
        return Ok(());
    }
    let intent_path = installation.service.management().join(INTENT);
    let Some(file) = os::open_input(&installation.service, REQUEST_DIRECTORY, REQUEST_FILE)? else {
        return Ok(());
    };
    let request = decode_request(file)?;
    if already_reported(&installation.service, &request)? {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if request.file_bundle.is_some() {
        return file_bundle::process(installation, request);
    }
    if let Err(error) = require_plugin_mode(&installation.service.state()) {
        eprintln!("远程更新未执行：{error:#}");
        return publish_receipt(
            &installation.service,
            &request,
            receipt(
                &request,
                false,
                false,
                Some(
                    if policy::agent_offline_only(&installation.service.state()).unwrap_or(false) {
                        policy::OFFLINE_UPDATE_REQUIRED.into()
                    } else {
                        "无法核实标准部署策略；请从本机安装入口检查".into()
                    },
                ),
            ),
        );
    }
    let (intent, package) = match prepare(installation, &request) {
        Ok(prepared) => prepared,
        Err(error) => {
            // 请求中的路径、文件内容与密钥不出现在回执；保留可排查的固定中文原因。
            eprintln!("远程更新预检失败：{error}");
            return publish_receipt(
                &installation.service,
                &request,
                receipt(
                    &request,
                    false,
                    false,
                    Some(
                        "远程更新预检未通过：请核对受信所有者签名、包摘要、目标平台及原 Agent 状态"
                            .into(),
                    ),
                ),
            );
        }
    };
    persist(&intent_path, &intent, false)?;
    let outcome = installation.apply_agent_update_locked(&package, &request, &intent.node_id);
    if let Err(error) = &outcome {
        eprintln!("远程 Agent 更新失败：{error}");
    }
    let mut result = reconcile(&installation, &intent, outcome.is_ok())?;
    if !result.applied && outcome.is_err() {
        result.reason = Some(if result.rolled_back {
            "更新失败，已验证原 Agent 恢复".into()
        } else {
            "更新未应用，请核对候选 Agent 兼容性及本机安装状态".into()
        });
    }
    publish_receipt(&installation.service, &request, result)?;
    remove_intent(&intent_path)
}

/// 已持有本机安装锁。即使 Agent 无法重新启动，也可从本机菜单按同一意图收尾。
pub(super) fn recover_locked(installation: &Installation) -> Result<bool> {
    #[cfg(target_os = "linux")]
    if file_bundle::recover(installation)? {
        return Ok(true);
    }
    let path = installation.service.management().join(INTENT);
    let Some(intent) = state::read::<Intent>(&path)? else {
        return Ok(false);
    };
    intent.request.validate()?;
    // 已写回执但清理意图前中断，直接收尾，不再次执行。
    if !already_reported(&installation.service, &intent.request)? {
        let receipt = reconcile(installation, &intent, false)?;
        publish_receipt(&installation.service, &intent.request, receipt)?;
    }
    remove_intent(&path)?;
    Ok(true)
}

fn decode_request(file: impl Read) -> Result<UpdateRequest> {
    let mut bytes = Vec::new();
    file.take(MAX_HANDOFF_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_HANDOFF_BYTES,
        "更新请求超过大小上限"
    );
    let request: UpdateRequest =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("本机更新请求格式无效"))?;
    request.validate()?;
    Ok(request)
}

fn prepare(
    installation: &Installation,
    request: &UpdateRequest,
) -> Result<(Intent, VerifiedPackage)> {
    ensure!(
        installation.files.transaction()?.is_none(),
        "存在其他未完成的安装事务，须先从安装入口收尾"
    );
    let previous = installation.need_record()?;
    ensure!(
        previous.agent.digest == request.expected_agent_sha256,
        "原 Agent 构建已改变"
    );
    ensure!(
        running(&installation.service.status()?),
        "原 Agent 不在运行，不执行远程更新"
    );
    let health = installation
        .health(&previous.agent)
        .context("无法确认原 Agent 的健康与身份")?;
    ensure!(
        health.boot_id == request.expected_boot_id,
        "原 Agent 启动标识已改变"
    );
    let archive_name = format!("{}.archive", request.upload_id);
    let archive = os::open_input(&installation.service, UPLOADS, &archive_name)?
        .context("封存上传文件不存在")?;
    let (package, candidate) = verify_upload(&installation.service.management(), archive, request)?;
    Ok((
        Intent {
            request: request.clone(),
            previous,
            candidate,
            node_id: health.node_id,
        },
        package,
    ))
}

fn verify_upload(
    controlled: &Path,
    archive: impl Read,
    request: &UpdateRequest,
) -> Result<(VerifiedPackage, Build)> {
    let staging = tempfile::Builder::new()
        .prefix("verified-package-")
        .tempdir_in(controlled)?;
    let path = staging.path().join("package.archive");
    let mut copy = File::create_new(&path)?;
    ensure!(
        io::copy(&mut archive.take(MAX_ARCHIVE_BYTES + 1), &mut copy)? <= MAX_ARCHIVE_BYTES,
        "压缩包超过大小上限"
    );
    drop(copy);
    let package = Package::open_verified_for(&path, OS, ARCH, &[build_public_key()?])
        .context("原包未通过独立更新器的受信签名或目标核验")?;
    ensure!(
        package.fingerprint() == request.archive_sha256,
        "封存包与请求摘要不符"
    );
    let component = package
        .manifest()
        .components
        .iter()
        .find(|component| component.id == AGENT && component.kind == "agent")
        .context("包未提供 Agent 组件")?;
    package.verify_payloads()?;
    let candidate = component_build(component)?;
    Ok((package, candidate))
}

fn reconcile(
    installation: &Installation,
    intent: &Intent,
    completed: bool,
) -> Result<UpdateReceipt> {
    let request = &intent.request;
    let tx = installation.files.transaction()?;
    if let Some(tx) = &tx {
        ensure!(
            tx.old.as_ref() == Some(&intent.previous)
                && tx.next.agent == intent.candidate
                && !tx.plugin_change
                && !tx.client_change
                && tx.was_running
                && tx.node_id.as_deref() == Some(intent.node_id.as_str()),
            "现存安装事务不匹配本次交接，不盲目恢复"
        );
        installation
            .recover_locked()
            .context("无法自动恢复安装事务；请从本机入口恢复")?;
    }
    let current = installation.need_record()?;
    let committed = committed_record(&current, intent, completed)?;
    if matches!(
        installation.service.status()?,
        crate::platform::Status::Stopped | crate::platform::Status::Failed(_)
    ) {
        // 这是已锁定、原先运行中的安装；崩溃后只启动已提交或已恢复的那份构建。
        installation.files.verify_build(AGENT, &current.agent)?;
        installation.service.start()?;
    }
    let health = installation
        .wait_ready(&current.agent)
        .context("无法确认更新后的实际节点状态")?;
    ensure!(health.node_id == intent.node_id, "节点身份与交接不符");
    if committed {
        ensure!(
            intent.candidate == intent.previous.agent || health.boot_id != request.expected_boot_id,
            "尚未确认候选 Agent 已重新启动"
        );
        return Ok(receipt(request, true, false, None));
    }
    let rolled_back = tx.is_some_and(|tx| tx.applying);
    Ok(receipt(
        request,
        false,
        rolled_back,
        Some(
            if rolled_back {
                "更新未提交，已确认原 Agent 恢复"
            } else {
                "更新未提交；未自动重放"
            }
            .into(),
        ),
    ))
}

fn committed_record(current: &Record, intent: &Intent, completed: bool) -> Result<bool> {
    let previous = &intent.previous;
    if current == previous {
        return Ok(completed && current.agent == intent.candidate);
    }
    ensure!(
        previous.revision.checked_add(1) == Some(current.revision)
            && current.format == previous.format
            && current.client == previous.client
            && current.agent == intent.candidate
            && current.agent != previous.agent,
        "已安装状态与交接记录不符，不盲目重放"
    );
    Ok(true)
}

fn receipt(
    request: &UpdateRequest,
    applied: bool,
    rolled_back: bool,
    reason: Option<String>,
) -> UpdateReceipt {
    UpdateReceipt {
        task_id: request.task_id.clone(),
        archive_sha256: request.archive_sha256.clone(),
        applied,
        rolled_back,
        reason,
        file_bundle: None,
    }
}

fn result_path(service: &Service, request: &UpdateRequest) -> PathBuf {
    results(service).join(format!("{}.json", request.task_id))
}

fn already_reported(service: &Service, request: &UpdateRequest) -> Result<bool> {
    let Some(result) = state::read::<UpdateReceipt>(&result_path(service, request))? else {
        return Ok(false);
    };
    ensure!(result.matches(request), "已有更新回执与本次请求摘要不符");
    Ok(true)
}

fn publish_receipt(
    service: &Service,
    request: &UpdateRequest,
    result: UpdateReceipt,
) -> Result<()> {
    ensure!(result.matches(request), "更新回执与交接不符");
    ensure!(os::verify_results(service)?, "受保护的更新回执目录不可用");
    persist(&result_path(service, request), &result, true)
}

fn persist(path: &Path, value: &impl Serialize, publish: bool) -> Result<()> {
    let parent = path.parent().context("更新记录缺少父目录")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(if publish {
                0o644
            } else {
                0o600
            }))?;
    }
    #[cfg(not(unix))]
    let _ = publish;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    sync(parent)
}

fn remove_intent(path: &Path) -> Result<()> {
    state::remove_file(path)?;
    sync(path.parent().context("更新记录缺少父目录")?)
}

fn sync(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> UpdateRequest {
        UpdateRequest {
            task_id: "00000000-0000-4000-8000-000000000001".into(),
            upload_id: "ab".repeat(16),
            archive_sha256: "11".repeat(32),
            component_ids: vec![AGENT.into()],
            expected_agent_sha256: "22".repeat(32),
            expected_boot_id: "00000000-0000-4000-8000-000000000002".into(),
            file_bundle: None,
        }
    }

    #[test]
    fn only_a_bounded_agent_handoff_is_accepted() -> Result<()> {
        let request = request();
        assert_eq!(decode_request(&*serde_json::to_vec(&request)?)?, request);
        let mut bad = serde_json::to_value(&request)?;
        bad["uploadId"] = serde_json::json!("../outside");
        assert!(decode_request(&*serde_json::to_vec(&bad)?).is_err());
        let mut bad = serde_json::to_value(&request)?;
        bad["componentIds"] = serde_json::json!([AGENT, "another.plugin"]);
        assert!(decode_request(&*serde_json::to_vec(&bad)?).is_err());
        let mut bad = serde_json::to_value(&request)?;
        bad["command"] = serde_json::json!("arbitrary");
        assert!(decode_request(&*serde_json::to_vec(&bad)?).is_err());
        assert!(decode_request(&vec![b' '; MAX_HANDOFF_BYTES as usize + 1][..]).is_err());
        Ok(())
    }

    #[test]
    fn recovery_only_accepts_exact_old_or_committed_record() -> Result<()> {
        let request = request();
        let previous = Record {
            format: 1,
            revision: 7,
            agent: Build {
                version: "0.8.0".into(),
                digest: request.expected_agent_sha256.clone(),
            },
            client: None,
        };
        let candidate = Build {
            version: "0.8.1".into(),
            digest: "33".repeat(32),
        };
        let intent = Intent {
            request,
            previous: previous.clone(),
            candidate: candidate.clone(),
            node_id: "original".into(),
        };
        assert!(!committed_record(&previous, &intent, false)?);
        assert!(!committed_record(&previous, &intent, true)?);
        let next = Record {
            revision: 8,
            agent: candidate,
            ..previous
        };
        assert!(committed_record(&next, &intent, false)?);
        let mut foreign = next.clone();
        foreign.revision += 1;
        assert!(committed_record(&foreign, &intent, false).is_err());
        foreign = next;
        foreign.client = Some(intent.previous.agent.clone());
        assert!(committed_record(&foreign, &intent, false).is_err());
        Ok(())
    }

    #[test]
    fn receipt_is_immutable_and_bound_to_the_original_archive() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("result.json");
        let mut request = request();
        let applied = receipt(&request, true, false, None);
        let rejected = receipt(&request, false, false, Some("未应用".into()));
        persist(&path, &applied, true)?;
        assert!(persist(&path, &rejected, true).is_err());
        let current = state::read::<UpdateReceipt>(&path)?.unwrap();
        assert!(current.matches(&request) && current.applied);
        request.archive_sha256 = "44".repeat(32);
        assert!(!current.matches(&request));
        Ok(())
    }
}
