use super::*;
use std::{
    io::Cursor,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

fn key() -> Key {
    (Uuid::new_v4(), Uuid::new_v4())
}
fn eventually(mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "log state did not converge");
        thread::sleep(Duration::from_millis(10));
    }
}
fn page(logs: &RunLogs, key: Key) -> LogPage {
    logs.query(key.0, key.1, 0, MAX_QUERY).unwrap().unwrap()
}
fn finish(logs: &RunLogs, key: Key, capture: &RunCapture, exit: u64) {
    capture.finish(exit);
    eventually(|| capture.drains_done() && page(logs, key).complete);
}

#[test]
fn config_is_checked_before_replacing_live_policy() {
    let initial: LogConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(
        initial,
        LogConfig {
            instance_log_limit_mib: 6,
            node_log_limit_mib: 512
        }
    );
    assert_eq!(
        serde_json::from_str::<LogConfig>(r#"{"instanceLogLimitMiB":0}"#)
            .unwrap()
            .node_log_limit_mib,
        512
    );
    for invalid in ["-1", "1.5", "1.0", "null", "\"1\""] {
        assert!(
            serde_json::from_str::<LogConfig>(&format!(r#"{{"nodeLogLimitMiB":{invalid}}}"#))
                .is_err()
        );
    }
    let tmp = tempfile::tempdir().unwrap();
    let logs = RunLogs::open(&tmp.path().join("logs"), initial).unwrap();
    assert!(
        logs.apply(LogConfig {
            instance_log_limit_mib: 0,
            node_log_limit_mib: u64::MAX
        })
        .is_err()
    );
    assert_eq!(logs.config(), initial);
}

#[test]
fn two_drains_paginate_and_recover() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    let key = key();
    let logs = RunLogs::open(&path, LogConfig::default()).unwrap();
    let capture = logs.begin(key.0, key.1, true);
    capture
        .spawn_drains(
            Cursor::new(b"stdout evidence"),
            Cursor::new(b"stderr evidence"),
        )
        .unwrap();
    finish(&logs, key, &capture, now_ms());
    let p = page(&logs, key);
    assert_eq!(p.chunks.len(), 2);
    assert!(!p.gap);
    assert_eq!(p.high_water_sequence, Some("2".into()));
    assert!(p.chunks.iter().all(|chunk| chunk.captured_at_ms > 0));
    for (stream, bytes) in [
        ("stdout", &b"stdout evidence"[..]),
        ("stderr", &b"stderr evidence"[..]),
    ] {
        assert!(
            p.chunks.iter().any(|chunk| chunk.stream == stream
                && STANDARD.decode(&chunk.data_base64).unwrap() == bytes)
        );
    }
    let first = logs.query(key.0, key.1, 0, 15).unwrap().unwrap();
    assert_eq!(first.chunks.len(), 1);
    assert!(first.has_more);
    assert_eq!(
        logs.query(key.0, key.1, first.next_after_sequence.parse().unwrap(), 15)
            .unwrap()
            .unwrap()
            .chunks
            .len(),
        1
    );
    assert!(logs.query(key.0, key.1, 0, MAX_QUERY + 1).is_err());
    drop(capture);
    drop(logs);
    let reopened = RunLogs::open(&path, LogConfig::default()).unwrap();
    let restored = page(&reopened, key);
    assert!(restored.complete);
    assert_eq!(restored.chunks, p.chunks);
}

struct Counted {
    left: usize,
    count: Arc<AtomicUsize>,
}
impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.left.min(buf.len());
        self.left -= size;
        self.count.fetch_add(size, Ordering::Relaxed);
        buf[..size].fill(b'A');
        Ok(size)
    }
}

#[test]
fn blocked_writer_and_disabled_run_still_drain_both_streams() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    let logs = RunLogs::open(&path, LogConfig::default()).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    for enabled in [false, true] {
        let key = key();
        let capture = logs.begin(key.0, key.1, enabled);
        let guard = logs.store.lock().unwrap();
        let source = || Counted {
            left: CHUNK * (QUEUE + 32),
            count: count.clone(),
        };
        capture.spawn_drains(source(), source()).unwrap();
        eventually(|| capture.drains_done());
        drop(guard);
        finish(&logs, key, &capture, now_ms());
        let p = page(&logs, key);
        assert_eq!(p.enabled, enabled);
        if enabled {
            assert!(p.gap);
            assert!(p.dropped_chunks.parse::<u64>().unwrap() > 0);
        } else {
            assert!(p.chunks.is_empty());
            assert!(!p.gap);
            assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        }
    }
    assert_eq!(count.load(Ordering::Relaxed), 4 * CHUNK * (QUEUE + 32));
}

#[test]
fn disk_failure_reports_loss_without_claiming_foreign_files() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    fs::create_dir(&path).unwrap();
    let foreign = path.join("business.txt");
    fs::write(&foreign, b"business").unwrap();
    let logs = RunLogs::open(&path, LogConfig::default()).unwrap();
    let key = key();
    let capture = logs.begin(key.0, key.1, true);
    capture
        .spawn_drains(Cursor::new(vec![b'x'; CHUNK * 3]), Cursor::new(b"stderr"))
        .unwrap();
    finish(&logs, key, &capture, now_ms());
    let p = page(&logs, key);
    assert!(p.unavailable && p.gap);
    assert!(p.chunks.is_empty());
    assert_eq!(fs::read(&foreign).unwrap(), b"business");
    assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
}

fn put(logs: &RunLogs, key: Key, bytes: usize) -> RunCapture {
    let capture = logs.begin(key.0, key.1, true);
    // 写路径同步注入，配额用例不受测试机器调度和有界队列丢弃影响。
    let mut store = logs.store.lock().unwrap();
    for sequence in 1..=(bytes / CHUNK) as u64 {
        store.record_batch(
            key,
            vec![Captured {
                sequence,
                stream: Stream::Stdout,
                at_ms: now_ms(),
                bytes: vec![b'x'; CHUNK],
            }],
        );
    }
    capture.progress.lock().unwrap().sequence = (bytes / CHUNK) as u64;
    capture
}

#[test]
fn quotas_are_independent_and_reclaim_oldest_across_generations() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    let logs = RunLogs::open(
        &path,
        LogConfig {
            instance_log_limit_mib: 0,
            node_log_limit_mib: 0,
        },
    )
    .unwrap();
    let oldest = key();
    let same = (oldest.0, Uuid::new_v4());
    let other = key();
    let _a = put(&logs, oldest, 640 * 1024);
    let _b = put(&logs, same, 640 * 1024);
    let _c = put(&logs, other, 640 * 1024);
    let size = || {
        fs::read_dir(&path)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum::<u64>()
    };
    assert!(size() > MIB);
    logs.apply(LogConfig {
        instance_log_limit_mib: 1,
        node_log_limit_mib: 0,
    })
    .unwrap();
    assert!(size() > MIB);
    assert!(page(&logs, oldest).gap);
    assert_eq!(
        page(&logs, same).first_available_sequence.as_deref(),
        Some("1")
    );
    assert_eq!(
        page(&logs, other).first_available_sequence.as_deref(),
        Some("1")
    );
    logs.apply(LogConfig {
        instance_log_limit_mib: 0,
        node_log_limit_mib: 1,
    })
    .unwrap();
    assert!(size() <= MIB);
    assert_eq!(
        page(&logs, other).first_available_sequence.as_deref(),
        Some("1")
    );
    assert_eq!(logs.store.lock().unwrap().used, size());
}

#[test]
fn retention_only_deletes_recognized_records_after_confirmed_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    let business = tmp.path().join("business.txt");
    let key = key();
    let logs = RunLogs::open(
        &path,
        LogConfig {
            instance_log_limit_mib: 0,
            node_log_limit_mib: 0,
        },
    )
    .unwrap();
    fs::write(&business, b"leave me alone").unwrap();
    let capture = logs.begin(key.0, key.1, true);
    capture
        .spawn_drains(Cursor::new(b"expired"), io::empty())
        .unwrap();
    finish(&logs, key, &capture, now_ms());
    let impostor = path.join(blob_name(key, Blob::Segment(u64::MAX)));
    fs::copy(&business, &impostor).unwrap();
    drop(capture);
    drop(logs);
    let restored = RunLogs::open(&path, LogConfig::default()).unwrap();
    assert_eq!(page(&restored, key).chunks.len(), 1);
    restored
        .store
        .lock()
        .unwrap()
        .maintain(now_ms() + RETENTION_MS + 1);
    assert!(restored.query(key.0, key.1, 0, 100).unwrap().is_none());
    assert_eq!(fs::read(&impostor).unwrap(), b"leave me alone");
    assert_eq!(fs::read(&business).unwrap(), b"leave me alone");
}

#[test]
fn cleanup_retries_after_transient_file_hold_without_releasing_budget_early() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    let logs = RunLogs::open(&path, LogConfig::default()).unwrap();
    let run = key();
    let capture = put(&logs, run, CHUNK);
    capture.finish(1);
    let mut store = logs.store.lock().unwrap();
    let segment = path.join(blob_name(run, Blob::Segment(1)));
    #[cfg(windows)]
    let hold = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&segment)
            .unwrap()
    };
    #[cfg(unix)]
    let hold = {
        let hold = tmp.path().join("held-segment");
        fs::hard_link(&segment, &hold).unwrap();
        hold
    };
    let used = store.used;
    store.maintain(RETENTION_MS + 1);
    assert!(segment.is_file());
    assert_eq!(store.used, used);
    assert!(store.query(run, 0, CHUNK).unwrap().unavailable);
    #[cfg(windows)]
    drop(hold);
    #[cfg(unix)]
    fs::remove_file(hold).unwrap();
    store.maintain(RETENTION_MS + 1);
    assert!(segment.is_file(), "cleanup retried before backoff elapsed");
    store.retry_cleanup(Instant::now() + Duration::from_secs(6));
    store.maintain(RETENTION_MS + 1);
    assert!(!segment.exists());
    assert_eq!(store.used, MARKER_LEN as u64);
}

#[test]
fn recovery_reclaims_owned_torn_records_but_preserves_impostors() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    let run = key();
    let store = Store::open(&path, LogConfig::default());
    let disk = store.disk.as_ref().unwrap();
    let torn = [Blob::Meta, Blob::Segment(1)];
    for blob in torn {
        disk.write_torn_prefix(run, blob).unwrap();
    }
    let foreign = path.join(blob_name(run, Blob::Segment(2)));
    fs::write(&foreign, b"foreign file with the same naming convention").unwrap();
    drop(store);
    let store = Store::open(&path, LogConfig::default());
    assert_eq!(store.used, MARKER_LEN as u64);
    assert!(store.query(run, 0, CHUNK).unwrap().unavailable);
    for blob in torn {
        assert!(!path.join(blob_name(run, blob)).exists());
    }
    assert_eq!(
        fs::read(foreign).unwrap(),
        b"foreign file with the same naming convention"
    );
}

#[test]
fn silent_live_run_still_persists_confirmed_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    let run = key();
    let mut store = Store::open(&path, LogConfig::default());
    let progress = store.begin(run, true);
    let exit = now_ms();
    progress.lock().unwrap().exit = Some(exit);
    store.maintain(exit);
    assert_eq!(store.used, MARKER_LEN as u64 + disk::META_LEN);
    drop(store);
    let store = Store::open(&path, LogConfig::default());
    let page = store.query(run, 0, CHUNK).unwrap();
    assert!(page.complete);
    assert_eq!(page.exited_at_ms, Some(exit));
    assert!(page.chunks.is_empty());
    assert!(!page.unavailable);
}

#[test]
fn refuses_hardlinked_store_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("logs");
    drop(RunLogs::open(&path, LogConfig::default()).unwrap());
    let link = tmp.path().join("external");
    fs::hard_link(path.join(MARKER), &link).unwrap();
    let logs = RunLogs::open(&path, LogConfig::default()).unwrap();
    assert!(logs.store.lock().unwrap().disk.is_none());
    assert_eq!(fs::read(link).unwrap().len(), MARKER_LEN);
}
