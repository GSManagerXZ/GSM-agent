mod handoff;
mod uploads;

use crate::{
    VERSION,
    lifecycle::Runtime,
    node::{task_error_status, task_status},
    store::valid_identifier,
    tasks::{Claimed, Target},
    worker::InvokeError,
};
use anyhow::{Context, Result, ensure};
use gsm_node_api::{PackageMaintenance, TransferBody, TransferGrant, proto};
use gsm_plugin_sdk::{CallCode, Object, TaskState};
use gsm_release_package::{Package, PinnedPackage, maintenance::canonical_task_id};
use handoff::Handoff;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, OS},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use tonic::Status;
use uploads::{MAX_ARCHIVE_BYTES, Received, Uploads};
use uuid::Uuid;

// 不可能成为安装插件的 ID；维护任务从独立的版本化分派入口领取。
pub(crate) const OWNER: &str = "@package-maintenance";
const PREPARE: &str = "package.prepare";
pub(crate) const APPLY: &str = "package.apply";
const TASK_CONTRACT: &str = "gsm-package-maintenance-v1";
const MAX_SELECTION: usize = 64;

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
    // 兼容从旧节点版本保存的预览结构；当前任务不依赖发行签名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publisher_key_id: Option<String>,
    components: Vec<ComponentPreview>,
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
        boot_id: String,
        build: String,
    ) -> Result<Self> {
        let handoff = Arc::new(LocalUpdate {
            state: state.to_owned(),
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
            // Windows 检查并以受控间隔重启异常退出的同一次执行器；Linux 由固定 timer 补漏。
            handoff.notify()?;
            return Ok(());
        };
        let output = object(serde_json::json!({
            "applied": if receipt.applied { vec!["gsm-agent"] } else { vec![] },
            "agentRestarted": receipt.applied,
            "rolledBack": receipt.rolled_back,
            "archiveSha256": receipt.archive_sha256,
        }))?;
        self.runtime
            .task_store()
            .finish_handoff(
                request.task_id.clone(),
                request.archive_sha256.clone(),
                receipt.applied,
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
        let upload_id = input
            .get("uploadId")
            .and_then(|v| v.as_str())
            .context("缺少原包上传编号")?
            .to_owned();
        let (package, _retention) = self.inspect_upload(upload_id.clone(), None).await?;
        let installed = self.runtime.status().plugins;
        let has_file_executor = package
            .manifest()
            .components
            .iter()
            .any(|c| c.kind == "fileExecutor");
        let supports_agent_update = self.handoff.registered().ok().flatten().is_some();
        let agent_build = self.handoff.build.clone();
        tokio::task::spawn_blocking(move || {
            // 完整包可能分阶段应用，先核对全部字节，避免坏插件载荷在 Agent 已重启后才发现。
            package.verify_payloads()?;
            let components = package
                .manifest()
                .components
                .iter()
                .map(|item| {
                    let prior = installed.iter().find(|plugin| plugin.plugin_id == item.id);
                    let (current_version, current_digest) = if item.kind == "agent" {
                        (Some(VERSION.to_owned()), Some(agent_build.clone()))
                    } else {
                        (
                            prior.map(|plugin| plugin.plugin_version.clone()),
                            prior.map(|plugin| plugin.digest.clone()),
                        )
                    };
                    let problem = selection_problem(
                        &item.id,
                        &item.kind,
                        has_file_executor,
                        prior.is_some(),
                        supports_agent_update,
                    )
                    .map(str::to_owned)
                    .or_else(|| {
                        if item.kind != "plugin" {
                            return None;
                        }
                        let result = package.plugin_manifest(&item.id).and_then(|manifest| {
                            manifest.compatibility(OS, ARCH, VERSION, gsm_plugin_sdk::IPC_MAJOR)?;
                            Ok(())
                        });
                        result
                            .err()
                            .map(|error| format!("插件包与当前节点不兼容：{error:#}"))
                    });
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
            object(Preparation {
                upload_id,
                archive_sha256: package.fingerprint().into(),
                publisher_key_id: None,
                components,
            })
        })
        .await
        .context("发行包预览被中断")?
    }

    async fn apply_task(&self, task_id: String, input: Object) -> Result<Option<Object>> {
        let apply: Apply = serde_json::from_value(serde_json::Value::Object(input))?;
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
        let (package, _retention) = self
            .inspect_upload(
                prepared.upload_id.clone(),
                Some(apply.archive_sha256.clone()),
            )
            .await?;
        let selected = apply.component_ids;
        if selected.iter().any(|id| id == "gsm-agent") {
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
                return object(serde_json::json!({"applied": [], "agentRestarted": false, "alreadyCurrent": true, "archiveSha256": apply.archive_sha256})).map(Some);
            }
            let handoff = self
                .handoff
                .registered()?
                .context("未配置独立 Agent 更新执行器")?;
            handoff.publish(task_id, prepared.upload_id, apply.archive_sha256)?;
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
            if let Some(problem) =
                selection_problem(id, &item.kind, has_file_executor, installed, false)
            {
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
        let staged = tokio::task::spawn_blocking(move || {
            for id in &ids {
                package.plugin_manifest(id)?.compatibility(
                    OS,
                    ARCH,
                    VERSION,
                    gsm_plugin_sdk::IPC_MAJOR,
                )?;
            }
            package.stage(&ids.iter().map(String::as_str).collect::<Vec<_>>())
        })
        .await
        .context("包载荷暂存任务中断")??;
        // 暂存的目录保持到候选校验、切换和旧路由保护事务返回结果。
        let packages = selected
            .iter()
            .map(|id| staged.path().join("plugins").join(id))
            .collect();
        self.runtime
            .apply_selected(packages, pinned)
            .await
            .context("未应用所选插件")?;
        object(serde_json::json!({"applied": selected, "agentRestarted": false, "archiveSha256": apply.archive_sha256})).map(Some)
    }

    async fn inspect_upload(
        &self,
        id: String,
        expected: Option<String>,
    ) -> Result<(PinnedPackage, Received)> {
        let uploads = self.uploads()?.clone();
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
            let package = Package::open_pinned_for(&received.path, OS, ARCH)?;
            ensure!(
                package.fingerprint() == received.sha256,
                "封存包与上传摘要不一致"
            );
            Ok((package, received))
        })
        .await
        .context("包验证任务中断")?
    }
}

fn selection_problem(
    id: &str,
    kind: &str,
    has_file_executor: bool,
    installed: bool,
    agent_update: bool,
) -> Option<&'static str> {
    match kind {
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

    fn policy(&self) -> proto::PackagePolicy {
        proto::PackagePolicy {
            max_archive_bytes: MAX_ARCHIVE_BYTES,
            supports_agent_update: self.handoff.registered().ok().flatten().is_some(),
            trusted_key_ids: Vec::new(),
            accepts_unsigned_archives: true,
        }
    }

    async fn begin_upload(
        &self,
        request: proto::BeginPackageUploadRequest,
    ) -> Result<TransferGrant, Status> {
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
        self.uploads()?.receive(id, ticket, length, body).await
    }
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
    }
}
