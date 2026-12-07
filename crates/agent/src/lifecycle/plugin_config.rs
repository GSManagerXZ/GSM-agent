use super::{Runtime, config_file as disk};
use crate::store::valid_identifier;
use gsm_plugin_sdk::MAX_CONFIG_BYTES;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;
use std::{collections::BTreeSet, fmt, path::PathBuf, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigMode {
    InPlace,
    RestartWorker,
    SaveOnly,
}

#[derive(Debug)]
pub(crate) struct ConfigDocument {
    pub revision: String,
    pub json_text: String,
    pub fields: Option<Vec<(String, String)>>,
    pub mode: ConfigMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigOutcome {
    Reloaded,
    Saved,
    Unchanged,
    Restored,
    NeedsReview,
}

#[derive(Debug)]
pub(crate) struct ConfigResult {
    pub outcome: ConfigOutcome,
    pub revision: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug)]
pub(crate) enum ConfigError {
    NotFound(String),
    FailedPrecondition(String),
    InvalidArgument(String),
    Internal(String),
    Aborted(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(text)
            | Self::FailedPrecondition(text)
            | Self::InvalidArgument(text)
            | Self::Internal(text)
            | Self::Aborted(text) => f.write_str(text),
        }
    }
}
impl std::error::Error for ConfigError {}

struct Target {
    path: PathBuf,
    package: String,
    generation: Option<u64>,
    ready: bool,
    mode: ConfigMode,
}

impl Target {
    fn revision(&self, boot_id: &str, id: &str, text: &str) -> String {
        let generation = self.generation.unwrap_or(0);
        let enabled = self.mode != ConfigMode::SaveOnly;
        let digest = disk::digest(text);
        disk::digest(&format!(
            "{boot_id}:{id}:{enabled}:{generation}:{}:{digest}",
            self.package
        ))
    }
}

impl Runtime {
    fn config_target(&self, id: &str) -> Result<Target, ConfigError> {
        if !valid_identifier(id) {
            return Err(ConfigError::InvalidArgument("插件 ID 格式无效".into()));
        }
        let path = self.store.plugin_config_path(id);
        let (package, enabled, ready, active) = {
            let visible = self.visible.read().unwrap();
            let item = visible
                .snapshot
                .plugins
                .get(id)
                .ok_or_else(|| ConfigError::NotFound("插件未安装；请刷新插件列表".into()))?;
            if item.uninstall_pending || visible.shutting_down {
                return Err(ConfigError::FailedPrecondition(
                    "插件待卸载或节点正在停止；未打开编辑器".into(),
                ));
            }
            (
                item.active.digest.clone(),
                item.enabled,
                visible.is_ready(id),
                visible
                    .current
                    .get(id)
                    .filter(|entry| entry.worker.is_alive())
                    .cloned(),
            )
        };
        if active
            .as_ref()
            .is_some_and(|entry| entry.worker.config_path.is_none())
            || (active.is_none()
                && !disk::exists(&path).map_err(|error| {
                    ConfigError::FailedPrecondition(format!("无法确认插件配置：{error:#}"))
                })?)
        {
            return Err(ConfigError::NotFound(
                "此插件没有已知的可编辑配置文件".into(),
            ));
        }
        let mode = if !enabled {
            ConfigMode::SaveOnly
        } else if active
            .as_ref()
            .is_some_and(|entry| entry.worker.supports_reload())
        {
            ConfigMode::InPlace
        } else {
            ConfigMode::RestartWorker
        };
        Ok(Target {
            path,
            package,
            generation: active.map(|entry| entry.number),
            ready,
            mode,
        })
    }

    pub(crate) fn has_editable_config(&self, id: &str) -> bool {
        self.config_target(id).is_ok()
    }

    pub(crate) async fn read_plugin_config(
        self: &Arc<Self>,
        boot_id: &str,
        id: &str,
    ) -> Result<ConfigDocument, ConfigError> {
        let _serial = self.mutation.lock().await;
        let target = self.config_target(id)?;
        let text = read_text(target.path.clone()).await?;
        let revision = target.revision(boot_id, id, &text);
        Ok(ConfigDocument {
            revision,
            fields: config_fields(&text),
            json_text: text,
            mode: target.mode,
        })
    }

    pub(crate) async fn save_plugin_config(
        self: &Arc<Self>,
        boot_id: String,
        id: String,
        expected_revision: String,
        json_text: String,
    ) -> Result<ConfigResult, ConfigError> {
        validate_json(&json_text)?;
        let runtime = self.clone();
        // RPC 断线不取消已经受理的事务。
        tokio::spawn(async move {
            let _serial = runtime.mutation.lock().await;
            runtime
                .save_config_inner(&boot_id, &id, &expected_revision, json_text)
                .await
        })
        .await
        .map_err(|_| {
            ConfigError::Aborted("配置操作中断，结果未知；请重新读取，不要直接重发".into())
        })?
    }

    async fn save_config_inner(
        self: &Arc<Self>,
        boot_id: &str,
        id: &str,
        expected_revision: &str,
        json_text: String,
    ) -> Result<ConfigResult, ConfigError> {
        let target = self.config_target(id)?;
        let path = target.path.clone();
        let check_path = path.clone();
        let old = blocking(move || {
            if disk::has_pending(&check_path).map_err(precondition)? {
                return Err(ConfigError::FailedPrecondition(
                    "该配置有未解决的恢复记录；请先在节点本机核对".into(),
                ));
            }
            Ok(disk::read(&check_path).map_err(precondition)?.text)
        })
        .await?;
        let revision = target.revision(boot_id, id, &old);
        if revision != expected_revision {
            return Err(ConfigError::FailedPrecondition(
                "配置、插件状态或节点已改变；请重新读取并核对草稿，未保存".into(),
            ));
        }
        if old == json_text {
            return Ok(ConfigResult {
                outcome: ConfigOutcome::Unchanged,
                revision: Some(revision),
                message: None,
            });
        }
        let old_digest = disk::digest(&old);
        let new_digest = disk::digest(&json_text);
        let write_path = path.clone();
        let (outcome, message) = match blocking(move || {
            let journal = disk::prepare(&write_path, &old, &json_text).map_err(precondition)?;
            let applied = disk::replace(&write_path, &old, &json_text);
            Ok((journal, applied))
        })
        .await?
        {
            (journal, Err(error)) => {
                let error = format!("发布配置失败：{error:#}");
                let restored = blocking(move || Ok(journal.restore(&path))).await?;
                if let Err(restore) = restored {
                    (
                        ConfigOutcome::NeedsReview,
                        Some(format!("{error}；无法确认恢复：{restore:#}")),
                    )
                } else {
                    (
                        ConfigOutcome::Restored,
                        Some(format!("{error}；未执行重载，旧配置已保留")),
                    )
                }
            }
            (journal, Ok(())) => {
                let check = if target.mode == ConfigMode::SaveOnly {
                    Ok(())
                } else if self.config_target(id).is_ok_and(|after| {
                    after.generation == target.generation && after.mode == target.mode
                }) {
                    self.reload_config_worker(id).await
                } else {
                    Err(anyhow::anyhow!("保存过程中 Worker 代次已改变"))
                };
                match check {
                    Ok(()) => match blocking(move || Ok(journal.commit(&path))).await? {
                        Ok(()) => (
                            if target.mode == ConfigMode::SaveOnly {
                                ConfigOutcome::Saved
                            } else {
                                ConfigOutcome::Reloaded
                            },
                            None,
                        ),
                        Err(error) => (
                            ConfigOutcome::NeedsReview,
                            Some(format!(
                                "配置已发布，但无法确认最终提交：{error:#}；请先核对磁盘和插件状态"
                            )),
                        ),
                    },
                    Err(error) => match blocking(move || Ok(journal.restore(&path))).await? {
                        Ok(()) => self.config_reload_failed(id, &target, &error).await,
                        Err(restore) => (
                            ConfigOutcome::NeedsReview,
                            Some(format!(
                                "插件未确认应用新配置，旧配置恢复未完成：{restore:#}；请在节点本机核对"
                            )),
                        ),
                    },
                }
            }
        };
        let revision = if outcome == ConfigOutcome::NeedsReview {
            None
        } else if let Ok(after) = self.config_target(id) {
            let digest = if outcome == ConfigOutcome::Restored {
                old_digest
            } else {
                new_digest
            };
            read_text(after.path.clone())
                .await
                .ok()
                .filter(|text| disk::digest(text) == digest)
                .map(|text| after.revision(boot_id, id, &text))
        } else {
            None
        };
        Ok(ConfigResult {
            outcome,
            revision,
            message,
        })
    }

    async fn reload_config_worker(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let status = self.reload_plugin(id, true).await?;
        anyhow::ensure!(
            status
                .plugins
                .iter()
                .any(|item| item.plugin_id == id && item.ready && item.config_path.is_some()),
            "未确认就绪 Worker 读取配置"
        );
        Ok(())
    }

    async fn config_reload_failed(
        self: &Arc<Self>,
        id: &str,
        target: &Target,
        error: &anyhow::Error,
    ) -> (ConfigOutcome, Option<String>) {
        // Worker 可以返回任意正文，配置操作只转发宿主能确认的诊断。
        if target.mode == ConfigMode::InPlace {
            if error.is::<crate::worker::ReloadOutcomeUnknown>()
                || (target.ready && !self.visible.read().unwrap().is_ready(id))
            {
                let message = "旧文件已恢复，但无法确认原位重载结果；请查询实际插件效果，必要时再执行手动重载";
                self.set_problem(id, &anyhow::anyhow!(message));
                return (ConfigOutcome::NeedsReview, Some(message.into()));
            }
        } else if target.ready && !self.visible.read().unwrap().is_ready(id) {
            if !self.stopping(id).is_empty() || self.reload_config_worker(id).await.is_err() {
                let message = "旧文件已恢复，但旧配置的 Worker 未能重新就绪；请检查插件状态，不要直接重发保存";
                self.set_problem(id, &anyhow::anyhow!(message));
                return (ConfigOutcome::NeedsReview, Some(message.into()));
            }
        }
        let reason = if target.mode == ConfigMode::InPlace {
            "Worker 拒绝新配置或未完成原位重载"
        } else {
            "Worker 未能应用新配置并就绪"
        };
        (
            ConfigOutcome::Restored,
            Some(format!(
                "{reason}；已恢复旧文件。请检查字段取值和插件前置条件，再重试"
            )),
        )
    }
}

fn precondition(error: anyhow::Error) -> ConfigError {
    ConfigError::FailedPrecondition(format!("无法编辑插件配置：{error:#}"))
}

async fn read_text(path: PathBuf) -> Result<String, ConfigError> {
    blocking(move || Ok(disk::read(&path).map_err(precondition)?.text)).await
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, ConfigError> + Send + 'static,
) -> Result<T, ConfigError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| ConfigError::Internal("配置文件操作中断；请重新读取配置和插件状态".into()))?
}

fn validate_json(text: &str) -> Result<(), ConfigError> {
    if text.len() > MAX_CONFIG_BYTES {
        return Err(ConfigError::InvalidArgument(
            "配置超过 256 KiB，未保存".into(),
        ));
    }
    serde_json::from_str::<&RawValue>(text).map_err(|error| {
        ConfigError::InvalidArgument(format!(
            "JSON 格式无效（第 {} 行，第 {} 列）；未保存",
            error.line(),
            error.column()
        ))
    })?;
    Ok(())
}

fn config_fields(text: &str) -> Option<Vec<(String, String)>> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Vec<(String, String)>;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("无重复字段的 JSON 对象")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut fields = Vec::new();
            let mut keys = BTreeSet::new();
            while let Some((key, value)) = map.next_entry::<String, &RawValue>()? {
                if !keys.insert(key.clone()) || fields.len() >= 256 {
                    return Err(serde::de::Error::custom("配置应使用原始 JSON 编辑"));
                }
                fields.push((key, value.get().to_owned()));
            }
            Ok(fields)
        }
    }
    let mut parser = serde_json::Deserializer::from_str(text);
    let fields = serde::de::Deserializer::deserialize_map(&mut parser, Fields).ok()?;
    parser.end().ok()?;
    Some(fields)
}

#[cfg(test)]
mod tests;
