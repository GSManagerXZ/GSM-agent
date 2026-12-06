use super::*;
use crate::{
    admin::OfflineLease,
    lifecycle::{Change, offline_change},
    store::Manifest,
};
use serde_json::json;
use tokio::process::Command;

#[tokio::test]
async fn offline_uninstall_preserves_live_worker_and_retires_confirmed_exit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = root.path();
    let source = tempfile::tempdir()?;
    write_json(
        &state.join("node-identity.json"),
        &json!({"nodeId": Uuid::new_v4().to_string()}),
    )?;
    let id = "test.retirement";
    let manifest = Manifest {
        plugin_id: id.into(),
        version: "1.0.0".into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        entry: worker_filename().into(),
        ipc_major: 1,
        default_enabled: Some(false),
        ..Manifest::default()
    };
    write_json(&source.path().join("plugin.json"), &manifest)?;
    fs::copy("/bin/sleep", source.path().join(worker_filename()))?;
    let store = Store::new(state);
    let lease = OfflineLease::acquire(state)?.context("node lease unavailable")?;
    assert!(OfflineLease::acquire(state)?.is_none());
    offline_change(
        &lease,
        Change::Apply {
            packages: vec![source.path().to_owned()],
        },
    )
    .await?;
    let package = store.load()?.plugins[id].active.clone();
    let binary = store.verify(&package)?;
    let generation = store.next_generation()?;
    let guard = store.guard_worker(id, generation)?;
    let mut child = Command::new(&binary)
        .arg("120")
        .kill_on_drop(true)
        .spawn()?;
    guard.record_identity(&store, &package, generation, &binary, &child)?;
    let marker = &guard.0;
    let record: Identity = read_json(marker)?;
    assert_eq!(Some(record.pid), child.id());
    assert_eq!(record.start_tick, ProcessStat::read(record.pid)?.start_tick);
    let uninstall = || offline_change(&lease, Change::Uninstall { id: id.into() });
    let error = uninstall().await.err().context("活动进程未受保护")?;
    assert!(format!("{error:#}").contains("原 Worker 进程仍存活"));
    assert!(store.load()?.plugins[id].uninstall_pending);
    assert!(child.try_wait()?.is_none());
    child.kill().await?;

    // 线上清理不凭历史记录推断退出，即使离线核验现在可以确认。
    assert!(store.clear_versions(id).is_err());
    let legacy = store.guard_worker(id, store.next_generation()?)?;
    let error = uninstall().await.err().context("旧空标记未阻止卸载")?;
    assert!(format!("{error:#}").contains("旧版空标记"));
    assert!(marker.is_file() && legacy.0.is_file() && binary.is_file());
    legacy.confirm_exit()?;

    let mut unexpected = record;
    unexpected.node_id = Uuid::new_v4().to_string();
    write_json(marker, &unexpected)?;
    assert!(uninstall().await.is_err());
    assert!(marker.is_file() && binary.is_file());
    unexpected.node_id = node_id(state)?;
    write_json(marker, &unexpected)?;
    let actual_payload = fs::read(&binary)?;
    fs::write(&binary, b"replacement")?;
    assert!(uninstall().await.is_err());
    assert!(marker.is_file() && binary.is_file());
    fs::write(&binary, actual_payload)?;
    assert!(uninstall().await?.plugins.is_empty());
    assert!(!marker.exists() && !binary.exists());
    Ok(())
}

#[test]
fn pid_reuse_boot_scope_and_unreadable_proc_are_distinct() -> Result<()> {
    let pid = std::process::id();
    let mut scope = Scope::current()?;
    scope.machine_id = Some(Uuid::new_v4().simple().to_string());
    let tick = ProcessStat::read(pid)?.start_tick;
    let prior = Scope {
        machine_id: scope.machine_id.clone(),
        boot_id: scope.boot_id.clone(),
        ..scope
    };
    let mut record = Identity {
        version: 1,
        node_id: String::new(),
        plugin_id: String::new(),
        generation: 1,
        package_digest: String::new(),
        binary_sha256: String::new(),
        scope: prior,
        pid,
        start_tick: tick,
    };
    assert!(!record.exited(&scope, observe_process)?);
    record.start_tick += 1;
    assert!(record.exited(&scope, observe_process)?);
    assert!(
        record
            .exited(&scope, |_| Err(
                io::Error::from_raw_os_error(libc::EACCES).into()
            ))
            .is_err()
    );
    scope.boottime_offset.0 += 1;
    assert!(record.exited(&scope, observe_process).is_err());
    scope.pid_namespace += 1;
    assert!(
        record
            .exited(&scope, |_| panic!("不可检查不同命名空间的 PID"))
            .is_err()
    );
    scope.boot_id = Uuid::new_v4().to_string();
    assert!(record.exited(&scope, |_| panic!("确认跨重启时不使用当前 PID"))?);
    scope.machine_id = None;
    assert!(
        record
            .exited(&scope, |_| panic!("不能比对其他机器的 PID"))
            .is_err()
    );
    let invalid = tempfile::NamedTempFile::new()?;
    fs::write(invalid.path(), b"does not come from procfs")?;
    assert!(proc_bytes(invalid.path()).is_err());
    Ok(())
}

#[test]
fn proc_stat_parses_binary_comm_and_rejects_truncated_records() -> Result<()> {
    let mut bytes = b"123 (weird ) \xff) S 45".to_vec();
    for _ in 0..17 {
        bytes.extend_from_slice(b" 0");
    }
    bytes.extend_from_slice(b" 832 0 0\n");
    assert_eq!(
        ProcessStat::parse(123, &bytes)?,
        ProcessStat {
            parent: 45,
            start_tick: 832
        }
    );
    assert!(ProcessStat::parse(124, &bytes).is_err());
    assert!(ProcessStat::parse(123, b"123 (test) R 45 0").is_err());
    Ok(())
}
