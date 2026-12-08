//! 串行占用账本、清理策略和分页读取。

use super::*;
use std::{collections::BTreeSet, path::PathBuf, time::Instant};

const CLEANUP_RETRY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Run {
    enabled: bool,
    started_here: bool,
    progress: Option<Arc<Mutex<Progress>>>,
    state: Snapshot,
    checkpoint: Option<(Record, u64, Snapshot)>,
    segments: BTreeMap<u64, Segment>,
}

struct Segment {
    order: u64,
    last: u64,
    file: Record,
}

pub(super) struct Store {
    root: PathBuf,
    pub config: LogConfig,
    limits: (u64, u64),
    pub disk: Option<Disk>,
    runs: BTreeMap<Key, Run>,
    orders: BTreeMap<u64, (Key, u64)>,
    instance_orders: BTreeMap<Uuid, BTreeSet<u64>>,
    next_order: u64,
    pub used: u64,
    by_instance: BTreeMap<Uuid, u64>,
    blocked: BTreeMap<(Key, u64), Instant>,
    residuals: BTreeMap<(Key, u64), Record>,
    last_open_attempt: std::time::Instant,
}

impl Store {
    pub fn open(root: &Path, config: LogConfig) -> Self {
        let mut store = Self {
            root: root.to_owned(),
            config,
            limits: config.limits().unwrap(),
            disk: None,
            runs: BTreeMap::new(),
            orders: BTreeMap::new(),
            instance_orders: BTreeMap::new(),
            next_order: 1,
            used: 0,
            by_instance: BTreeMap::new(),
            blocked: BTreeMap::new(),
            residuals: BTreeMap::new(),
            last_open_attempt: std::time::Instant::now(),
        };
        store.try_open();
        store.maintain(now_ms());
        store.set_policy(config, store.limits);
        store
    }

    fn try_open(&mut self) {
        self.last_open_attempt = std::time::Instant::now();
        let result = Disk::open(&self.root).and_then(|disk| {
            let files = disk.entries()?.collect::<io::Result<Vec<_>>>()?;
            Ok((disk, files))
        });
        let Ok((disk, files)) = result else {
            return;
        };
        self.used = disk::MARKER_LEN as u64;
        for entry in files {
            let name = entry.file_name();
            let Some((key, blob)) = name.to_str().and_then(disk::parse_name) else {
                continue;
            };
            match blob {
                Blob::Meta => match disk.read_meta(key) {
                    Ok((record, version, state)) => {
                        self.add(key, record.len);
                        let run = self.runs.entry(key).or_default();
                        run.enabled = true;
                        run.state.exit = state.exit;
                        run.state.complete = state.complete;
                        run.state.sequence = run.state.sequence.max(state.sequence);
                        run.state.dropped = state.dropped;
                        run.state.fault |= state.fault;
                        run.checkpoint = Some((record, version, state));
                    }
                    Err(e) => self.inspect_recovery_failure(&disk, key, blob, e),
                },
                Blob::Segment(order) => match disk.read_segment(key, order, None) {
                    Ok((record, chunks)) if !self.orders.contains_key(&order) => {
                        self.next_order = self.next_order.max(order.saturating_add(1));
                        self.index(key, order, record, &chunks);
                    }
                    Ok((record, _)) => {
                        // 重复节点序号是异常，不把另一份可读的记录当作残片删除。
                        self.add(key, record.len);
                        self.mark_unavailable(key);
                    }
                    Err(e) => self.inspect_recovery_failure(&disk, key, blob, e),
                },
            }
        }
        for run in self
            .runs
            .values_mut()
            .filter(|run| run.progress.is_none() && !run.state.complete)
        {
            // 所有者意外退出后最后尚未写盘的序号和真实退出时间不可推断。
            run.state.fault = true;
        }
        self.disk = Some(disk);
    }

    fn inspect_recovery_failure(&mut self, disk: &Disk, key: Key, blob: Blob, error: io::Error) {
        match error.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                if let Ok(record) = disk.owned_residual(key, blob) {
                    self.track_residual(key, blob, record);
                }
            }
            io::ErrorKind::NotFound => (),
            _ => self.mark_unavailable(key),
        }
    }

    fn mark_unavailable(&mut self, key: Key) {
        let run = self.runs.entry(key).or_default();
        run.enabled = true;
        run.state.fault = true;
    }

    fn track_residual(&mut self, key: Key, blob: Blob, record: Record) {
        let id = match blob {
            Blob::Meta => 0,
            Blob::Segment(id) => id,
        };
        // 不用新文件的身份替换旧记录，否则稍后的重试可能认领替换文件。
        if !self.residuals.contains_key(&(key, id)) {
            self.add(key, record.len);
            self.residuals.insert((key, id), record);
        }
        let run = self.runs.entry(key).or_default();
        run.enabled = true;
        run.state.fault = true;
    }

    fn cleanup_failed(&mut self, key: Key, id: u64) {
        self.blocked
            .insert((key, id), Instant::now() + CLEANUP_RETRY);
        self.runs.get_mut(&key).unwrap().state.fault = true;
    }

    pub(super) fn retry_cleanup(&mut self, now: Instant) {
        self.blocked.retain(|_, retry_after| *retry_after > now);
        let Some(disk) = self.disk.as_ref() else {
            return;
        };
        let attempted: Vec<_> = self
            .residuals
            .iter()
            .filter_map(|(&(key, id), record)| {
                if self.blocked.contains_key(&(key, id)) {
                    return None;
                }
                let blob = if id == 0 {
                    Blob::Meta
                } else {
                    Blob::Segment(id)
                };
                Some(((key, id), disk.remove(key, blob, record)))
            })
            .collect();
        for ((key, id), result) in attempted {
            if result.is_err_and(|e| e.kind() != io::ErrorKind::NotFound) {
                self.cleanup_failed(key, id);
            } else {
                let record = self.residuals.remove(&(key, id)).unwrap();
                self.subtract(key, record.len);
            }
        }
    }

    pub fn begin(&mut self, key: Key, enabled: bool) -> Arc<Mutex<Progress>> {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let run = self.runs.entry(key).or_default();
        run.enabled = enabled;
        run.started_here = true;
        run.progress = Some(progress.clone());
        progress
    }

    fn add(&mut self, key: Key, bytes: u64) {
        self.used = self.used.saturating_add(bytes);
        let total = self.by_instance.entry(key.0).or_default();
        *total = total.saturating_add(bytes);
    }

    fn subtract(&mut self, key: Key, bytes: u64) {
        self.used -= bytes;
        let total = self.by_instance.get_mut(&key.0).unwrap();
        *total -= bytes;
        if *total == 0 {
            self.by_instance.remove(&key.0);
        }
    }

    fn index(&mut self, key: Key, order: u64, file: Record, batch: &[Captured]) {
        let first = batch.first().unwrap().sequence;
        let last = batch.last().unwrap().sequence;
        self.add(key, file.len);
        let run = self.runs.entry(key).or_default();
        run.enabled = true;
        run.state.sequence = run.state.sequence.max(last);
        run.segments.insert(first, Segment { order, last, file });
        self.orders.insert(order, (key, first));
        self.instance_orders.entry(key.0).or_default().insert(order);
    }

    fn remove_segment(&mut self, key: Key, first: u64) -> bool {
        let segment = &self.runs[&key].segments[&first];
        let order = segment.order;
        if self.blocked.contains_key(&(key, order)) {
            return false;
        }
        let result = self
            .disk
            .as_ref()
            .unwrap()
            .remove(key, Blob::Segment(order), &segment.file);
        if result
            .as_ref()
            .is_err_and(|e| e.kind() != io::ErrorKind::NotFound)
        {
            self.cleanup_failed(key, order);
            return false;
        }
        let segment = self
            .runs
            .get_mut(&key)
            .unwrap()
            .segments
            .remove(&first)
            .unwrap();
        self.orders.remove(&order);
        let orders = self.instance_orders.get_mut(&key.0).unwrap();
        orders.remove(&order);
        if orders.is_empty() {
            self.instance_orders.remove(&key.0);
        }
        self.blocked.remove(&(key, order));
        self.subtract(key, segment.file.len);
        true
    }

    fn remove_meta(&mut self, key: Key) -> bool {
        if self.blocked.contains_key(&(key, 0))
            || self
                .residuals
                .range((key, 0)..=(key, u64::MAX))
                .next()
                .is_some()
        {
            return false;
        }
        let run = &self.runs[&key];
        if let Some((file, _, _)) = &run.checkpoint {
            let result = self.disk.as_ref().unwrap().remove(key, Blob::Meta, file);
            if result
                .as_ref()
                .is_err_and(|e| e.kind() != io::ErrorKind::NotFound)
            {
                self.cleanup_failed(key, 0);
                return false;
            }
            self.subtract(key, file.len);
        }
        self.blocked.remove(&(key, 0));
        self.runs.remove(&key);
        true
    }

    pub(super) fn purge_instance(&mut self, instance: Uuid) -> io::Result<usize> {
        let keys: Vec<_> = self
            .runs
            .keys()
            .copied()
            .filter(|key| key.0 == instance)
            .collect();
        let verify = |store: &Self| -> io::Result<usize> {
            let disk = store
                .disk
                .as_ref()
                .ok_or_else(|| io::Error::other("原日志目录身份不可用"))?;
            let prefix = format!("run-{}-", instance.simple());
            let mut count = 0;
            for item in disk.entries()? {
                let name = item?.file_name();
                let Some(name) = name.to_str().filter(|s| s.starts_with(&prefix)) else {
                    continue;
                };
                let tracked = disk::parse_name(name).and_then(|(key, blob)| {
                    let items = store.runs.get(&key)?;
                    match blob {
                        Blob::Meta => items.checkpoint.as_ref().map(|(r, _, _)| r),
                        Blob::Segment(order) => items
                            .segments
                            .values()
                            .find(|s| s.order == order)
                            .map(|s| &s.file),
                    }
                });
                if tracked.is_none() {
                    return Err(io::Error::other("存在无法核实归属的实例日志，已保留"));
                }
                count += 1;
            }
            Ok(count)
        };
        if keys.iter().any(|key| {
            self.runs[key].progress.as_ref().is_some_and(|p| {
                let state = p.lock().unwrap();
                state.active_drains != 0 || state.pending != 0 || state.exit.is_none()
            })
        }) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "实例日志采集尚未收尾，请等结束后重试",
            ));
        }
        let count = verify(self)?;
        for key in keys {
            let entries: Vec<_> = self.runs[&key].segments.keys().copied().collect();
            if entries
                .into_iter()
                .any(|first| !self.remove_segment(key, first))
                || !self.remove_meta(key)
            {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "日志有未清项；已清理部分不回退，按原实例核对",
                ));
            }
        }
        if verify(self).map_err(|e| io::Error::new(io::ErrorKind::ConnectionAborted, e))? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "仍有实例日志，不能确认清理完成",
            ));
        }
        Ok(count)
    }

    fn oldest(&self, instance: Option<Uuid>) -> Option<(Key, u64)> {
        let eligible = |order: &u64, key| !self.blocked.contains_key(&(key, *order));
        if let Some(id) = instance {
            self.instance_orders.get(&id)?.iter().find_map(|order| {
                let (key, first) = self.orders[order];
                eligible(order, key).then_some((key, first))
            })
        } else {
            self.orders
                .iter()
                .find_map(|(order, &(key, first))| eligible(order, key).then_some((key, first)))
        }
    }

    fn reclaim(
        &mut self,
        instance: Option<Uuid>,
        limit: u64,
        reserve: u64,
        keep: Option<Key>,
    ) -> bool {
        if limit == 0 {
            return true;
        }
        if reserve > limit {
            return false;
        }
        loop {
            let used = instance.map_or(self.used, |id| {
                self.by_instance.get(&id).copied().unwrap_or(0)
            });
            if used <= limit - reserve {
                return true;
            }
            if let Some((key, first)) = self.oldest(instance) {
                self.remove_segment(key, first);
                continue;
            }
            let empty = self
                .runs
                .iter()
                .filter_map(|(&key, run)| {
                    (Some(key) != keep
                        && instance.is_none_or(|id| id == key.0)
                        && run.segments.is_empty()
                        && run.checkpoint.is_some()
                        && !self.blocked.contains_key(&(key, 0))
                        && self
                            .residuals
                            .range((key, 0)..=(key, u64::MAX))
                            .next()
                            .is_none())
                    .then_some(
                        run.state
                            .exit
                            .filter(|_| run.state.complete)
                            .map(|exit| (exit, key)),
                    )
                    .flatten()
                })
                .min();
            if let Some((_, key)) = empty {
                self.remove_meta(key);
            } else {
                return false;
            }
        }
    }

    fn reserve(&mut self, key: Key, bytes: u64) -> bool {
        self.disk.is_some()
            && self.reclaim(Some(key.0), self.limits.0, bytes, Some(key))
            && self.reclaim(None, self.limits.1, bytes, Some(key))
    }

    pub fn set_policy(&mut self, config: LogConfig, limits: (u64, u64)) {
        self.config = config;
        self.limits = limits;
        self.enforce_limits();
    }

    fn enforce_limits(&mut self) {
        if self.disk.is_none() {
            return;
        }
        let ids = self.by_instance.keys().copied().collect::<Vec<_>>();
        for id in ids {
            self.reclaim(Some(id), self.limits.0, 0, None);
        }
        self.reclaim(None, self.limits.1, 0, None);
    }

    fn ensure_meta(&mut self, key: Key) -> bool {
        if self.runs[&key].checkpoint.is_some() {
            return true;
        }
        if self.residuals.contains_key(&(key, 0)) || !self.reserve(key, disk::META_LEN) {
            return false;
        }
        let state = self.runs[&key].state;
        match self.disk.as_ref().unwrap().create_meta(key, state) {
            Ok(record) => {
                self.add(key, record.len);
                self.runs.get_mut(&key).unwrap().checkpoint = Some((record, 1, state));
                true
            }
            Err(e) => {
                if e.kind() != io::ErrorKind::AlreadyExists
                    && let Ok(record) = self.disk.as_ref().unwrap().owned_residual(key, Blob::Meta)
                {
                    self.track_residual(key, Blob::Meta, record);
                }
                false
            }
        }
    }

    pub fn record_batch(&mut self, key: Key, batch: Vec<Captured>) {
        let Some(run) = self.runs.get(&key) else {
            return;
        };
        if !run.enabled {
            return;
        }
        let count = batch.len();
        let last = batch.last().unwrap().sequence;
        let order = self.next_order;
        let mut written = false;
        if let Some(next) = order.checked_add(1)
            && self.ensure_meta(key)
            && self.reserve(key, Disk::segment_len(&batch))
        {
            self.next_order = next;
            let disk = self.disk.as_ref().unwrap();
            match disk.write_segment(key, order, &batch) {
                Ok(record) => {
                    self.index(key, order, record, &batch);
                    written = true;
                }
                Err(e) => {
                    let blob = Blob::Segment(order);
                    if e.kind() != io::ErrorKind::AlreadyExists
                        && let Ok(record) = disk.owned_residual(key, blob)
                    {
                        self.track_residual(key, blob, record);
                    }
                }
            }
        }
        let run = self.runs.get_mut(&key).unwrap();
        let mut p = run.progress.as_ref().unwrap().lock().unwrap();
        p.pending = p.pending.saturating_sub(count);
        run.state.sequence = run.state.sequence.max(last);
        if !written {
            p.dropped = p.dropped.saturating_add(count as u64);
            run.state.fault = true;
        }
    }

    pub fn maintain(&mut self, time: u64) {
        if self.disk.is_none() && self.last_open_attempt.elapsed() >= Duration::from_secs(5) {
            self.try_open();
        }
        self.retry_cleanup(Instant::now());
        let keys = self.runs.keys().copied().collect::<Vec<_>>();
        for key in keys {
            let Some(run) = self.runs.get_mut(&key) else {
                continue;
            };
            if let Some(progress) = &run.progress {
                let p = progress.lock().unwrap();
                run.state.exit = p.exit;
                run.state.complete = p.exit.is_some() && p.pending == 0 && p.active_drains == 0;
                if p.pending == 0 {
                    run.state.sequence = p.sequence;
                }
                run.state.dropped = p.dropped;
                run.state.fault |= p.read_fault;
                if run.state.complete {
                    drop(p);
                    run.progress = None;
                }
            }
            if run
                .state
                .exit
                .is_some_and(|exit| time.saturating_sub(exit) >= RETENTION_MS)
            {
                let files = run.segments.keys().copied().collect::<Vec<_>>();
                for first in files {
                    self.remove_segment(key, first);
                }
                if self.runs[&key].segments.is_empty() {
                    self.remove_meta(key);
                }
                continue;
            }
            // 仅在内存中报告残片故障，不为仅由残片发现的运行重建索引。
            if run.enabled
                && (run.started_here || run.checkpoint.is_some() || !run.segments.is_empty())
                && run.state != run.checkpoint.as_ref().map_or(Snapshot::default(), |m| m.2)
            {
                if !self.ensure_meta(key) {
                    self.runs.get_mut(&key).unwrap().state.fault = true;
                    continue;
                }
                let run = self.runs.get_mut(&key).unwrap();
                let (file, version, stored) = run.checkpoint.as_mut().unwrap();
                if *stored != run.state {
                    if let Some(next) = version.checked_add(1)
                        && self
                            .disk
                            .as_ref()
                            .unwrap()
                            .checkpoint(key, file, next, run.state)
                            .is_ok()
                    {
                        *version = next;
                        *stored = run.state;
                    } else {
                        run.state.fault = true;
                    }
                }
            }
        }
        self.enforce_limits();
    }

    pub fn query(&self, key: Key, after: u64, max_bytes: usize) -> Option<LogPage> {
        let run = self.runs.get(&key)?;
        let state = run.state;
        let mut page = LogPage {
            enabled: run.enabled,
            complete: state.complete,
            exited_at_ms: state.exit,
            high_water_sequence: (state.sequence != 0).then(|| state.sequence.to_string()),
            first_available_sequence: None,
            last_available_sequence: None,
            next_after_sequence: after.to_string(),
            gap: false,
            unavailable: run.enabled && (state.fault || self.disk.is_none()),
            has_more: false,
            dropped_chunks: state.dropped.to_string(),
            minimum_next_bytes: None,
            chunks: Vec::new(),
        };
        let Some(disk) = &self.disk else {
            page.gap = state.sequence > after;
            return Some(page);
        };
        let read = |segment: &Segment| {
            disk.read_segment(key, segment.order, Some(&segment.file))
                .map(|(_, data)| data)
        };
        // 两端都用实际存在、校验通过的文件，而不是用已回收的逻辑序号。
        let mut first =
            run.segments
                .values()
                .take(MAX_QUERY_CHUNKS)
                .filter_map(|segment| match read(segment) {
                    Ok(chunks) => chunks.first().map(|chunk| chunk.sequence.to_string()),
                    Err(_) => {
                        page.unavailable = true;
                        None
                    }
                });
        page.first_available_sequence = first.next();
        let mut last = run
            .segments
            .values()
            .rev()
            .take(MAX_QUERY_CHUNKS)
            .filter_map(|segment| match read(segment) {
                Ok(chunks) => chunks.last().map(|chunk| chunk.sequence.to_string()),
                Err(_) => {
                    page.unavailable = true;
                    None
                }
            });
        page.last_available_sequence = last.next();
        let last_readable = page
            .last_available_sequence
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        page.gap = state.sequence > after.max(last_readable);
        let start = run
            .segments
            .range(..=after)
            .next_back()
            .filter(|(_, segment)| segment.last > after)
            .map_or(after.saturating_add(1), |(first, _)| *first);
        let mut cursor = after;
        let mut bytes = 0;
        for (index, (_, segment)) in run.segments.range(start..).enumerate() {
            if index == MAX_QUERY_CHUNKS {
                page.has_more = true;
                break;
            }
            let chunks = match read(segment) {
                Ok(chunks) => chunks,
                Err(_) => {
                    page.unavailable = true;
                    page.gap = true;
                    cursor = cursor.max(segment.last);
                    continue;
                }
            };
            for chunk in chunks.into_iter().filter(|chunk| chunk.sequence > after) {
                if page.chunks.len() == MAX_QUERY_CHUNKS || bytes + chunk.bytes.len() > max_bytes {
                    page.has_more = true;
                    if page.chunks.is_empty() {
                        page.minimum_next_bytes = Some(chunk.bytes.len());
                    }
                    page.next_after_sequence = cursor.to_string();
                    return Some(page);
                }
                page.gap |= chunk.sequence > cursor.saturating_add(1);
                cursor = chunk.sequence;
                bytes += chunk.bytes.len();
                page.chunks.push(LogChunk {
                    sequence: chunk.sequence.to_string(),
                    stream: match chunk.stream {
                        Stream::Stdout => "stdout",
                        Stream::Stderr => "stderr",
                    },
                    captured_at_ms: chunk.at_ms,
                    data_base64: STANDARD.encode(chunk.bytes),
                });
            }
        }
        if !page.has_more {
            page.gap |= state.sequence > cursor;
            cursor = cursor.max(state.sequence);
        }
        page.next_after_sequence = cursor.to_string();
        Some(page)
    }
}
