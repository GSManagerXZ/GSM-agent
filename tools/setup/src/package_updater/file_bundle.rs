//! 已授权 Linux 节点的固定文件组合事务；只有本安装器在同一安装锁下修改启动门闩和执行器。
use super::*;
use crate::platform::{file_bundle_gate_supported, file_bundle_hold, file_manager};
use gsm_release_package::maintenance::{
    FILE_BUNDLE, FILE_BUNDLE_POLICY, FILE_BUNDLE_UNRESOLVED, FileBundleBaseline, FileBundleOutcome,
    FileBundlePolicy, FileBundleResult, FileBundleUnresolved, canonical_node_id,
    configured_file_digests, file_bundle,
};
use serde_json::Value;
use std::os::unix::fs::OpenOptionsExt;

const JOURNAL: &str = "file-bundle-intent-v1.json";
const BACKUP: &str = "file-bundle-executor.old";
const RESTORE: &str = "file-bundle-restore.json";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Phase {
    Quiescing,
    Applying,
    CandidateOnDisk,
    Restoring,
    OriginalOnDisk,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleIntent {
    request: UpdateRequest,
    record: Record,
    node_id: String,
    candidate_plugin: String,
    candidate_executor: String,
    phase: Phase,
    original_plugin: Option<Value>,
}

fn configured() -> Result<Vec<String>> {
    configured_file_digests(option_env!("GSM_TRUSTED_FILE_BUNDLE_SHA256").unwrap_or_default())
}

pub(super) fn has_pending(service: &Service) -> Result<bool> {
    state::regular(&service.management().join(JOURNAL))
}

pub(super) fn deploy(service: &Service) -> Result<()> {
    ensure!(
        !has_pending(service)?,
        "上次文件组合事务未收尾，未更新维护能力"
    );
    let enabled = cfg!(target_arch = "x86_64") && !configured()?.is_empty();
    remove_policy(service)?;
    if enabled || file_bundle_gate_supported(service)? {
        platform::deploy_file_bundle_gate(service, enabled)?;
    }
    refresh_policy(service)
}

pub(super) fn remove_policy(service: &Service) -> Result<()> {
    state::remove_file(&results(service).join(FILE_BUNDLE_POLICY))?;
    sync(&results(service))
}

pub(super) fn refresh_policy(service: &Service) -> Result<()> {
    let archives = configured()?;
    // 授权未完成属于正常状态；不宣告能力，也不影响普通发行包更新。
    let ready = (|| -> Result<FileBundlePolicy> {
        ensure!(
            cfg!(target_arch = "x86_64")
                && !archives.is_empty()
                && !has_pending(service)?
                && file_bundle_gate_supported(service)?,
            "未配置受管文件组合维护"
        );
        let program = binary(service);
        ensure!(os::verify_binary(service, &program)?, "更新器未部署");
        let updater_sha256 = state::file_digest(&program)?;
        ensure!(
            state::file_digest(&std::env::current_exe()?)? == updater_sha256,
            "维护工具与已部署的更新器并非同一构建"
        );
        os::verify_registration(service)?;
        let node = file_manager::node(&service.state())?;
        let (executor_sha256, generation) =
            file_manager::bound_build(&node, file_manager::service_peer()?, true)?;
        let policy = FileBundlePolicy {
            trusted_archive_sha256: archives,
            updater_sha256,
            node_id: node,
            executor_sha256,
            generation,
        };
        policy.validate()?;
        Ok(policy)
    })();
    match ready {
        Ok(policy) => state::write_settings(&results(service).join(FILE_BUNDLE_POLICY), &policy),
        Err(_) => remove_policy(service),
    }
}

pub(super) fn process(installation: &Installation, request: UpdateRequest) -> Result<()> {
    let service = &installation.service;
    let prepared = prepare(installation, request.clone());
    let (mut intent, raw) = match prepared {
        Ok(value) => value,
        Err(error) => {
            eprintln!("文件组合预检失败：{error:#}");
            return report(service, &request, FileBundleOutcome::NoChange, false);
        }
    };
    let original = baseline(&intent)?;
    if original.plugin_sha256 == intent.candidate_plugin
        && original.executor_sha256 == intent.candidate_executor
    {
        let verified = (|| -> Result<()> {
            check_online_identity(installation, &intent, false)?;
            let node = bound_node(service, &intent.node_id)?;
            file_manager::verify_bundle_executor_features(&node, file_manager::service_peer()?)?;
            verify_executor(service, &intent, true, false)?;
            let current = snapshot(installation, &intent.record.agent)?;
            ensure!(
                matches_plugin(entry(&current)?, original)?,
                "两项相同校验期间插件已变更"
            );
            Ok(())
        })();
        if let Err(error) = verified {
            eprintln!("组合无需更新验收失败：{error:#}");
            return report(service, &request, FileBundleOutcome::NoChange, false);
        }
        return report(service, &request, FileBundleOutcome::AlreadyCurrent, false);
    }
    persist(&service.management().join(JOURNAL), &intent, false)?;
    sync(&service.management())?;
    if let Err(error) = apply(installation, &mut intent, &raw) {
        eprintln!("文件组合切换失败，按原事务核对：{error:#}");
    }
    // 即使写入阶段记录后目录刷新失败，也只相信重新读取的受保护日志。
    recover(installation)?;
    Ok(())
}

fn prepare(
    installation: &Installation,
    request: UpdateRequest,
) -> Result<(BundleIntent, gsm_release_package::Staged)> {
    let service = &installation.service;
    let original = request
        .file_bundle
        .as_ref()
        .context("缺少文件组合原状态绑定")?;
    ensure!(
        configured()?.contains(&request.archive_sha256) && file_bundle_gate_supported(service)?,
        "原归档未在本机受信维护策略中，或未部署服务启动门闩"
    );
    os::verify_registration(service)?;
    ensure!(
        installation.files.transaction()?.is_none(),
        "已有本机安装事务"
    );
    let record = installation.need_record()?;
    ensure!(
        record.agent.digest == request.expected_agent_sha256 && running(&service.status()?),
        "原 Agent 构建已变更或服务未运行"
    );
    let health = installation.health(&record.agent)?;
    ensure!(
        health.boot_id == request.expected_boot_id,
        "原 Agent 已重新启动"
    );
    let (boot, plugins) = installation.plugin_status(&record.agent)?;
    let old = plugins.get(FILE_BUNDLE[0]).context("文件插件未安装")?;
    ensure!(
        boot.as_deref() == Some(health.boot_id.as_str())
            && old.digest == original.plugin_sha256
            && old.enabled == original.plugin_enabled
            && !old.uninstall_pending
            && (!old.enabled || old.ready),
        "原文件插件已变化或不可用"
    );
    let catalog = snapshot(installation, &record.agent)?;
    ensure!(
        matches_plugin(entry(&catalog)?, original)?,
        "原文件插件快照版本已改变"
    );
    let node = bound_node(service, &health.node_id)?;
    let build = file_manager::bound_build(&node, file_manager::service_peer()?, true)?;
    ensure!(
        build.0 == original.executor_sha256 && build.1 == original.generation,
        "原执行器或授权已变更"
    );
    ensure!(
        !state::regular(&service.management().join(BACKUP))?
            && !state::regular(&service.management().join(RESTORE))?,
        "存在非本事务的文件组合恢复资料"
    );

    let archive = os::open_input(service, UPLOADS, &format!("{}.archive", request.upload_id))?
        .context("封存上传文件不存在")?;
    let tmp = tempfile::Builder::new()
        .prefix("file-bundle-verified-")
        .tempdir_in(service.management())?;
    let path = tmp.path().join("original.archive");
    let mut output = File::create_new(&path)?;
    ensure!(
        io::copy(&mut archive.take(MAX_ARCHIVE_BYTES + 1), &mut output)? <= MAX_ARCHIVE_BYTES,
        "原压缩包超过上限"
    );
    drop(output);
    // 先依据由本机安装的可信归档摘要校验私有副本，再以 root 解析归档；不信任上传者自报值。
    state::verify_digest(&path, &request.archive_sha256)?;
    let package = Package::open_pinned_for(&path, OS, ARCH)?;
    ensure!(
        package.fingerprint() == request.archive_sha256 && file_bundle(package.manifest()),
        "原归档不是精确的 Linux x86_64 v2 文件组件组合"
    );
    package.verify_payloads()?;
    package
        .plugin_manifest(FILE_BUNDLE[0])?
        .compatibility(OS, ARCH, &record.agent.version, 1)?;
    let component = |id| {
        package
            .manifest()
            .components
            .iter()
            .find(|c| c.id == id)
            .context("缺少精确载荷")
    };
    let plugin = component(FILE_BUNDLE[0])?;
    let executor = component(FILE_BUNDLE[1])?;
    let candidate_plugin = plugin.package_digest.clone().context("缺少插件构建摘要")?;
    let candidate_executor = executor
        .files
        .first()
        .context("缺少执行器摘要")?
        .sha256
        .clone();
    let raw = package.stage(&FILE_BUNDLE)?;
    ensure!(
        executor.path == "bin/gsm-file-executor" && plugin.path == "plugins/file.manager",
        "文件组件的固定归档入口不匹配"
    );
    Ok((
        BundleIntent {
            request,
            record,
            node_id: health.node_id,
            candidate_plugin,
            candidate_executor,
            phase: Phase::Quiescing,
            original_plugin: None,
        },
        raw,
    ))
}

fn apply(
    installation: &Installation,
    intent: &mut BundleIntent,
    raw: &gsm_release_package::Staged,
) -> Result<()> {
    let service = &installation.service;
    let build = &intent.record.agent;
    let original = baseline(intent)?.clone();
    let node = bound_node(service, &intent.node_id)?;
    let peer = file_manager::service_peer()?;
    let stage = tempfile::Builder::new()
        .prefix("file-bundle-worker-")
        .tempdir_in(service.management())?;
    service.prepare_staging(stage.path())?;
    let worker = stage.path().join("file.manager");
    fs::create_dir(&worker)?;
    let src = raw.path().join("plugins/file.manager");
    // 原包 stage 已逐文件校验；只给低权 CLI 读取插件候选，不开放 root 解析目录。
    for entry in fs::read_dir(&src)? {
        use std::os::unix::fs::PermissionsExt;
        let entry = entry?;
        ensure!(entry.file_type()?.is_file(), "插件暂存中出现非常规载荷");
        let path = worker.join(entry.file_name());
        fs::copy(entry.path(), &path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    }
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o755))?;
    installation.agent(
        build,
        [
            std::ffi::OsStr::new("plugin"),
            "preflight".as_ref(),
            "--package".as_ref(),
            worker.as_os_str(),
        ],
    )?;
    check_online_identity(installation, intent, false)?;
    file_bundle_hold(service, &intent.request.task_id, true)?;
    installation.stop_checked()?;
    let (boot, plugins) = installation.plugin_status(build)?;
    let old = plugins
        .get(FILE_BUNDLE[0])
        .context("停机后文件插件不存在")?;
    ensure!(
        boot.is_none()
            && old.digest == original.plugin_sha256
            && old.enabled == original.plugin_enabled
            && !old.uninstall_pending,
        "停机前插件状态已改变，未应用候选"
    );
    let before = snapshot(installation, build)?;
    let old_entry = entry(&before)?.clone();
    ensure!(
        matches_plugin(&old_entry, &original)?,
        "离线快照不属于原文件构建"
    );
    let current = file_manager::bound_build(&node, peer, true)?;
    ensure!(
        current
            == (
                original.executor_sha256.clone(),
                original.generation.clone()
            ),
        "离线预检发现执行器或授权变化"
    );
    file_manager::backup_bound_build(
        &node,
        &service.management().join(BACKUP),
        &original.executor_sha256,
    )?;
    intent.original_plugin = Some(old_entry);
    set_phase(service, intent, Phase::Applying)?;

    installation.agent(
        &intent.record.agent,
        [
            std::ffi::OsStr::new("plugin"),
            "apply".as_ref(),
            "--package".as_ref(),
            worker.as_os_str(),
        ],
    )?;
    verify_catalog(installation, intent, true)?;
    sync_node(service)?;
    file_manager::replace_bundle_executor(
        &node,
        peer,
        &original.generation,
        &original.executor_sha256,
        &raw.path().join("bin/gsm-file-executor"),
        &intent.candidate_executor,
        true,
    )?;
    verify_executor(service, intent, true, true)?;
    set_phase(service, intent, Phase::CandidateOnDisk)
}

pub(super) fn recover(installation: &Installation) -> Result<bool> {
    let service = &installation.service;
    let Some(mut intent) = state::read::<BundleIntent>(&service.management().join(JOURNAL))? else {
        return Ok(false);
    };
    intent.request.validate()?;
    baseline(&intent)?;
    if already_reported(service, &intent.request)? {
        return cleanup(service).map(|()| true);
    }
    let outcome = recover_intent(installation, &mut intent);
    if outcome.is_err() && !already_reported(service, &intent.request)? {
        let marker = FileBundleUnresolved {
            task_id: intent.request.task_id.clone(),
            archive_sha256: intent.request.archive_sha256.clone(),
        };
        ensure!(os::verify_results(service)?, "文件组合回执目录不可用");
        state::write_settings(&results(service).join(FILE_BUNDLE_UNRESOLVED), &marker)?;
        sync(&results(service))?;
    }
    outcome.map(|()| true)
}

fn recover_intent(installation: &Installation, intent: &mut BundleIntent) -> Result<()> {
    let service = &installation.service;
    ensure!(
        installation.files.transaction()?.is_none() && installation.need_record()? == intent.record,
        "安装记录与原文件组合事务不符，保留恢复资料且不重放"
    );
    installation
        .files
        .verify_build(AGENT, &intent.record.agent)?;
    let outcome = match intent.phase {
        Phase::Quiescing => {
            // 无任何组件写入。合法并发修改发生在停机前时，不把它强制覆盖成预览时状态。
            let restarted = reopen(installation, &intent)?;
            (FileBundleOutcome::NoChange, restarted)
        }
        Phase::CandidateOnDisk => {
            let validation = (|| {
                verify_catalog(installation, &intent, true)?;
                verify_executor(service, &intent, true, true)?;
                ensure!(
                    reopen(installation, &intent)?,
                    "未确认原 Agent 构建已重新启动"
                );
                verify_live_plugin(installation, &intent, true)
            })();
            if let Err(error) = validation {
                eprintln!("候选组合验收未完成，恢复原两项：{error:#}");
                restore(installation, intent)?;
                confirm_restored(installation, intent)?
            } else {
                (FileBundleOutcome::Applied, true)
            }
        }
        Phase::Applying | Phase::Restoring => {
            restore(installation, intent)?;
            confirm_restored(installation, intent)?
        }
        Phase::OriginalOnDisk => confirm_restored(installation, intent)?,
    };
    report(service, &intent.request, outcome.0, outcome.1)?;
    cleanup(service)
}

fn restore(installation: &Installation, intent: &mut BundleIntent) -> Result<()> {
    let service = &installation.service;
    let original = baseline(intent)?.clone();
    let node = bound_node(service, &intent.node_id)?;
    let peer = file_manager::service_peer()?;
    set_phase(service, intent, Phase::Restoring)?;
    file_bundle_hold(service, &intent.request.task_id, true)?;
    installation.stop_checked()?;
    let old = intent
        .original_plugin
        .as_ref()
        .context("缺少原插件的受保护快照")?;
    let mut current = snapshot(installation, &intent.record.agent)?;
    let restore_plugin = restore_selection(&mut current, old, &intent.candidate_plugin)?;
    let now = file_manager::bound_build(&node, peer, false)?;
    ensure!(
        now.1 == original.generation
            && (now.0 == original.executor_sha256 || now.0 == intent.candidate_executor),
        "执行器或授权不是原事务记录的状态，不做覆盖"
    );
    let backup = service.management().join(BACKUP);
    state::verify_digest(&backup, &original.executor_sha256)?;
    if restore_plugin {
        let path = service.management().join(RESTORE);
        state::write_settings(&path, &current)?;
        installation.agent(
            &intent.record.agent,
            [
                std::ffi::OsStr::new("plugin"),
                "restore".as_ref(),
                path.as_os_str(),
            ],
        )?;
    }
    verify_catalog(installation, intent, false)?;
    sync_node(service)?;
    file_manager::replace_bundle_executor(
        &node,
        peer,
        &original.generation,
        &now.0,
        &backup,
        &original.executor_sha256,
        false,
    )?;
    verify_executor(service, intent, false, true)?;
    set_phase(service, intent, Phase::OriginalOnDisk)
}

fn confirm_restored(
    installation: &Installation,
    intent: &BundleIntent,
) -> Result<(FileBundleOutcome, bool)> {
    verify_catalog(installation, intent, false)?;
    verify_executor(&installation.service, intent, false, true)?;
    let restarted = reopen(installation, intent)?;
    verify_live_plugin(installation, intent, false)?;
    Ok((FileBundleOutcome::RolledBack, restarted))
}

fn set_phase(service: &Service, intent: &mut BundleIntent, phase: Phase) -> Result<()> {
    intent.phase = phase;
    state::write(&service.management().join(JOURNAL), intent)?;
    sync(&service.management())
}

fn cleanup(service: &Service) -> Result<()> {
    remove_intent(&results(service).join(FILE_BUNDLE_UNRESOLVED))?;
    for path in [RESTORE, BACKUP, JOURNAL] {
        remove_intent(&service.management().join(path))?;
    }
    Ok(())
}

fn baseline(intent: &BundleIntent) -> Result<&FileBundleBaseline> {
    intent
        .request
        .file_bundle
        .as_ref()
        .context("持久事务缺少原状态绑定")
}

fn bound_node(service: &Service, expected: &str) -> Result<String> {
    let normalized = expected.to_ascii_lowercase();
    ensure!(canonical_node_id(&normalized), "原节点身份格式错误");
    let node = file_manager::node(&service.state())?;
    ensure!(normalized == node, "执行器登记不属于原节点");
    Ok(node)
}

fn reopen(installation: &Installation, intent: &BundleIntent) -> Result<bool> {
    let service = &installation.service;
    bound_node(service, &intent.node_id)?;
    file_bundle_hold(service, &intent.request.task_id, false)?;
    if !running(&service.status()?) {
        service.start()?;
    }
    check_online_identity(installation, intent, true)
}

fn check_online_identity(
    installation: &Installation,
    intent: &BundleIntent,
    wait: bool,
) -> Result<bool> {
    let health = if wait {
        installation.wait_ready(&intent.record.agent)?
    } else {
        installation.health(&intent.record.agent)?
    };
    ensure!(health.node_id == intent.node_id, "恢复后并非原节点身份");
    let restarted = health.boot_id != intent.request.expected_boot_id;
    ensure!(wait || !restarted, "原 Agent 启动标识已改变");
    Ok(restarted)
}

fn snapshot(installation: &Installation, build: &Build) -> Result<Value> {
    let data = installation.agent(
        build,
        ["plugin", "snapshot", "-", "--verify-id", FILE_BUNDLE[0]],
    )?;
    ensure!(data.len() <= 8 * 1024 * 1024, "插件快照超过大小限制");
    Ok(serde_json::from_slice(&data)?)
}

fn entry(snapshot: &Value) -> Result<&Value> {
    snapshot
        .get("plugins")
        .and_then(|p| p.get(FILE_BUNDLE[0]))
        .context("缺少文件插件快照")
}

fn digest(entry: &Value) -> Result<&str> {
    entry
        .get("active")
        .and_then(|p| p.get("digest"))
        .and_then(Value::as_str)
        .filter(|s| state::valid_digest(s))
        .context("文件插件快照没有规范构建摘要")
}

fn matches_plugin(entry: &Value, baseline: &FileBundleBaseline) -> Result<bool> {
    Ok(digest(entry)? == baseline.plugin_sha256
        && entry
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            == baseline.plugin_enabled
        && entry.get("uninstallPending").is_none())
}

fn is_candidate(current: &Value, old: &Value, expected: &str) -> Result<bool> {
    if digest(old)? == expected {
        return Ok(current == old);
    }
    Ok(digest(current)? == expected
        && current.get("previous") == old.get("active")
        && current.get("enabled") == old.get("enabled")
        && current.get("uninstallPending").is_none())
}

fn restore_selection(snapshot: &mut Value, old: &Value, candidate: &str) -> Result<bool> {
    let target = snapshot
        .get_mut("plugins")
        .and_then(|p| p.get_mut(FILE_BUNDLE[0]))
        .context("未找到原文件插件，拒绝替换并发状态")?;
    if target == old {
        return Ok(false);
    }
    // 只恢复本项。第三个构建或启停冲突保留现场，其他插件始终使用新读出的快照。
    ensure!(
        is_candidate(target, old, candidate)?,
        "文件插件不是原事务的原项或候选项"
    );
    *target = old.clone();
    Ok(true)
}

fn verify_catalog(
    installation: &Installation,
    intent: &BundleIntent,
    candidate: bool,
) -> Result<()> {
    let old = intent.original_plugin.as_ref().context("缺少原插件快照")?;
    let current = snapshot(installation, &intent.record.agent)?;
    let current = entry(&current)?;
    ensure!(
        if candidate {
            is_candidate(current, old, &intent.candidate_plugin)?
        } else {
            current == old
        },
        "未核实文件插件已返回事务所需构建"
    );
    Ok(())
}

fn verify_live_plugin(
    installation: &Installation,
    intent: &BundleIntent,
    candidate: bool,
) -> Result<()> {
    let (boot, plugins) = installation.plugin_status(&intent.record.agent)?;
    let health = installation.health(&intent.record.agent)?;
    let item = plugins
        .get(FILE_BUNDLE[0])
        .context("服务恢复后未找到文件插件")?;
    let expected = if candidate {
        &intent.candidate_plugin
    } else {
        &baseline(intent)?.plugin_sha256
    };
    let enabled = baseline(intent)?.plugin_enabled;
    ensure!(
        boot.as_deref() == Some(health.boot_id.as_str())
            && health.node_id == intent.node_id
            && item.digest == *expected
            && !item.uninstall_pending
            && item.enabled == enabled
            && item.ready == enabled
            && item.stopping_generations.is_empty(),
        "Agent 未确认所选文件插件的实际状态"
    );
    Ok(())
}

fn verify_executor(
    service: &Service,
    intent: &BundleIntent,
    candidate: bool,
    ready: bool,
) -> Result<()> {
    let baseline = baseline(intent)?;
    let node = bound_node(service, &intent.node_id)?;
    let peer = file_manager::service_peer()?;
    let current = file_manager::bound_build(&node, peer, false)?;
    let expected = if candidate {
        &intent.candidate_executor
    } else {
        &baseline.executor_sha256
    };
    ensure!(
        current.0 == *expected && current.1 == baseline.generation,
        "实际执行器摘要或授权代次不符"
    );
    if ready {
        file_manager::set_running(&node, peer, true)?;
        if candidate {
            file_manager::verify_bundle_executor_features(&node, peer)?;
        } else {
            file_manager::bound_build(&node, peer, true)?;
        }
    }
    Ok(())
}

fn sync_node(service: &Service) -> Result<()> {
    use std::os::fd::AsRawFd;
    let fd = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(service.state())?;
    ensure!(
        unsafe { libc::syncfs(fd.as_raw_fd()) } == 0,
        "无法持久化节点插件目录：{}",
        io::Error::last_os_error()
    );
    Ok(())
}

fn report(
    service: &Service,
    request: &UpdateRequest,
    outcome: FileBundleOutcome,
    agent_restarted: bool,
) -> Result<()> {
    let reason = match outcome {
        FileBundleOutcome::Applied | FileBundleOutcome::AlreadyCurrent => None,
        FileBundleOutcome::NoChange => {
            Some("文件组合预检或停机准备未通过，未切换任何组件；请从本机安装入口核对".into())
        }
        FileBundleOutcome::RolledBack => Some("文件组合更新未提交，已核实原两项恢复".into()),
    };
    let mut result = receipt(
        request,
        outcome == FileBundleOutcome::Applied,
        outcome == FileBundleOutcome::RolledBack,
        reason,
    );
    result.file_bundle = Some(FileBundleResult {
        outcome,
        agent_restarted,
    });
    publish_receipt(service, request, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_original_or_expected_selection_is_recoverable() -> Result<()> {
        let old = json!({"active":{"digest":"a".repeat(64)}, "previous":null, "enabled":false});
        let candidate_digest = "b".repeat(64);
        let item = json!({"active":{"digest":candidate_digest}, "previous":old["active"], "enabled":false});
        assert!(is_candidate(&item, &old, &candidate_digest)?);
        assert!(is_candidate(&old, &old, &"a".repeat(64))?);
        let mut foreign = item.clone();
        foreign["enabled"] = true.into();
        assert!(!is_candidate(&foreign, &old, &candidate_digest)?);
        foreign = item.clone();
        foreign["previous"] = Value::Null;
        assert!(!is_candidate(&foreign, &old, &candidate_digest)?);

        let unrelated = json!({"newlyInstalled":true});
        let mut snapshot = json!({"plugins":{"file.manager":item,"demo.echo":unrelated}});
        assert!(restore_selection(&mut snapshot, &old, &candidate_digest)?);
        assert_eq!(snapshot["plugins"]["file.manager"], old);
        assert_eq!(snapshot["plugins"]["demo.echo"], unrelated);
        assert!(!restore_selection(&mut snapshot, &old, &candidate_digest)?);
        snapshot["plugins"]["file.manager"] = foreign;
        let unmodified = snapshot.clone();
        assert!(restore_selection(&mut snapshot, &old, &candidate_digest).is_err());
        assert_eq!(snapshot, unmodified);
        Ok(())
    }

    #[test]
    fn original_release_archive_has_the_exact_composition_and_verified_payloads() -> Result<()> {
        let Some(path) = std::env::var_os("GSM_TEST_FILE_BUNDLE_ARCHIVE") else {
            return Ok(());
        };
        let archive = Package::open_pinned_for(Path::new(&path), "linux", "x86_64")?;
        assert!(file_bundle(archive.manifest()));
        archive.verify_payloads()?;
        let stage = archive.stage(&FILE_BUNDLE)?;
        assert!(
            stage
                .path()
                .join("plugins/file.manager/plugin.json")
                .is_file()
        );
        assert!(stage.path().join("bin/gsm-file-executor").is_file());
        Ok(())
    }
}
