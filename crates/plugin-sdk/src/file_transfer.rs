//! 文件传输宿主与提供方之间的控制帧。正文只出现在同一条有界流中。

use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

pub const METHOD: &str = "/gsm.agent.v1.FileTransferService";
pub const CHUNK_BYTES: usize = super::MAX_STREAM_PAYLOAD;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "camelCase")]
pub enum Request {
    Create {
        direction: Direction,
        path: String,
        overwrite: bool,
        max_bytes_per_second: Option<NonZeroU64>,
    },
    Status {
        id: String,
    },
    Begin {
        id: String,
        ticket: String,
        direction: Direction,
        content_length: Option<u64>,
    },
}

#[derive(Deserialize, Serialize)]
pub struct Grant {
    pub id: String,
    pub ticket: String,
    pub expires_at_unix_seconds: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    Ready,
    InProgress,
    Complete,
    Failed,
    Expired,
    OutcomeUnknown,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Snapshot {
    pub state: State,
    pub bytes_transferred: u64,
    pub total_size: Option<u64>,
    pub error: String,
}

#[derive(Deserialize, Serialize)]
pub struct Opened {
    pub size: Option<u64>,
    pub name: Option<String>,
}

// 上传每块消费后授予下一块额度。空输入帧表示完成输入，不能作为正文块。
pub const WRITE_ACK: &[u8] = &[1];
pub const PUBLISHED: &[u8] = &[2];

// 这是 UUID 的紧凑小写表示，不接受斜线、转义字符或查询参数。
pub fn valid_key(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
