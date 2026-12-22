mod handoff;
mod uploads;

use crate::{
    VERSION,
    lifecycle::{Runtime, payload_write},
    node::{task_error_status, task_status},
    plugin_release::{StagedPlugins, ordinary_plugin},
    store::valid_identifier,
    tasks::{Claimed, Target},
    worker::InvokeError,
};
use anyhow::{Context, Result, ensure};
use gsm_node_api::{PackageMaintenance, TransferBody, TransferGrant, proto};
use gsm_plugin_sdk::{CallCode, Object, TaskState};
use gsm_release_package::{
    Package, PinnedPackage, SignatureStatus, build_public_key,
    maintenance::{
        FILE_BUNDLE, FileBundleBaseline, FileBundleOutcome, FileBundlePolicy, canonical_task_id,
        file_bundle,
    },
    policy::{PluginPolicy, agent_offline_only, require_plugin_mode},
    release_key_id,
};
use handoff::Handoff;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, OS},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use tonic::Status;
pub(crate) use uploads::MAX_ARCHIVE_BYTES;
use uploads::{Received, Uploads};
use uuid::Uuid;

// 不可能成为安装插件的 ID；维护任务从独立的版本化分派入口领取。
pub(crate) const OWNER: &str = "@package-maintenance";
const PREPARE: &str = "package.prepare";
pub(crate) const APPLY: &str = "package.apply";
const TASK_CONTRACT: &str = "gsm-package-maintenance-v1";
const MAX_SELECTION: usize = 64;
const IMAGE_CORE_ONLY: &str = "容器 Agent 本体仅随镜像更新，请更换镜像后核对节点版本";

pub(crate) fn pending_handoff(state: &Path) -> Option<String> {
    // 无法读取的交接不能证明该任务已移交。
    handoff::pending_request(state)
        .ok()
        .flatten()
        .map(|request| request.task_id)
}

#[derive(Clone)]
pub(crate) struct Packages {
    runtime: Arc<Runtime>,
    uploads: Result<Arc<Uploads>, Arc<str>>,
    endpoint: String,
    handoff: Arc<LocalUpdate>,
}

struct LocalUpdate {
    state: PathBuf,
    node_id: String,
    boot_id: String,
    build: String,
    registered: OnceLock<Handoff>,
}

impl LocalUpdate {
    fn registered(&self) -> Result<Option<&Handoff>> {
        if let Some(handoff) = self.registered.get() {
            return Ok(Some(handoff));
        }
        if let Some(handoff) = Handoff::open(&self.state, self.boot_id.clone(), self.build.clone())?
        {
            let _ = self.registered.set(handoff);
        }
        Ok(self.registered.get())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Preparation {
    upload_id: String,
    archive_sha256: String,
    // 缺字段的旧预览仍可查询，但不能用于新的切换。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signature_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publisher_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unsigned_policy_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_bundle: Option<FileBundlePreview>,
    components: Vec<ComponentPreview>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileBundlePreview {
    boot_id: String,
    baseline: FileBundleBaseline,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ComponentPreview {
    id: String,
    kind: String,
    version: String,
    current_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_digest: Option<String>,
    selectable: bool,
    problem: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Apply {
    preparation_task_id: String,
    archive_sha256: String,
    component_ids: Vec<String>,
}

impl Packages {
    pub(crate) fn open(
        state: &Path,
        runtime: Arc<Runtime>,
        endpoint: String,
        node_id: String,
        boot_id: String,
        build: String,
    ) -> Result<Self> {
        let handoff = Arc::new(LocalUpdate {
            state: state.to_owned(),
            node_id,
            boot_id,
            build,
            registered: OnceLock::new(),
        });
        Ok(Self {
            runtime,
            uploads: Uploads::open(state).map(Arc::new).map_err(|_| {
                Arc::from("包暂存目录无法恢复；原有包更新仍可对账，请从本机入口检查状态")
            }),
            endpoint,
            handoff,
        })
    }

    pub(crate) fn can_claim(&self) -> bool {
        self.handoff
            .registered()
            .ok()
            .flatten()
            .is_none_or(|handoff| !handoff.is_pending())
    }

    pub(crate) fn recover_executor(&self) -> Result<()> {
        if let Some(handoff) = self.handoff.registered()?
            && let Some(request) = handoff.request()?
            && handoff.receipt(&request)?.is_none()
        {
            handoff.notify()?;
        }
        Ok(())
    }

    pub(crate) async fn reconcile(&self) -> Result<()> {
        let Some(handoff) = self.handoff.registered()? else {
            return Ok(());
        };
        let Some(request) = handoff.request()? else {
            return Ok(());
        };
        let Some(receipt) = handoff.receipt(&request)? else {
            if handoff.unresolved_file_bundle(&request)? {
                let store = self.runtime.task_store();
                let task = store
                    .get(request.task_id.clone(), Some(OWNER.into()))
                    .await
                    .map_err(|error| anyhow::anyhow!(error.message))?;
                if task.action == APPLY && task.state == TaskState::Running {
                    store.finish(request.task_id, TaskState::OutcomeUnknown,
                        Some(object(serde_json::json!({"archiveSha256": request.archive_sha256, "outcomeUnknown": true}))?),
                        Some("未能核实原文件组合事务；保留本机恢复资料，不要重发".into()))
                        .await.map_err(|error| anyhow::anyhow!(error.message))?;
                }
                // 原交接保留，阻止派发新维护任务；安装器仍可对原任务报告确定终态。
                return Ok(());
            }
            // Windows 检查并以受控间隔重启异常退出的同一次执行器；Linux 由固定 timer 补漏。
            handoff.notify()?;
            return Ok(());
        };
        let mut succeeded = receipt.applied;
        let output = if let Some(result) = receipt.file_bundle {
            succeeded |= result.outcome == FileBundleOutcome::AlreadyCurrent;
            file_bundle_output(
                &receipt.archive_sha256,
                result.outcome,
                result.agent_restarted,
            )?
        } else {
            object(serde_json::json!({
                "applied": if receipt.applied { vec!["gsm-agent"] } else { vec![] },
                "agentRestarted": receipt.applied,
                "rolledBack": receipt.rolled_back,
                "archiveSha256": receipt.archive_sha256,
            }))?
        };
        self.runtime
            .task_store()
            .finish_handoff(
                request.task_id.clone(),
                request.archive_sha256.clone(),
                succeeded,
                output,
                receipt.reason,
            )
            .await
            .map_err(|error| anyhow::anyhow!(error.message))?;
        handoff.acknowledge(&request)?;
        Ok(())
    }

    pub(crate) fn target() -> Target {
        Target {
            plugin_id: OWNER.into(),
            digest: TASK_CONTRACT.into(),
            version: VERSION.into(),
            generation: 1,
            actions: vec![PREPARE.into(), APPLY.into()],
            cooperative_actions: vec![],
        }
    }

    fn uploads(&self) -> Result<&Arc<Uploads>, Status> {
        self.uploads
            .as_ref()
            .map_err(|error| Status::unavailable(error.to_string()))
    }

    async fn submit(
        &self,
        action: &str,
        request_id: String,
        input: Object,
    ) -> Result<proto::TaskStatus, Status> {
        if !valid_identifier(&request_id) {
            return Err(Status::invalid_argument("包维护请求 ID 无效"));
        }
        let _payload = payload_write(&self.handoff.state).map_err(policy_status)?;
        self.runtime
            .task_store()
            .submit(Self::target(), action.into(), request_id, input)
            .await
            .map(task_status)
            .map_err(task_error_status)
    }

    pub(crate) async fn execute(&self, task: Claimed) -> Result<Option<Object>, InvokeError> {
        let result = match task.snapshot.action.as_str() {
            PREPARE => self.prepare_task(task.input).await.map(Some),
            APPLY => self.apply_task(task.snapshot.task_id, task.input).await,
            _ => Err(anyhow::anyhow!("未知的包维护任务")),
        };
        result.map_err(|error| InvokeError::Worker(CallCode::Internal, format!("{error:#}")))
    }

    async fn prepare_task(&self, input: Object) -> Result<Object> {
        require_plugin_mode(&self.handoff.state)?;
        let upload_id = input
            .get("uploadId")
            .and_then(|v| v.as_str())
            .context("缺少原包上传编号")?
            .to_owned();
        let (package, signature, _retention) = self.inspect_upload(upload_id.clone(), None).await?;
        let state = self.handoff.state.clone();
        let installed = self.runtime.status().plugins;
        let has_file_executor = package
            .manifest()
            .components
            .iter()
            .any(|c| c.kind == "fileExecutor");
        let supports_agent_update = self.core_update_supported();
        let container = self.runtime.container_managed;
        let exact_file_bundle = file_bundle(package.manifest());
        let file_bundle = if exact_file_bundle {
            self.trusted_file_policy()
                .filter(|policy| {
                    policy
                        .trusted_archive_sha256
                        .iter()
                        .any(|sha| sha == package.fingerprint())
                })
                .and_then(|policy| {
                    let old = installed.iter().find(|p| {
                        p.plugin_id == FILE_BUNDLE[0]
                            && !p.uninstall_pending
                            && (!p.enabled || p.ready)
                    })?;
                    Some(FileBundlePreview {
                        boot_id: self.handoff.boot_id.clone(),
                        baseline: FileBundleBaseline {
                            plugin_sha256: old.digest.clone(),
                            plugin_enabled: old.enabled,
                            executor_sha256: policy.executor_sha256,
                            generation: policy.generation,
                        },
                    })
                })
        } else {
            None
        };
        let agent_build = self.handoff.build.clone();
        tokio::task::spawn_blocking(move || {
            // 完整包可能分阶段应用，先核对全部字节，避免坏插件载荷在 Agent 已重启后才发现。
            package.verify_payloads()?;
            let unsigned_policy_generation = if signature == SignatureStatus::Absent {
                let policy = PluginPolicy::for_state(&state)?;
                signature.require(
                    policy.allow_unsigned(),
                    !exact_file_bundle && package.manifest().components.iter().any(ordinary_plugin),
                )?;
                policy.unsigned_generation
            } else {
                None
            };
            let file_compatibility = exact_file_bundle.then(|| {
                package
                    .plugin_manifest(FILE_BUNDLE[0])
                    .and_then(|manifest| {
                        manifest.compatibility(OS, ARCH, VERSION, gsm_plugin_sdk::IPC_MAJOR)?;
                        Ok(())
                    })
            });
            let file_problem = if exact_file_bundle && file_bundle.is_none() && container {
                Some(crate::plugin_release::FILE_PAIR_REQUIRED.to_owned())
            } else if exact_file_bundle && file_bundle.is_none() {
                Some(
                    "原包未获本机更新器信任，或已装文件组件/授权未就绪；请从本机入口检查"
                        .to_owned(),
                )
            } else {
                file_compatibility
                    .and_then(Result::err)
                    .map(|error| format!("文件组合包与当前节点不兼容：{error:#}"))
            };
            let components = package
                .manifest()
                .components
                .iter()
                .map(|item| {
                    let prior = installed.iter().find(|plugin| plugin.plugin_id == item.id);
                    let (current_version, current_digest) = if item.kind == "agent" {
                        (Some(VERSION.to_owned()), Some(agent_build.clone()))
                    } else if item.kind == "fileExecutor" && exact_file_bundle {
                        (
                            None,
                            file_bundle
                                .as_ref()
                                .map(|preview| preview.baseline.executor_sha256.clone()),
                        )
                    } else {
                        (
                            prior.map(|plugin| plugin.plugin_version.clone()),
                            prior.map(|plugin| plugin.digest.clone()),
                        )
                    };
                    let problem = if signature == SignatureStatus::Absent && !ordinary_plugin(item)
                    {
                        Some("该组件必须使用受信所有者签名".into())
                    } else if exact_file_bundle {
                        file_problem.clone()
                    } else {
                        selection_problem(
                            &item.id,
                            &item.kind,
                            has_file_executor,
                            prior.is_some(),
                            supports_agent_update,
                            container,
                        )
                        .map(str::to_owned)
                        .or_else(|| {
                            if item.kind != "plugin" {
                                return None;
                            }
                            let result = package.plugin_manifest(&item.id).and_then(|manifest| {
                                manifest.compatibility(
                                    OS,
                                    ARCH,
                                    VERSION,
                                    gsm_plugin_sdk::IPC_MAJOR,
                                )?;
                                Ok(())
                            });
                            result
                                .err()
                                .map(|error| format!("插件包与当前节点不兼容：{error:#}"))
                        })
                    };
                    ComponentPreview {
                        id: item.id.clone(),
                        kind: item.kind.clone(),
                        version: item.version.clone(),
                        current_version,
                        current_digest,
                        selectable: problem.is_none(),
                        problem,
                    }
                })
                .collect();
            if let Some(expected) = &unsigned_policy_generation {
                PluginPolicy::for_state(&state)?.require_generation(expected)?;
            }
            require_plugin_mode(&state)?;
            object(Preparation {
                upload_id,
                archive_sha256: package.fingerprint().into(),
                signature_status: Some(signature.label().into()),
                publisher_key_id: signature.key_id().map(str::to_owned),
                unsigned_policy_generation,
                file_bundle: file_bundle.filter(|_| file_problem.is_none()),
                components,
            })
        })
        .await
        .context("发行包预览被中断")?
    }

    async fn apply_task(&self, task_id: String, input: Object) -> Result<Option<Object>> {
        let apply: Apply = serde_json::from_value(serde_json::Value::Object(input))?;
        let is_file_bundle = apply.component_ids.as_slice() == FILE_BUNDLE;
        let archive = apply.archive_sha256.clone();
        match self.apply_prepared(&task_id, apply).await {
            Err(error) if is_file_bundle => {
                // 本地预检错误在可见交接写入之前；写入后即使通知失败也只按原请求对账。
                self.runtime
                    .task_store()
                    .finish_handoff(
                        task_id,
                        archive.clone(),
                        false,
                        file_bundle_output(&archive, FileBundleOutcome::NoChange, false)?,
                        Some(format!("文件组合预检失败，未切换组件：{error:#}")),
                    )
                    .await
                    .map_err(|error| anyhow::anyhow!(error.message))?;
                Ok(None)
            }
            result => result,
        }
    }

    async fn apply_prepared(&self, task_id: &str, apply: Apply) -> Result<Option<Object>> {
        require_plugin_mode(&self.handoff.state)?;
        let preparation = self
            .runtime
            .task_store()
            .get(apply.preparation_task_id, Some(OWNER.into()))
            .await
            .map_err(|error| anyhow::anyhow!(error.message))?;
        ensure!(
            preparation.action == PREPARE && preparation.state == TaskState::Succeeded,
            "没有已成功的包预览"
        );
        let prepared: Preparation = serde_json::from_value(serde_json::Value::Object(
            preparation.output.context("预览缺少结果")?,
        ))?;
        ensure!(
            prepared.archive_sha256 == apply.archive_sha256,
            "应用请求的摘要与预览不一致"
        );
        let (package, signature, _retention) = self
            .inspect_upload(
                prepared.upload_id.clone(),
                Some(apply.archive_sha256.clone()),
            )
            .await?;
        ensure!(
            prepared.signature_status.as_deref() == Some(signature.label())
                && prepared.publisher_key_id.as_deref() == signature.key_id(),
            "原预览的发行签名判定缺失或已改变；请重新预览"
        );
        ensure!(
            (signature == SignatureStatus::Absent) == prepared.unsigned_policy_generation.is_some(),
            "原预览未绑定有效的本机例外代次；请重新预览"
        );
        let selected = apply.component_ids;
        if file_bundle(package.manifest()) || selected.as_slice() == FILE_BUNDLE {
            signature.require(false, false)?;
            ensure!(
                file_bundle(package.manifest()) && selected.as_slice() == FILE_BUNDLE,
                "文件执行器组合包必须同时选择 file.manager 与 gsm-file-executor"
            );
            let preview = prepared
                .file_bundle
                .context("原预览未核实文件组合维护能力")?;
            ensure!(
                preview.boot_id == self.handoff.boot_id,
                "Agent 启动代次已改变，请重新预览"
            );
            let policy = self
                .trusted_file_policy()
                .context("当前无可用的受管文件组合更新器或有效授权")?;
            ensure!(
                policy
                    .trusted_archive_sha256
                    .contains(&apply.archive_sha256)
                    && policy.generation == preview.baseline.generation
                    && policy.executor_sha256 == preview.baseline.executor_sha256,
                "文件组合包不受信或执行器/授权已改变，请重新预览"
            );
            let _payload = payload_write(&self.handoff.state)?;
            let old = self
                .runtime
                .status()
                .plugins
                .into_iter()
                .find(|plugin| plugin.plugin_id == FILE_BUNDLE[0])
                .context("文件插件未安装")?;
            ensure!(
                !old.uninstall_pending
                    && (!old.enabled || old.ready)
                    && old.digest == preview.baseline.plugin_sha256
                    && old.enabled == preview.baseline.plugin_enabled,
                "已装文件插件与原预览不符，请重新预览"
            );
            if self.runtime.container_managed {
                let components = &package.manifest().components;
                if components.iter().any(|c| {
                    c.id == FILE_BUNDLE[0] && c.package_digest.as_ref() == Some(&old.digest)
                }) && components.iter().any(|c| {
                    c.id == FILE_BUNDLE[1]
                        && c.files
                            .first()
                            .is_some_and(|file| file.sha256 == policy.executor_sha256)
                }) {
                    tokio::task::spawn_blocking(move || package.verify_payloads()).await??;
                    #[cfg(target_os = "linux")]
                    ensure!(
                        gsm_file_access::Access::for_node(&self.handoff.node_id)?
                            .instance_capabilities()?
                            == (policy.generation, true, true),
                        "当前授权代次或文件能力已变化，请重新预览"
                    );
                    return file_bundle_output(
                        &apply.archive_sha256,
                        FileBundleOutcome::AlreadyCurrent,
                        false,
                    )
                    .map(Some);
                }
            }
            let handoff = self.handoff.registered()?.context("未配置独立更新器")?;
            handoff.publish(
                task_id.into(),
                prepared.upload_id,
                apply.archive_sha256,
                Some(preview.baseline),
            )?;
            // Linux 的固定 path/timer 会执行同一个原任务；交接后不返回失败。
            return Ok(None);
        }
        if selected.iter().any(|id| id == "gsm-agent") {
            signature.require(false, false)?;
            ensure!(!self.runtime.container_managed, "{IMAGE_CORE_ONLY}");
            ensure!(
                self.core_update_supported(),
                "节点尚未配备强制验签的独立更新器；请从本机安装入口更新运行环境"
            );
            ensure!(
                selected == ["gsm-agent"],
                "请单独提交 Agent 本体；插件可用同一预览另行热更新"
            );
            let preview = prepared
                .components
                .iter()
                .find(|item| item.id == "gsm-agent" && item.kind == "agent" && item.selectable)
                .context("包预览没有可选 Agent 本体")?;
            ensure!(
                preview.current_digest.as_deref() == Some(&self.handoff.build),
                "Agent 构建在预览之后改变；请重新预览"
            );
            let candidate = package
                .manifest()
                .components
                .iter()
                .find(|item| item.id == "gsm-agent" && item.kind == "agent")
                .and_then(|item| item.files.first())
                .context("包缺少 Agent 载荷摘要")?;
            if candidate.sha256 == self.handoff.build {
                // 相同构建无需切换，仍核对实际归档载荷，坏包不能取得成功回执。
                tokio::task::spawn_blocking(move || package.stage(&["gsm-agent"]).map(drop))
                    .await??;
                require_plugin_mode(&self.handoff.state)?;
                return object(serde_json::json!({"applied": [], "agentRestarted": false, "alreadyCurrent": true, "archiveSha256": apply.archive_sha256})).map(Some);
            }
            let handoff = self
                .handoff
                .registered()?
                .context("未配置独立 Agent 更新执行器")?;
            let _payload = payload_write(&self.handoff.state)?;
            handoff.publish(
                task_id.into(),
                prepared.upload_id,
                apply.archive_sha256,
                None,
            )?;
            // 请求已发布；任何后续通知失败都不能声明操作没发生。外部执行器会独立核验摘要和身份。
            if let Err(error) = handoff.notify() {
                self.runtime.log_task_error(
                    "package-updater",
                    &crate::tasks::error(
                        gsm_plugin_sdk::TaskErrorCode::Unavailable,
                        error.to_string(),
                    ),
                );
            }
            return Ok(None);
        }
        let previous = self.runtime.status().plugins;
        let has_file_executor = package
            .manifest()
            .components
            .iter()
            .any(|c| c.kind == "fileExecutor");
        let mut pinned = BTreeMap::new();
        for id in &selected {
            let item = package
                .manifest()
                .components
                .iter()
                .find(|c| &c.id == id)
                .context("包中没有所选组件")?;
            let installed = previous.iter().any(|plugin| plugin.plugin_id == *id);
            if let Some(problem) = selection_problem(
                id,
                &item.kind,
                has_file_executor,
                installed,
                false,
                self.runtime.container_managed,
            ) {
                anyhow::bail!("{id}：{problem}");
            }
            let preview = prepared
                .components
                .iter()
                .find(|item| item.id == *id && item.selectable)
                .with_context(|| format!("所选组件在原预览中不可应用：{id}"))?;
            pinned.insert(id.clone(), preview.current_digest.clone());
        }
        let ids = selected.clone();
        let state = self.handoff.state.clone();
        let staged = tokio::task::spawn_blocking(move || {
            StagedPlugins::new(
                &package,
                signature,
                &ids,
                &state,
                prepared.unsigned_policy_generation.as_deref(),
            )
        })
        .await
        .context("包载荷暂存任务中断")??;
        self.runtime
            .apply_selected(staged, pinned)
            .await
            .context("未应用所选插件")?;
        object(serde_json::json!({"applied": selected, "agentRestarted": false, "archiveSha256": apply.archive_sha256})).map(Some)
    }

    fn core_update_supported(&self) -> bool {
        !self.runtime.container_managed
            && self
                .handoff
                .registered()
                .ok()
                .flatten()
                .is_some_and(|handoff| handoff.require_signing_updater().is_ok())
    }

    fn trusted_file_policy(&self) -> Option<FileBundlePolicy> {
        let handoff = self.handoff.registered().ok().flatten()?;
        handoff.require_signing_updater().ok()?;
        if handoff.is_pending()
            || !self.runtime.status().plugins.iter().any(|p| {
                p.plugin_id == FILE_BUNDLE[0] && !p.uninstall_pending && (!p.enabled || p.ready)
            })
        {
            return None;
        }
        handoff
            .file_bundle_policy()
            .ok()
            .flatten()
            .filter(|policy| policy.node_id.eq_ignore_ascii_case(&self.handoff.node_id))
    }

    async fn inspect_upload(
        &self,
        id: String,
        expected: Option<String>,
    ) -> Result<(PinnedPackage, SignatureStatus, Received)> {
        let uploads = self.uploads()?.clone();
        let container = self.runtime.container_managed;
        tokio::task::spawn_blocking(move || {
            let received = uploads
                .ready(&id)
                .map_err(|status| anyhow::anyhow!(status.message().to_owned()))?;
            if let Some(expected) = expected {
                ensure!(expected == received.sha256, "包上传内容与预览不一致");
            }
            ensure!(
                (1..=MAX_ARCHIVE_BYTES).contains(&received.size),
                "封存的归档长度超出发行包限制"
            );
            let (package, signature) =
                Package::open_classified_for(&received.path, OS, ARCH, &build_public_key()?)?;
            if container {
                signature.require(false, false)?;
            }
            ensure!(
                package.fingerprint() == received.sha256,
                "封存包与上传摘要不一致"
            );
            Ok((package, signature, received))
        })
        .await
        .context("包验证任务中断")?
    }
}

fn file_bundle_output(sha: &str, outcome: FileBundleOutcome, restarted: bool) -> Result<Object> {
    let mut output = object(serde_json::json!({
        "archiveSha256": sha,
        "applied": if outcome == FileBundleOutcome::Applied { FILE_BUNDLE.to_vec() } else { vec![] },
        "agentRestarted": restarted,
    }))?;
    if let Some(flag) = match outcome {
        FileBundleOutcome::Applied => None,
        FileBundleOutcome::AlreadyCurrent => Some("alreadyCurrent"),
        FileBundleOutcome::NoChange => Some("noChange"),
        FileBundleOutcome::RolledBack => Some("rolledBack"),
    } {
        output.insert(flag.into(), true.into());
    }
    Ok(output)
}

fn selection_problem(
    id: &str,
    kind: &str,
    has_file_executor: bool,
    installed: bool,
    agent_update: bool,
    container: bool,
) -> Option<&'static str> {
    match kind {
        "agent" if container => Some(IMAGE_CORE_ONLY),
        "plugin" if container && id == FILE_BUNDLE[0] => {
            Some(crate::plugin_release::FILE_PAIR_REQUIRED)
        }
        "agent" => (!agent_update).then_some("未配置独立的 Agent 更新执行器"),
        "plugin"
            if cfg!(target_os = "linux")
                && id == "file.manager"
                && has_file_executor
                && !installed =>
        {
            Some("首次部署 Linux 文件执行器需要本机安装入口；文件执行器不会被远程替换")
        }
        "plugin" if cfg!(target_os = "linux") && id == "process.native" && !installed => {
            Some("首次配置原生 Runner 需要本机安装入口登记；请先补齐运行环境")
        }
        "plugin" => None,
        _ => Some("此组件不由节点远程维护"),
    }
}

#[tonic::async_trait]
impl PackageMaintenance for Packages {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[allow(deprecated)]
    fn policy(&self) -> Result<proto::PackagePolicy, Status> {
        let offline_only = agent_offline_only(&self.handoff.state).map_err(policy_status)?;
        let container_managed = self.runtime.container_managed;
        let signing = build_public_key()
            .ok()
            .zip(PluginPolicy::for_state(&self.handoff.state).ok())
            .map(|(key, policy)| proto::PluginSigningPolicy {
                version: 1,
                trusted_key_id: release_key_id(&key),
                allow_unsigned: !container_managed && policy.allow_unsigned(),
                unsigned_locked: container_managed || policy.locked,
                core_update_supported: !offline_only && self.core_update_supported(),
            });
        Ok(proto::PackagePolicy {
            max_archive_bytes: MAX_ARCHIVE_BYTES,
            supports_agent_update: signing
                .as_ref()
                .is_some_and(|policy| policy.core_update_supported),
            trusted_key_ids: signing
                .iter()
                .map(|policy| policy.trusted_key_id.clone())
                .collect(),
            // 旧布尔字段无法区分核心、特权组件与普通插件，不能用它宣布任何免签能力。
            accepts_unsigned_archives: false,
            trusted_file_bundle_sha256: signing
                .as_ref()
                .and_then(|_| {
                    (!offline_only)
                        .then(|| self.trusted_file_policy())
                        .flatten()
                })
                .map(|policy| policy.trusted_archive_sha256)
                .unwrap_or_default(),
            plugin_signing: signing,
            offline_only,
            container_managed,
        })
    }

    async fn begin_upload(
        &self,
        request: proto::BeginPackageUploadRequest,
    ) -> Result<TransferGrant, Status> {
        let _payload = payload_write(&self.handoff.state).map_err(policy_status)?;
        self.uploads()?.begin(request)
    }

    async fn get_upload(
        &self,
        request: proto::TransferQuery,
    ) -> Result<proto::PackageUpload, Status> {
        self.uploads()?.status(request)
    }

    async fn prepare(
        &self,
        request: proto::PreparePackageRequest,
    ) -> Result<proto::TaskStatus, Status> {
        if !valid_uuid(&request.upload_id) {
            return Err(Status::invalid_argument("待预览的包上传编号无效"));
        }
        self.submit(
            PREPARE,
            request.request_id,
            Object::from_iter([("uploadId".into(), request.upload_id.into())]),
        )
        .await
    }

    async fn apply(
        &self,
        request: proto::ApplyPackageRequest,
    ) -> Result<proto::TaskStatus, Status> {
        if !canonical_task_id(&request.preparation_task_id) || !is_sha256(&request.archive_sha256) {
            return Err(Status::invalid_argument("包预览编号或摘要无效"));
        }
        let ids = normalize_selection(request.component_ids)?;
        let input = object(Apply {
            preparation_task_id: request.preparation_task_id,
            archive_sha256: request.archive_sha256,
            component_ids: ids,
        })
        .map_err(|_| Status::internal("无法编码应用任务"))?;
        self.submit(APPLY, request.request_id, input).await
    }

    async fn upload(
        &self,
        id: String,
        ticket: String,
        length: Option<u64>,
        body: TransferBody,
    ) -> Result<(), Status> {
        require_plugin_mode(&self.handoff.state).map_err(policy_status)?;
        self.uploads()?
            .receive_with_policy(id, ticket, length, body, Some(self.handoff.state.clone()))
            .await
    }
}

fn policy_status(error: anyhow::Error) -> Status {
    Status::failed_precondition(format!("{error:#}"))
}

fn valid_uuid(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|value| !value.is_nil())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn normalize_selection(ids: Vec<String>) -> Result<Vec<String>, Status> {
    if !(1..=MAX_SELECTION).contains(&ids.len()) || !ids.iter().all(|id| valid_identifier(id)) {
        return Err(Status::invalid_argument("必须选择有效的组件"));
    }
    let unique = ids.iter().cloned().collect::<BTreeSet<_>>();
    if unique.len() != ids.len() {
        return Err(Status::invalid_argument("组件不能重复选择"));
    }
    Ok(unique.into_iter().collect())
}

fn object(value: impl Serialize) -> Result<Object> {
    match serde_json::to_value(value)? {
        serde_json::Value::Object(value) => Ok(value),
        _ => anyhow::bail!("预期结构化包维护任务数据"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_and_application_use_unambiguous_component_sets() {
        assert!(normalize_selection(vec![]).is_err());
        assert!(normalize_selection(vec!["../bin/agent".into()]).is_err());
        assert!(normalize_selection(vec!["demo.echo".into(), "demo.echo".into()]).is_err());
        assert_eq!(
            normalize_selection(vec!["demo.identity".into(), "demo.echo".into()]).unwrap(),
            ["demo.echo", "demo.identity"]
        );
        assert!(!valid_identifier(OWNER));
        assert_eq!(
            selection_problem("file.manager", "plugin", false, true, false, false),
            None
        );
        assert_eq!(
            selection_problem("demo.echo", "plugin", false, true, false, true),
            None
        );
        for executor in [true, false] {
            assert!(
                selection_problem("file.manager", "plugin", executor, true, false, true).is_some()
            );
        }
        assert_eq!(
            selection_problem("gsm-agent", "agent", false, true, true, true),
            Some(IMAGE_CORE_ONLY)
        );
        assert_eq!(
            selection_problem("gsm-agent", "agent", false, true, true, false),
            None
        );
    }

    #[test]
    fn file_bundle_outputs_do_not_confuse_no_write_with_success_or_rollback() -> Result<()> {
        let sha = "11".repeat(32);
        let applied = file_bundle_output(&sha, FileBundleOutcome::Applied, true)?;
        assert_eq!(applied["applied"], serde_json::json!(FILE_BUNDLE));
        assert_eq!(applied["agentRestarted"], true);
        for (outcome, flag) in [
            (FileBundleOutcome::AlreadyCurrent, "alreadyCurrent"),
            (FileBundleOutcome::NoChange, "noChange"),
            (FileBundleOutcome::RolledBack, "rolledBack"),
        ] {
            let out = file_bundle_output(&sha, outcome, false)?;
            assert_eq!(out["applied"], serde_json::json!([]));
            assert_eq!(out[flag], true);
            assert_eq!(out["archiveSha256"], sha);
        }
        Ok(())
    }
}
