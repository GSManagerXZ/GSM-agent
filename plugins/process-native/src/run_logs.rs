//! 普通进程日志：采集线程不拿落盘锁；单节点的账本串行管理所有记录。

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::Path,
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

mod disk;
mod store;
use disk::{Blob, Disk, Record};
use store::Store;

const MIB: u64 = 1024 * 1024;
const CHUNK: usize = 4096;
const BATCH: usize = 16;
const QUEUE: usize = 128;
const MAX_QUERY: usize = 256 * 1024;
const MAX_QUERY_CHUNKS: usize = 128;
const TICK: Duration = Duration::from_millis(100);
const RETENTION_MS: u64 = 72 * 60 * 60 * 1000;
type Key = (Uuid, Uuid);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct LogConfig {
    #[serde(rename = "instanceLogLimitMiB")]
    pub instance_log_limit_mib: u64,
    #[serde(rename = "nodeLogLimitMiB")]
    pub node_log_limit_mib: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            instance_log_limit_mib: 6,
            node_log_limit_mib: 512,
        }
    }
}

impl LogConfig {
    pub fn validate(self) -> io::Result<()> {
        self.limits().map(|_| ())
    }

    fn limits(self) -> io::Result<(u64, u64)> {
        fn bytes(mib: u64) -> io::Result<u64> {
            mib.checked_mul(MIB)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "日志 MiB 配额换算溢出"))
        }
        Ok((
            bytes(self.instance_log_limit_mib)?,
            bytes(self.node_log_limit_mib)?,
        ))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogPage {
    pub enabled: bool,
    pub exited_at_ms: Option<u64>,
    pub complete: bool,
    pub high_water_sequence: Option<String>,
    pub first_available_sequence: Option<String>,
    pub last_available_sequence: Option<String>,
    pub next_after_sequence: String,
    pub gap: bool,
    pub has_more: bool,
    pub unavailable: bool,
    pub dropped_chunks: String,
    pub minimum_next_bytes: Option<usize>,
    pub chunks: Vec<LogChunk>,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogChunk {
    pub sequence: String,
    pub stream: &'static str,
    pub captured_at_ms: u64,
    pub data_base64: String,
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

struct Captured {
    sequence: u64,
    stream: Stream,
    at_ms: u64,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Snapshot {
    sequence: u64,
    dropped: u64,
    exit: Option<u64>,
    complete: bool,
    fault: bool,
}

#[derive(Default)]
struct Progress {
    sequence: u64,
    pending: usize,
    dropped: u64,
    active_drains: u8,
    started: bool,
    exit: Option<u64>,
    read_fault: bool,
}

#[derive(Clone)]
pub struct RunLogs {
    store: Arc<Mutex<Store>>,
    tx: SyncSender<(Key, Captured)>,
}

#[derive(Clone)]
pub struct RunCapture {
    key: Key,
    enabled: bool,
    progress: Arc<Mutex<Progress>>,
    tx: SyncSender<(Key, Captured)>,
}

impl RunLogs {
    pub fn open(root: &Path, config: LogConfig) -> io::Result<Self> {
        config.validate()?;
        let store = Arc::new(Mutex::new(Store::open(root, config)));
        let (tx, rx) = mpsc::sync_channel::<(Key, Captured)>(QUEUE);
        let shared = store.clone();
        thread::Builder::new()
            .name("native-log-writer".into())
            .spawn(move || {
                let mut last_checkpoint = std::time::Instant::now();
                loop {
                    match rx.recv_timeout(TICK) {
                        Ok((key, data)) => {
                            let mut batches = vec![(key, vec![data])];
                            for (key, data) in rx.try_iter().take(BATCH - 1) {
                                let (last_key, last) = batches.last_mut().unwrap();
                                if *last_key == key {
                                    last.push(data);
                                } else {
                                    batches.push((key, vec![data]));
                                }
                            }
                            let mut store = shared.lock().unwrap();
                            for (key, batch) in batches {
                                store.record_batch(key, batch);
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => (),
                        Err(RecvTimeoutError::Disconnected) => {
                            shared.lock().unwrap().maintain(now_ms());
                            break;
                        }
                    }
                    if last_checkpoint.elapsed() >= TICK {
                        shared.lock().unwrap().maintain(now_ms());
                        last_checkpoint = std::time::Instant::now();
                    }
                }
            })?;
        Ok(Self { store, tx })
    }

    pub fn config(&self) -> LogConfig {
        self.store.lock().unwrap().config
    }

    pub fn apply(&self, config: LogConfig) -> io::Result<LogConfig> {
        let limits = config.limits()?;
        let mut store = self.store.lock().unwrap();
        store.set_policy(config, limits);
        Ok(store.config)
    }

    pub fn purge_instance(&self, instance: Uuid) -> io::Result<usize> {
        self.store.lock().unwrap().purge_instance(instance)
    }

    pub fn begin(&self, instance_id: Uuid, run_id: Uuid, enabled: bool) -> RunCapture {
        let key = (instance_id, run_id);
        let progress = self.store.lock().unwrap().begin(key, enabled);
        RunCapture {
            key,
            enabled,
            progress,
            tx: self.tx.clone(),
        }
    }

    pub fn query(
        &self,
        instance_id: Uuid,
        run_id: Uuid,
        after_sequence: u64,
        max_bytes: usize,
    ) -> io::Result<Option<LogPage>> {
        if !(1..=MAX_QUERY).contains(&max_bytes) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "日志读取上限必须为 1 到 262144 字节",
            ));
        }
        Ok(self
            .store
            .lock()
            .unwrap()
            .query((instance_id, run_id), after_sequence, max_bytes))
    }
}

impl RunCapture {
    pub fn spawn_drains(
        &self,
        stdout: impl Read + Send + 'static,
        stderr: impl Read + Send + 'static,
    ) -> io::Result<()> {
        {
            let mut p = self.progress.lock().unwrap();
            if p.started {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "日志采集已启动",
                ));
            }
            p.started = true;
            p.active_drains = 2;
        }
        let first = self.spawn_one(Stream::Stdout, stdout);
        let second = self.spawn_one(Stream::Stderr, stderr);
        first.and(second)
    }

    fn spawn_one(&self, stream: Stream, mut input: impl Read + Send + 'static) -> io::Result<()> {
        let capture = self.clone();
        let thread = thread::Builder::new()
            .name("native-log-drain".into())
            .spawn(move || {
                let mut buf = [0; CHUNK];
                let read_failed = loop {
                    match input.read(&mut buf) {
                        Ok(0) => break false,
                        Ok(n) if capture.enabled => {
                            let at_ms = now_ms();
                            let mut p = capture.progress.lock().unwrap();
                            if let Some(sequence) = p.sequence.checked_add(1) {
                                p.sequence = sequence;
                                if capture
                                    .tx
                                    .try_send((
                                        capture.key,
                                        Captured {
                                            sequence,
                                            stream,
                                            at_ms,
                                            bytes: buf[..n].to_vec(),
                                        },
                                    ))
                                    .is_ok()
                                {
                                    p.pending += 1;
                                } else {
                                    p.dropped += 1;
                                }
                            } else {
                                p.read_fault = true;
                            }
                        }
                        Ok(_) => (),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                        Err(_) => break true,
                    }
                };
                capture.drain_ended(read_failed);
            });
        if let Err(e) = thread {
            self.drain_ended(true);
            return Err(e);
        }
        Ok(())
    }

    fn drain_ended(&self, failed: bool) {
        let mut p = self.progress.lock().unwrap();
        p.active_drains -= 1;
        p.read_fault |= failed;
    }

    pub fn drains_done(&self) -> bool {
        self.progress.lock().unwrap().active_drains == 0
    }

    pub fn finish(&self, exited_at_ms: u64) {
        self.progress
            .lock()
            .unwrap()
            .exit
            .get_or_insert(exited_at_ms);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
use disk::{MARKER, MARKER_LEN, blob_name};
#[cfg(test)]
mod tests;
