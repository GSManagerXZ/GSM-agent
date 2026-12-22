use crate::lifecycle::{
    Change, PluginStatus, Runtime,
    plugin_config::{ConfigError, ConfigMode, ConfigOutcome},
};
use crate::{
    VERSION,
    plugin_release::{ArchiveSelection, ordinary_plugin},
    store::valid_identifier,
};
use gsm_node_api::{PluginManagement, proto as p};
use gsm_plugin_manifest::{CompatibilityError, Manifest, Target};
use gsm_release_package::{
    self as archive, Package, build_public_key,
    policy::{PluginPolicy, agent_offline_only, require_plugin_mode},
};
use std::{
    collections::BTreeSet,
    env::consts::{ARCH, OS},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;
use tonic::Status;

#[derive(Clone)]
pub struct PluginAdmin {
    runtime: Arc<Runtime>,
    catalog: PathBuf,
    scan: Arc<Mutex<()>>,
    boot_id: String,
}

impl PluginAdmin {
    pub fn new(runtime: Arc<Runtime>, catalog: PathBuf, boot_id: String) -> Self {
        Self {
            runtime,
            catalog,
            scan: Arc::new(Mutex::new(())),
            boot_id,
        }
    }

    async fn scan<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Path) -> T + Send + 'static,
    ) -> Result<T, Status> {
        let lease = self.scan.clone().lock_owned().await;
        let catalog = self.catalog.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            work(&catalog)
        })
        .await
        .map_err(|_| Status::internal("插件包扫描任务异常退出"))
    }

    fn installed_plugin(&self, id: &str) -> Option<p::InstalledPlugin> {
        self.runtime
            .status()
            .plugins
            .into_iter()
            .find(|plugin| plugin.plugin_id == id)
            .map(|plugin| self.installed(plugin))
    }

    fn installed(&self, plugin: PluginStatus) -> p::InstalledPlugin {
        let has_editable_config = self.runtime.has_editable_config(&plugin.plugin_id);
        installed(plugin, has_editable_config)
    }

    async fn mutate(
        &self,
        request_id: String,
        id: String,
        change: Change,
    ) -> p::PluginMutationReply {
        let problem = self
            .runtime
            .change(change)
            .await
            .err()
            .map(lifecycle_problem);
        self.mutation_reply(request_id, &id, problem)
    }

    fn mutation_reply(
        &self,
        request_id: String,
        id: &str,
        problem: Option<p::PluginProblem>,
    ) -> p::PluginMutationReply {
        p::PluginMutationReply {
            request_id,
            applied: problem.is_none(),
            installed: self.installed_plugin(id),
            problem,
        }
    }

    fn candidate(&self, manifest: &Manifest) -> Option<p::PluginProblem> {
        if self.runtime.container_managed
            && manifest.plugin_id == archive::maintenance::FILE_BUNDLE[0]
        {
            return Some(lifecycle_problem(anyhow::anyhow!(
                crate::plugin_release::FILE_PAIR_REQUIRED
            )));
        }
        compatibility(manifest)
            .err()
            .map(|error| compatibility_problem(manifest, error))
            .or_else(|| {
                self.runtime
                    .check_install(manifest)
                    .err()
                    .map(lifecycle_problem)
            })
    }

    async fn install(
        &self,
        req: p::InstallPluginRequest,
    ) -> Result<p::PluginMutationReply, Status> {
        if let Err(error) = require_plugin_mode(self.runtime.state_directory()) {
            return Ok(self.mutation_reply(
                req.request_id,
                &req.plugin_id,
                Some(lifecycle_problem(error)),
            ));
        }
        let selected = req.clone();
        let package = self.scan(move |path| find_package(path, &selected)).await?;
        let (package, manifest) = match package {
            Ok(result) => result,
            Err(problem) => {
                return Ok(self.mutation_reply(req.request_id, &req.plugin_id, Some(problem)));
            }
        };
        if let Some(problem) = self.candidate(&manifest) {
            return Ok(self.mutation_reply(req.request_id, &req.plugin_id, Some(problem)));
        }
        let selection = ArchiveSelection {
            archive: package.path().to_owned(),
            archive_sha256: req.archive_sha256,
            component_ids: vec![req.plugin_id.clone()],
            unsigned_policy_generation: None,
        };
        Ok(self
            .mutate(
                req.request_id,
                req.plugin_id,
                Change::ApplyArchive { selection },
            )
            .await)
    }
}

#[tonic::async_trait]
impl PluginManagement for PluginAdmin {
    async fn list_plugins(&self) -> Result<p::PluginInventory, Status> {
        let state = self.runtime.state_directory().to_owned();
        let mode = agent_offline_only(&state);
        let offline_only = !matches!(mode, Ok(false));
        let (candidates, catalog_problems) = if offline_only {
            let reason = match mode {
                Err(error) => format!("{error:#}"),
                Ok(_) => gsm_release_package::policy::OFFLINE_UPDATE_REQUIRED.into(),
            };
            (
                vec![],
                vec![make_problem(p::PluginProblemCode::LifecycleFailure, reason)],
            )
        } else {
            let container = self.runtime.container_managed;
            self.scan(move |path| load_candidates(path, &state, container))
                .await?
        };
        Ok(p::PluginInventory {
            boot_id: self.boot_id.clone(),
            agent_version: VERSION.into(),
            node_target: Some(target(OS, ARCH)),
            installed: self
                .runtime
                .status()
                .plugins
                .into_iter()
                .map(|plugin| self.installed(plugin))
                .collect(),
            candidates: candidates
                .into_iter()
                .map(|candidate| {
                    let problem = self
                        .candidate(&candidate.manifest)
                        .or(candidate.signing_problem);
                    p::PluginCandidate {
                        metadata: Some(metadata(candidate.manifest)),
                        archive_sha256: candidate.archive_sha256,
                        package_digest: candidate.package_digest,
                        selectable: problem.is_none(),
                        problem,
                    }
                })
                .collect(),
            catalog_problems,
            supports_reload: true,
            supports_config_edit: true,
            offline_only,
        })
    }

    async fn install_plugin(
        &self,
        req: p::InstallPluginRequest,
    ) -> Result<p::PluginMutationReply, Status> {
        validate_ids(&req.request_id, &req.plugin_id)?;
        if !is_sha256(&req.archive_sha256) || !is_sha256(&req.package_digest) {
            return Err(Status::invalid_argument(
                "安装请求须提供列表返回的两个 SHA-256 摘要",
            ));
        }
        let admin = self.clone();
        tokio::spawn(async move { admin.install(req).await })
            .await
            .map_err(|_| Status::aborted("安装任务异常退出，结果未知；请刷新插件状态"))?
    }

    async fn set_plugin_enabled(
        &self,
        req: p::SetPluginEnabledRequest,
    ) -> Result<p::PluginMutationReply, Status> {
        validate_ids(&req.request_id, &req.plugin_id)?;
        let enabled = req
            .enabled
            .ok_or_else(|| Status::invalid_argument("必须明确指定是否启用"))?;
        Ok(self
            .mutate(
                req.request_id,
                req.plugin_id.clone(),
                Change::SetEnabled {
                    id: req.plugin_id,
                    enabled,
                },
            )
            .await)
    }

    async fn force_stop_plugin(
        &self,
        req: p::ForceStopPluginRequest,
    ) -> Result<p::PluginMutationReply, Status> {
        validate_ids(&req.request_id, &req.plugin_id)?;
        if req.generation == 0 || req.boot_id.is_empty() {
            return Err(Status::invalid_argument(
                "强停必须指定节点启动标识及 Worker 代次",
            ));
        }
        if req.boot_id != self.boot_id {
            return Err(Status::failed_precondition(
                "节点已重启；请刷新插件状态，未强停任何 Worker",
            ));
        }
        Ok(self
            .mutate(
                req.request_id,
                req.plugin_id.clone(),
                Change::ForceStop {
                    id: req.plugin_id,
                    generation: req.generation,
                },
            )
            .await)
    }

    async fn uninstall_plugin(
        &self,
        req: p::UninstallPluginRequest,
    ) -> Result<p::PluginMutationReply, Status> {
        validate_ids(&req.request_id, &req.plugin_id)?;
        Ok(self
            .mutate(
                req.request_id,
                req.plugin_id.clone(),
                Change::Uninstall { id: req.plugin_id },
            )
            .await)
    }

    async fn reload_plugin(
        &self,
        req: p::ReloadPluginRequest,
    ) -> Result<p::PluginMutationReply, Status> {
        validate_ids(&req.request_id, &req.plugin_id)?;
        Ok(self
            .mutate(
                req.request_id,
                req.plugin_id.clone(),
                Change::Reload { id: req.plugin_id },
            )
            .await)
    }

    async fn get_plugin_config(
        &self,
        req: p::GetPluginConfigRequest,
    ) -> Result<p::GetPluginConfigReply, Status> {
        if !valid_identifier(&req.plugin_id) {
            return Err(Status::invalid_argument("插件 ID 格式无效"));
        }
        let document = self
            .runtime
            .read_plugin_config(&self.boot_id, &req.plugin_id)
            .await
            .map_err(config_status)?;
        Ok(p::GetPluginConfigReply {
            plugin_id: req.plugin_id,
            revision: document.revision,
            json_text: Some(document.json_text),
            mode: match document.mode {
                ConfigMode::InPlace => p::PluginConfigMode::InPlace,
                ConfigMode::RestartWorker => p::PluginConfigMode::RestartWorker,
                ConfigMode::SaveOnly => p::PluginConfigMode::SaveOnly,
            } as i32,
            form_available: document.fields.is_some(),
            fields: document
                .fields
                .unwrap_or_default()
                .into_iter()
                .map(|(key, json_value)| p::PluginConfigField { key, json_value })
                .collect(),
        })
    }

    async fn save_plugin_config(
        &self,
        req: p::SavePluginConfigRequest,
    ) -> Result<p::SavePluginConfigReply, Status> {
        validate_ids(&req.request_id, &req.plugin_id)?;
        if req.expected_revision.is_empty() {
            return Err(Status::invalid_argument("保存配置须提供读取时取得的版本"));
        }
        let json_text = req
            .json_text
            .ok_or_else(|| Status::invalid_argument("保存配置须提供完整 JSON 正文"))?;
        let result = self
            .runtime
            .save_plugin_config(
                self.boot_id.clone(),
                req.plugin_id.clone(),
                req.expected_revision,
                json_text,
            )
            .await
            .map_err(config_status)?;
        Ok(p::SavePluginConfigReply {
            request_id: req.request_id,
            installed: self.installed_plugin(&req.plugin_id),
            revision: result.revision,
            outcome: match result.outcome {
                ConfigOutcome::Reloaded => p::PluginConfigOutcome::Reloaded,
                ConfigOutcome::Saved => p::PluginConfigOutcome::Saved,
                ConfigOutcome::Unchanged => p::PluginConfigOutcome::Unchanged,
                ConfigOutcome::Restored => p::PluginConfigOutcome::Restored,
                ConfigOutcome::NeedsReview => p::PluginConfigOutcome::NeedsReview,
            } as i32,
            message: result.message,
        })
    }
}

fn config_status(error: ConfigError) -> Status {
    match error {
        ConfigError::NotFound(message) => Status::not_found(message),
        ConfigError::FailedPrecondition(message) => Status::failed_precondition(message),
        ConfigError::InvalidArgument(message) => Status::invalid_argument(message),
        ConfigError::Internal(message) => Status::internal(message),
        ConfigError::Aborted(message) => Status::aborted(message),
    }
}

struct Candidate {
    manifest: Manifest,
    archive_sha256: String,
    package_digest: String,
    signing_problem: Option<p::PluginProblem>,
}

fn load_candidates(
    path: &Path,
    state: &Path,
    container: bool,
) -> (Vec<Candidate>, Vec<p::PluginProblem>) {
    let discovery = match archive::discover_all(path) {
        Ok(value) => value,
        Err(error) => return (vec![], vec![catalog_error(error)]),
    };
    let mut problems = discovery
        .rejected
        .into_iter()
        .map(|(path, error)| {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            make_problem(
                p::PluginProblemCode::InvalidPackage,
                format!("无法读取候选包 {file}：{error}"),
            )
        })
        .collect::<Vec<_>>();
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    for package in discovery.packages {
        let signing = (|| -> anyhow::Result<_> {
            let manifest = package.manifest();
            let (pinned, signature) = Package::open_classified_for(
                package.path(),
                &manifest.os,
                &manifest.arch,
                &build_public_key()?,
            )?;
            anyhow::ensure!(
                pinned.fingerprint() == package.fingerprint(),
                "候选扫描期间归档改变"
            );
            let allowed = !container
                && signature.key_id().is_none()
                && PluginPolicy::for_state(state)?.allow_unsigned();
            Ok((signature, allowed))
        })();
        for item in package
            .manifest()
            .components
            .iter()
            .filter(|item| item.kind == "plugin")
        {
            let Some(digest) = item.package_digest.as_ref() else {
                continue;
            };
            if !seen.insert((package.fingerprint().to_owned(), item.id.clone())) {
                continue;
            }
            match package.plugin_manifest(&item.id) {
                Ok(manifest) => candidates.push(Candidate {
                    manifest,
                    archive_sha256: package.fingerprint().into(),
                    package_digest: digest.clone(),
                    signing_problem: match &signing {
                        Ok((status, allowed)) => status
                            .require(
                                *allowed,
                                ordinary_plugin(item)
                                    && !archive::maintenance::file_bundle(package.manifest()),
                            )
                            .err()
                            .map(|e| e.to_string()),
                        Err(error) => Some(error.to_string()),
                    }
                    .map(|problem| make_problem(p::PluginProblemCode::InvalidPackage, problem)),
                }),
                Err(error) => problems.push(make_problem(
                    p::PluginProblemCode::InvalidPackage,
                    format!("候选插件 {} 的清单无效：{error:#}", item.id),
                )),
            }
        }
    }
    candidates.sort_by(|a, b| {
        (
            &a.manifest.plugin_id,
            &a.manifest.version,
            &a.archive_sha256,
        )
            .cmp(&(
                &b.manifest.plugin_id,
                &b.manifest.version,
                &b.archive_sha256,
            ))
    });
    (candidates, problems)
}

fn find_package(
    path: &Path,
    req: &p::InstallPluginRequest,
) -> Result<(Package, Manifest), p::PluginProblem> {
    let discovery = archive::discover_all(path).map_err(catalog_error)?;
    for package in discovery.packages {
        if package.fingerprint() != req.archive_sha256 {
            continue;
        }
        if !package.manifest().components.iter().any(|item| {
            item.kind == "plugin"
                && item.id == req.plugin_id
                && item.package_digest.as_ref() == Some(&req.package_digest)
        }) {
            continue;
        }
        let manifest = package.plugin_manifest(&req.plugin_id).map_err(|error| {
            make_problem(
                p::PluginProblemCode::InvalidPackage,
                format!("插件包清单无效：{error:#}"),
            )
        })?;
        return Ok((package, manifest));
    }
    Err(make_problem(
        p::PluginProblemCode::CandidateChanged,
        "候选包已移走、内容已变化或摘要不符；请刷新列表后重新选择",
    ))
}

fn catalog_error(error: anyhow::Error) -> p::PluginProblem {
    make_problem(
        p::PluginProblemCode::CatalogUnavailable,
        format!("节点无法读取本地插件包目录：{error:#}"),
    )
}

fn installed(plugin: PluginStatus, has_editable_config: bool) -> p::InstalledPlugin {
    let problem = compatibility(&plugin.manifest)
        .err()
        .map(|error| compatibility_problem(&plugin.manifest, error))
        .or_else(|| {
            plugin
                .problem
                .map(|message| make_problem(p::PluginProblemCode::LifecycleFailure, message))
        });
    p::InstalledPlugin {
        metadata: Some(metadata(plugin.manifest)),
        package_digest: plugin.digest,
        enabled: plugin.enabled,
        generation: plugin.generation,
        worker_generation: plugin.worker_generation,
        stopping_generations: plugin.stopping_generations,
        uninstall_pending: plugin.uninstall_pending,
        custom_reload: plugin.custom_reload,
        has_editable_config,
        problem,
    }
}

fn compatibility(manifest: &Manifest) -> Result<(), CompatibilityError> {
    manifest.compatibility(OS, ARCH, VERSION, gsm_plugin_sdk::IPC_MAJOR)
}

fn compatibility_problem(manifest: &Manifest, error: CompatibilityError) -> p::PluginProblem {
    use p::PluginProblemCode as Code;
    let details = error.to_string();
    let (code, required, actual, message) = match error {
        CompatibilityError::TargetMismatch { package, actual } => {
            let available = manifest
                .supported_targets
                .iter()
                .any(|item| item == &actual);
            let required = format!("{}/{}", package.os, package.arch);
            let actual = format!("{}/{}", actual.os, actual.arch);
            let message = if available {
                format!(
                    "插件支持 {actual}，但此发行包只含 {required} 构建；请提供 {actual} 的安装包"
                )
            } else {
                format!("插件不支持当前节点 {actual}；此安装包的目标为 {required}")
            };
            (
                if available {
                    Code::MissingPlatformBuild
                } else {
                    Code::PlatformMismatch
                },
                Some(required),
                Some(actual),
                message,
            )
        }
        CompatibilityError::AgentVersionMismatch {
            requirement,
            actual,
        } => {
            let message = format!("插件需要 Agent {requirement}，当前为 {actual}");
            (
                Code::AgentVersionMismatch,
                Some(requirement),
                Some(actual),
                message,
            )
        }
        CompatibilityError::IpcMismatch { required, actual } => (
            Code::IpcMismatch,
            Some(required.to_string()),
            Some(actual.to_string()),
            format!("插件需要 Worker IPC {required}，节点使用 {actual}"),
        ),
        _ => (Code::InvalidPackage, None, None, details),
    };
    p::PluginProblem {
        code: code as i32,
        required,
        actual,
        message,
        related_plugin_ids: vec![],
    }
}

fn lifecycle_problem(error: anyhow::Error) -> p::PluginProblem {
    if let Some(dependency) = error.downcast_ref::<crate::lifecycle::DependencyError>() {
        let mut related = dependency.blockers.clone();
        if related.is_empty() {
            related.push(dependency.dependency_id.clone());
        }
        use crate::lifecycle::DependencyErrorKind as Kind;
        let id = &dependency.plugin_id;
        let other = &dependency.dependency_id;
        let message = match dependency.kind {
            Kind::Missing => format!("插件 {id} 缺少依赖 {other}"),
            Kind::Disabled => format!("插件 {id} 依赖的 {other} 未启用"),
            Kind::VersionMismatch => {
                format!("插件 {id} 的依赖 {other} 版本不符：{}", dependency.detail)
            }
            Kind::Cycle => format!("插件 {id} 与 {other} 形成循环依赖"),
            Kind::NotReady => format!("插件 {id} 依赖的 {other} 尚未就绪"),
            Kind::InUse => format!(
                "插件 {other} 被以下插件依赖：{}；请先处理这些插件",
                related.join("、")
            ),
        };
        let mut problem = make_problem(p::PluginProblemCode::Dependency, message);
        problem.related_plugin_ids = related;
        if let Some(conflict) = &dependency.version_conflict {
            problem.required = Some(conflict.requirement.clone());
            problem.actual = Some(conflict.actual.clone());
        }
        return problem;
    }
    make_problem(p::PluginProblemCode::LifecycleFailure, format!("{error:#}"))
}

fn make_problem(code: p::PluginProblemCode, message: impl Into<String>) -> p::PluginProblem {
    p::PluginProblem {
        code: code as i32,
        message: message.into(),
        ..p::PluginProblem::default()
    }
}

fn metadata(manifest: Manifest) -> p::PluginMetadata {
    let package_target = target(&manifest.os, &manifest.arch);
    let supported_targets = if manifest.supported_targets.is_empty() {
        vec![package_target.clone()]
    } else {
        manifest
            .supported_targets
            .into_iter()
            .map(|Target { os, arch }| target(&os, &arch))
            .collect()
    };
    p::PluginMetadata {
        name: manifest.name.unwrap_or_else(|| manifest.plugin_id.clone()),
        description: manifest.description.unwrap_or_default(),
        plugin_id: manifest.plugin_id,
        version: manifest.version,
        package_target: Some(package_target),
        supported_targets,
        dependencies: manifest
            .dependencies
            .into_iter()
            .map(|dependency| p::PluginDependency {
                plugin_id: dependency.id,
                version_requirement: dependency.version_requirement,
            })
            .collect(),
        agent_version_requirement: manifest.agent_version_requirement,
        ipc_major: manifest.ipc_major,
        default_enabled: manifest.default_enabled.unwrap_or(true),
    }
}

fn target(os: &str, arch: &str) -> p::PluginTarget {
    p::PluginTarget {
        os: os.into(),
        arch: arch.into(),
    }
}

fn validate_ids(request_id: &str, plugin_id: &str) -> Result<(), Status> {
    if !valid_identifier(request_id) || !valid_identifier(plugin_id) {
        return Err(Status::invalid_argument("请求编号或插件 ID 格式无效"));
    }
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
