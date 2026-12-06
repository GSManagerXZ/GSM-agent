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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRequest {
    pub task_id: String,
    pub upload_id: String,
    pub archive_sha256: String,
    pub component_ids: Vec<String>,
    pub expected_agent_sha256: String,
    pub expected_boot_id: String,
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
        ensure!(
            self.component_ids.as_slice() == ["gsm-agent"],
            "独立执行器只接受选中的 Agent 本体"
        );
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
}

impl UpdateReceipt {
    pub fn matches(&self, request: &UpdateRequest) -> bool {
        self.task_id == request.task_id
            && self.archive_sha256 == request.archive_sha256
            && !(self.applied && self.rolled_back)
            && self
                .reason
                .as_ref()
                .is_none_or(|message| message.len() <= 4096)
    }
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
    fn handoff_is_one_agent_payload_bound_to_archive_and_boot() {
        let mut request = UpdateRequest {
            task_id: "00000000-0000-4000-8000-000000000001".into(),
            upload_id: "11".repeat(16),
            archive_sha256: "22".repeat(32),
            component_ids: vec!["gsm-agent".into()],
            expected_agent_sha256: "33".repeat(32),
            expected_boot_id: "44".repeat(16),
        };
        assert!(request.validate().is_ok());
        let mut receipt = UpdateReceipt {
            task_id: request.task_id.clone(),
            archive_sha256: request.archive_sha256.clone(),
            applied: true,
            rolled_back: false,
            reason: None,
        };
        assert!(receipt.matches(&request));
        receipt.archive_sha256 = "33".repeat(32);
        assert!(!receipt.matches(&request));
        request.component_ids.push("demo.echo".into());
        assert!(request.validate().is_err());
        assert!(!canonical_task_id("00000000-0000-0000-0000-000000000000"));
    }
}
