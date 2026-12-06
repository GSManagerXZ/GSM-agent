use anyhow::{Result, bail};
pub use gsm_pty_runtime::{
    CreateSpec, ExitInfo, MAX_COLS, MAX_ROWS, OutputChunk, RunInfo, RunRef, RunState,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const MAX_REQUEST_CACHE: usize = 2048;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    Hello {
        protocol: u32,
        node_id: Uuid,
        expected_owner_id: Option<Uuid>,
    },
    Status,
    Create {
        request_id: Uuid,
        spec: CreateSpec,
    },
    List {
        request_id: Uuid,
    },
    Get {
        request_id: Uuid,
        run: RunRef,
    },
    FindOperation {
        request_id: Uuid,
        operation_key: Uuid,
        spec_fingerprint: String,
    },
    Attach {
        request_id: Uuid,
        run: RunRef,
        subscription_id: Uuid,
        after_seq: u64,
        max_bytes: usize,
    },
    Subscribe {
        request_id: Uuid,
        run: RunRef,
        subscription_id: Uuid,
        after_seq: u64,
    },
    KeepAlive {
        request_id: Uuid,
        run: RunRef,
        subscription_id: Uuid,
    },
    Detach {
        request_id: Uuid,
        run: RunRef,
        subscription_id: Uuid,
    },
    Input {
        request_id: Uuid,
        run: RunRef,
        subscription_id: Uuid,
        input_id: Uuid,
        bytes: Vec<u8>,
    },
    Resize {
        request_id: Uuid,
        run: RunRef,
        subscription_id: Uuid,
        cols: u16,
        rows: u16,
    },
    Stop {
        request_id: Uuid,
        run: RunRef,
    },
    RetireIfIdle {
        request_id: Uuid,
    },
}

impl Request {
    pub fn request_id(&self) -> Option<Uuid> {
        match self {
            Self::Hello { .. } | Self::Status => None,
            Self::Create { request_id, .. }
            | Self::List { request_id }
            | Self::Get { request_id, .. }
            | Self::FindOperation { request_id, .. }
            | Self::Attach { request_id, .. }
            | Self::Subscribe { request_id, .. }
            | Self::KeepAlive { request_id, .. }
            | Self::Detach { request_id, .. }
            | Self::Input { request_id, .. }
            | Self::Resize { request_id, .. }
            | Self::Stop { request_id, .. }
            | Self::RetireIfIdle { request_id } => Some(*request_id),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Hello {
        protocol: u32,
        node_id: Uuid,
        owner_id: Uuid,
    },
    Status {
        protocol: u32,
        node_id: Uuid,
        owner_id: Uuid,
        runs: usize,
    },
    Ok {
        request_id: Uuid,
    },
    Error {
        request_id: Option<Uuid>,
        code: ErrorCode,
        message: String,
    },
    Created {
        request_id: Uuid,
        run: RunInfo,
        replayed: bool,
    },
    Listed {
        request_id: Uuid,
        runs: Vec<RunInfo>,
    },
    Found {
        request_id: Uuid,
        run: RunInfo,
    },
    OperationFound {
        request_id: Uuid,
        owner_id: Uuid,
        run: RunInfo,
    },
    OperationNotFound {
        request_id: Uuid,
        owner_id: Uuid,
    },
    OperationPending {
        request_id: Uuid,
        owner_id: Uuid,
    },
    Subscribed {
        request_id: Uuid,
        subscription_id: Uuid,
        run: RunRef,
        first_available_seq: u64,
        next_seq: u64,
        gap: bool,
    },
    RetireResult {
        request_id: Uuid,
        owner_id: Uuid,
        retired: bool,
        active_runs: Vec<RunRef>,
        creating: bool,
    },
    Output {
        request_id: Uuid,
        run: RunRef,
        first_available_seq: u64,
        next_seq: u64,
        gap: bool,
        chunks: Vec<OutputChunk>,
        exited: Option<ExitInfo>,
    },
    InputAccepted {
        request_id: Uuid,
        input_id: Uuid,
        accepted_bytes: usize,
    },
    Resized {
        request_id: Uuid,
        applied: bool,
        cols: u16,
        rows: u16,
        error: Option<String>,
    },
    Stopped {
        request_id: Uuid,
        run: RunRef,
        stopped: bool,
    },
}

impl Response {
    pub fn request_id(&self) -> Option<Uuid> {
        match self {
            Self::Hello { .. } | Self::Status { .. } => None,
            Self::Ok { request_id }
            | Self::Created { request_id, .. }
            | Self::Listed { request_id, .. }
            | Self::Found { request_id, .. }
            | Self::OperationFound { request_id, .. }
            | Self::OperationNotFound { request_id, .. }
            | Self::OperationPending { request_id, .. }
            | Self::Subscribed { request_id, .. }
            | Self::RetireResult { request_id, .. }
            | Self::Output { request_id, .. }
            | Self::InputAccepted { request_id, .. }
            | Self::Resized { request_id, .. }
            | Self::Stopped { request_id, .. } => Some(*request_id),
            Self::Error { request_id, .. } => *request_id,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    Unavailable,
    NotFound,
    Conflict,
    AlreadyExists,
    Internal,
    ProtocolMismatch,
}

#[derive(Default)]
pub struct RequestCache {
    entries: BTreeMap<Uuid, ([u8; 32], Response)>,
    order: VecDeque<Uuid>,
}

impl RequestCache {
    pub fn get(&self, id: Uuid, fingerprint: &[u8; 32]) -> Result<Option<Response>> {
        match self.entries.get(&id) {
            Some((stored, response)) if stored == fingerprint => Ok(Some(response.clone())),
            Some(_) => bail!("request_id reused with different request"),
            None => Ok(None),
        }
    }

    pub fn insert(&mut self, id: Uuid, fingerprint: [u8; 32], response: Response) {
        if self.entries.insert(id, (fingerprint, response)).is_none() {
            self.order.push_back(id);
        }
        while self.order.len() > MAX_REQUEST_CACHE {
            if let Some(expired) = self.order.pop_front() {
                self.entries.remove(&expired);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn legacy_run_and_output_json_stay_compatible() {
        let wire = serde_json::json!({
            "kind": "output",
            "request_id": "00000000-0000-0000-0000-000000000001",
            "run": {
                "instance_id": "terminal.pty:00000000-0000-0000-0000-000000000002",
                "run_id": "00000000-0000-0000-0000-000000000002"
            },
            "first_available_seq": 1,
            "next_seq": 2,
            "gap": false,
            "chunks": [{"seq": 1, "bytes": [0, 255]}],
            "exited": {"code": 37, "signal": null, "stopped": false}
        });
        let response: Response = serde_json::from_value(wire.clone()).unwrap();
        assert!(
            matches!(&response, Response::Output { run, .. } if *run == RunRef::new(run.run_id))
        );
        assert_eq!(serde_json::to_value(response).unwrap(), wire);
    }

    #[test]
    fn request_cache_replays_exact_request_and_rejects_key_reuse() {
        let mut cache = RequestCache::default();
        let id = Uuid::new_v4();
        let first = Sha256::digest(b"one").into();
        let second = Sha256::digest(b"two").into();
        let response = Response::Ok { request_id: id };
        cache.insert(id, first, response.clone());
        assert!(matches!(
            cache.get(id, &first).unwrap(),
            Some(Response::Ok { .. })
        ));
        assert!(cache.get(id, &second).is_err());
    }
}
