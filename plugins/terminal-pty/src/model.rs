use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 1;
pub const OUTPUT_CAPACITY_BYTES: usize = 1024 * 1024;
pub const OUTPUT_CHUNK_BYTES: usize = 16 * 1024;
pub const SUBSCRIPTION_TTL_SECS: u64 = 15;
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const MAX_REQUEST_CACHE: usize = 2048;
pub const MAX_OUTPUT_CHUNKS_PER_READ: usize = 128;
pub const MAX_COLS: u16 = 500;
pub const MAX_ROWS: u16 = 300;

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct RunRef {
    pub instance_id: String,
    pub run_id: Uuid,
}

impl RunRef {
    pub fn new(run_id: Uuid) -> Self {
        Self {
            instance_id: format!("terminal.pty:{run_id}"),
            run_id,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateSpec {
    pub operation_key: Uuid,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

impl CreateSpec {
    pub fn validate(&self) -> Result<()> {
        if self.program.trim().is_empty() {
            bail!("program must not be empty");
        }
        if self.program.contains('\0') || self.args.iter().any(|arg| arg.contains('\0')) {
            bail!("program and arguments must not contain NUL");
        }
        if self.cols == 0 || self.cols > MAX_COLS || self.rows == 0 || self.rows > MAX_ROWS {
            bail!("terminal dimensions are outside the supported range");
        }
        if self.cwd.as_ref().is_some_and(|cwd| cwd.contains('\0')) {
            bail!("working directory must not contain NUL");
        }
        Ok(())
    }

    pub fn fingerprint(&self) -> Result<[u8; 32]> {
        let bytes = serde_json::to_vec(self)?;
        Ok(Sha256::digest(bytes).into())
    }
}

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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunInfo {
    pub run: RunRef,
    pub operation_key: Uuid,
    pub program: String,
    pub started_at_unix_ms: u64,
    pub cols: u16,
    pub rows: u16,
    pub state: RunState,
    pub exit: Option<ExitInfo>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Exited,
    Stopping,
    Stopped,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub stopped: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutputChunk {
    pub seq: u64,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct OutputBuffer {
    chunks: VecDeque<OutputChunk>,
    bytes: usize,
    next_seq: u64,
}

impl Default for OutputBuffer {
    fn default() -> Self {
        Self {
            chunks: VecDeque::new(),
            bytes: 0,
            next_seq: 1,
        }
    }
}

impl OutputBuffer {
    pub fn append(&mut self, bytes: Vec<u8>) -> u64 {
        let first_seq = self.next_seq;
        for part in bytes.chunks(OUTPUT_CHUNK_BYTES) {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            let bytes = part.to_vec();
            self.bytes = self.bytes.saturating_add(bytes.len());
            self.chunks.push_back(OutputChunk { seq, bytes });
            while self.bytes > OUTPUT_CAPACITY_BYTES {
                if let Some(removed) = self.chunks.pop_front() {
                    self.bytes = self.bytes.saturating_sub(removed.bytes.len());
                }
            }
        }
        first_seq
    }

    pub fn read_after(
        &self,
        after_seq: u64,
        max_bytes: usize,
    ) -> (u64, u64, bool, Vec<OutputChunk>) {
        let first = self
            .chunks
            .front()
            .map(|chunk| chunk.seq)
            .unwrap_or(self.next_seq);
        let gap = after_seq.saturating_add(1) < first;
        let mut total = 0usize;
        let chunks = self
            .chunks
            .iter()
            .filter(|chunk| chunk.seq > after_seq)
            .take(MAX_OUTPUT_CHUNKS_PER_READ)
            .take_while(|chunk| {
                let accepted = total.saturating_add(chunk.bytes.len()) <= max_bytes;
                if accepted {
                    total += chunk.bytes.len();
                }
                accepted
            })
            .cloned()
            .collect();
        (first, self.next_seq, gap, chunks)
    }
}

impl RunState {
    pub fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Stopping)
    }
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

    fn spec(key: Uuid) -> CreateSpec {
        CreateSpec {
            operation_key: key,
            program: "echo".into(),
            args: vec!["a b".into()],
            cwd: None,
            cols: 80,
            rows: 24,
        }
    }

    #[test]
    fn provider_prefix_and_run_identity_are_stable() {
        let id = Uuid::new_v4();
        let run = RunRef::new(id);
        assert_eq!(run.instance_id, format!("terminal.pty:{id}"));
        assert_eq!(run.run_id, id);
    }

    #[test]
    fn create_spec_uses_separate_arguments_and_validates_dimensions() {
        let value = spec(Uuid::new_v4());
        assert!(value.validate().is_ok());
        assert_eq!(value.args, ["a b"]);
        let mut invalid = value;
        invalid.cols = 0;
        assert!(invalid.validate().is_err());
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

    #[test]
    fn output_buffer_reports_gap_and_respects_cursor_and_budget() {
        let mut buffer = OutputBuffer::default();
        for _ in 0..OUTPUT_CAPACITY_BYTES / 1024 + 2 {
            buffer.append(vec![7; 1024]);
        }
        let (first, next, gap, chunks) = buffer.read_after(0, 2048);
        assert!(gap);
        assert!(first > 1);
        assert_eq!(
            chunks.iter().map(|chunk| chunk.bytes.len()).sum::<usize>(),
            2048
        );
        assert_eq!(chunks[1].seq, chunks[0].seq + 1);
        assert!(next > chunks[1].seq);
    }

    #[test]
    fn output_buffer_marks_oversized_single_chunk_as_unavailable() {
        let mut buffer = OutputBuffer::default();
        buffer.append(vec![1; OUTPUT_CAPACITY_BYTES + 1]);
        let (_, _, _, chunks) = buffer.read_after(0, OUTPUT_CHUNK_BYTES * 2);
        assert_eq!(chunks.len(), 2);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.bytes.len() <= OUTPUT_CHUNK_BYTES)
        );
    }
}
