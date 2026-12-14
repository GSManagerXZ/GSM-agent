//! Agent 与独立安装执行器的本机交接格式。这里不处理系统提权或节点任务数据库。

use crate::ReleasePublicKey;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const REQUEST_DIRECTORY: &str = "package-update";
pub const REQUEST_FILE: &str = "request.json";
pub const UPDATER_DIRECTORY: &str = ".gsm-setup";
pub const UPDATER_RESULTS_DIRECTORY: &str = "package-updater-results";
#[cfg(windows)]
pub const UPDATER_FILENAME: &str = "gsm-package-updater.exe";
#[cfg(not(windows))]
pub const UPDATER_FILENAME: &str = "gsm-package-updater";
pub const UPDATER_COMMAND: &str = "--agent-package-update";
pub const MAX_HANDOFF_BYTES: u64 = 16 * 1024;
pub const UPDATER_SIGNING_REGISTRATION: &str = "signing-updater-v1.json";
pub const FILE_BUNDLE_POLICY: &str = "file-bundle-policy-v1.json";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdaterSigningRegistration {
    pub version: u32,
    pub key_id: String,
    pub updater_sha256: String,
}

impl UpdaterSigningRegistration {
    pub fn confirm(&self, key_id: &str, updater_sha256: &str) -> Result<()> {
        ensure!(
            self.version == 1 && self.key_id == key_id && self.updater_sha256 == updater_sha256,
            "独立更新器与签名能力登记不符，请从本机安装入口更新运行环境"
        );
        Ok(())
    }
}
pub const FILE_BUNDLE_UNRESOLVED: &str = "file-bundle-unresolved-v1.json";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileBundleUnresolved {
    pub task_id: String,
    pub archive_sha256: String,
}
pub const FILE_BUNDLE: [&str; 2] = ["file.manager", "gsm-file-executor"];

pub fn file_bundle(manifest: &crate::ReleaseManifest) -> bool {
    manifest.format_version == 2
        && manifest.os == "linux"
        && manifest.arch == "x86_64"
        && manifest.components.len() == 2
        && FILE_BUNDLE
            .into_iter()
            .zip(["plugin", "fileExecutor"])
            .all(|(id, kind)| {
                manifest
                    .components
                    .iter()
                    .any(|c| c.id == id && c.kind == kind)
            })
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileBundleBaseline {
    pub plugin_sha256: String,
    pub plugin_enabled: bool,
    pub executor_sha256: String,
    pub generation: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileBundlePolicy {
    pub trusted_archive_sha256: Vec<String>,
    pub updater_sha256: String,
    pub node_id: String,
    pub executor_sha256: String,
    pub generation: String,
}

pub fn configured_file_digests(text: &str) -> Result<Vec<String>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let entries = text.split(',').collect::<Vec<_>>();
    let ordered = entries.iter().copied().collect::<BTreeSet<_>>();
    ensure!(
        entries.len() <= 16
            && entries.len() == ordered.len()
            && entries.iter().all(|v| lower_hex(v, 64)),
        "受信文件组合包摘要配置无效"
    );
    Ok(ordered.into_iter().map(str::to_owned).collect())
}

impl FileBundlePolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.trusted_archive_sha256.is_empty()
                && configured_file_digests(&self.trusted_archive_sha256.join(","))?
                    == self.trusted_archive_sha256
                && lower_hex(&self.updater_sha256, 64)
                && lower_hex(&self.executor_sha256, 64)
                && canonical_node_id(&self.node_id)
                && canonical_task_id(&self.generation),
            "文件组合维护登记无效"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileBundleOutcome {
    Applied,
    AlreadyCurrent,
    NoChange,
    RolledBack,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileBundleResult {
    pub outcome: FileBundleOutcome,
    pub agent_restarted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRequest {
    pub task_id: String,
    pub upload_id: String,
    pub archive_sha256: String,
    pub component_ids: Vec<String>,
    pub expected_agent_sha256: String,
    pub expected_boot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_bundle: Option<FileBundleBaseline>,
}

impl UpdateRequest {
    pub fn validate(&self) -> Result<()> {
        ensure!(canonical_task_id(&self.task_id), "更新任务标识无效");
        ensure!(
            lower_hex(&self.upload_id, 32) && self.upload_id != "0".repeat(32),
            "更新上传标识无效"
        );
        ensure!(
            lower_hex(&self.archive_sha256, 64) && lower_hex(&self.expected_agent_sha256, 64),
            "更新摘要无效"
        );
        ensure!(
            canonical_task_id(&self.expected_boot_id)
                || (lower_hex(&self.expected_boot_id, 32)
                    && self.expected_boot_id != "0".repeat(32)),
            "更新原节点启动标识无效"
        );
        match &self.file_bundle {
            None => ensure!(
                self.component_ids.as_slice() == ["gsm-agent"],
                "独立执行器只接受明确的维护项目"
            ),
            Some(baseline) => ensure!(
                cfg!(all(target_os = "linux", target_arch = "x86_64"))
                    && self.component_ids.as_slice() == FILE_BUNDLE
                    && lower_hex(&baseline.plugin_sha256, 64)
                    && lower_hex(&baseline.executor_sha256, 64)
                    && canonical_task_id(&baseline.generation),
                "Linux 文件组合交接必须绑定精确两项、原构建及授权代次"
            ),
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateReceipt {
    pub task_id: String,
    pub archive_sha256: String,
    pub applied: bool,
    pub rolled_back: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_bundle: Option<FileBundleResult>,
}

impl UpdateReceipt {
    pub fn matches(&self, request: &UpdateRequest) -> bool {
        self.task_id == request.task_id
            && self.archive_sha256 == request.archive_sha256
            && !(self.applied && self.rolled_back)
            && match (&request.file_bundle, &self.file_bundle) {
                (None, None) => true,
                (Some(_), Some(result)) => match result.outcome {
                    FileBundleOutcome::Applied => {
                        result.agent_restarted && self.applied && !self.rolled_back
                    }
                    FileBundleOutcome::AlreadyCurrent => {
                        !result.agent_restarted && !self.applied && !self.rolled_back
                    }
                    FileBundleOutcome::NoChange => !self.applied && !self.rolled_back,
                    FileBundleOutcome::RolledBack => !self.applied && self.rolled_back,
                },
                _ => false,
            }
            && self
                .reason
                .as_ref()
                .is_none_or(|message| message.len() <= 4096)
    }
}

pub fn canonical_node_id(id: &str) -> bool {
    lower_hex(id, 32) && id.bytes().any(|b| b != b'0')
}

pub fn canonical_task_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
        && id.bytes().any(|b| b != b'0' && b != b'-')
}

pub fn configured_keys(text: &str) -> Result<Vec<ReleasePublicKey>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut keys = BTreeSet::new();
    for raw in text.split(',') {
        ensure!(
            keys.len() < 16 && lower_hex(raw, 64),
            "受信发行公钥配置格式无效"
        );
        let mut key = [0; 32];
        for (out, pair) in key.iter_mut().zip(raw.as_bytes().chunks_exact(2)) {
            let hex = |b| if b >= b'a' { b - b'a' + 10 } else { b - b'0' };
            *out = hex(pair[0]) * 16 + hex(pair[1]);
        }
        ensure!(keys.insert(key), "受信发行公钥重复");
    }
    Ok(keys.into_iter().collect())
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_bundle_trust_requires_canonical_digests_and_the_real_hex_node_identity() -> Result<()> {
        let sha = "a1".repeat(32);
        let mut policy = FileBundlePolicy {
            trusted_archive_sha256: configured_file_digests(&sha)?,
            updater_sha256: "22".repeat(32),
            node_id: "34".repeat(16),
            executor_sha256: "56".repeat(32),
            generation: "00000000-0000-4000-8000-000000000001".into(),
        };
        policy.validate()?;
        assert!(configured_file_digests("")?.is_empty());
        assert!(configured_file_digests(&format!("{sha},{sha}")).is_err());
        assert!(configured_file_digests(&sha.to_ascii_uppercase()).is_err());
        policy.node_id = policy.generation.clone();
        assert!(policy.validate().is_err());
        Ok(())
    }

    #[test]
    fn file_bundle_handoff_is_pair_only_and_receipt_requires_matching_kind() -> Result<()> {
        let mut request = UpdateRequest {
            task_id: "00000000-0000-4000-8000-000000000001".into(),
            upload_id: "11".repeat(16),
            archive_sha256: "22".repeat(32),
            component_ids: FILE_BUNDLE.map(str::to_owned).to_vec(),
            expected_agent_sha256: "33".repeat(32),
            expected_boot_id: "44".repeat(16),
            file_bundle: Some(FileBundleBaseline {
                plugin_sha256: "55".repeat(32),
                plugin_enabled: true,
                executor_sha256: "66".repeat(32),
                generation: "00000000-0000-4000-8000-000000000002".into(),
            }),
        };
        assert_eq!(
            request.validate().is_ok(),
            cfg!(all(target_os = "linux", target_arch = "x86_64"))
        );
        let mut receipt = UpdateReceipt {
            task_id: request.task_id.clone(),
            archive_sha256: request.archive_sha256.clone(),
            applied: true,
            rolled_back: false,
            reason: None,
            file_bundle: None,
        };
        assert!(!receipt.matches(&request));
        receipt.file_bundle = Some(FileBundleResult {
            outcome: FileBundleOutcome::Applied,
            agent_restarted: false,
        });
        assert!(!receipt.matches(&request));
        receipt.file_bundle.as_mut().unwrap().agent_restarted = true;
        assert!(receipt.matches(&request));
        request.component_ids.pop();
        assert!(request.validate().is_err());
        Ok(())
    }

    #[test]
    fn handoff_is_one_agent_payload_bound_to_archive_and_boot() {
        let mut request = UpdateRequest {
            task_id: "00000000-0000-4000-8000-000000000001".into(),
            upload_id: "11".repeat(16),
            archive_sha256: "22".repeat(32),
            component_ids: vec!["gsm-agent".into()],
            expected_agent_sha256: "33".repeat(32),
            expected_boot_id: "44".repeat(16),
            file_bundle: None,
        };
        assert!(request.validate().is_ok());
        let mut receipt = UpdateReceipt {
            task_id: request.task_id.clone(),
            archive_sha256: request.archive_sha256.clone(),
            applied: true,
            rolled_back: false,
            reason: None,
            file_bundle: None,
        };
        assert!(receipt.matches(&request));
        receipt.archive_sha256 = "33".repeat(32);
        assert!(!receipt.matches(&request));
        request.component_ids.push("demo.echo".into());
        assert!(request.validate().is_err());
        assert!(!canonical_task_id("00000000-0000-0000-0000-000000000000"));
    }
}
