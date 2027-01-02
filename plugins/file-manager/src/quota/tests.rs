use super::*;
use gsm_file_access::{Change, Publication, WriteMode};
use std::{
    io::{self, Write},
    sync::Barrier,
};

fn ok<T>(result: Result<T, CallError>) -> T {
    result.unwrap_or_else(|e| panic!("{}", e.message))
}

fn enabled_config() -> Config {
    Config {
        storage_quota_enabled: true,
        ..Default::default()
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    host: Access,
    bound: Access,
    q: Arc<Quota>,
    r: Request,
}
impl Fixture {
    fn new(limit: Option<i64>) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("game");
        fs::create_dir(&root)?;
        let q = Quota::open(temp.path())?;
        assert_eq!(q.lock()?.settings()?, (false, 60));
        q.lock()?.configure(&enabled_config(), true)?;
        #[cfg(windows)]
        let (host, path) = (Access::for_node("quota")?, root.to_str().unwrap());
        #[cfg(target_os = "linux")]
        let (host, path) = (Access::test_executor(temp.path())?, "/game");
        let host = host.with_publication(q.clone());
        let scope = host.bind_directory(path, &host.generation()?, false, false)?;
        let bound = host.instance(&scope)?;
        let r = Request {
            target: Target {
                provider: "process.native".into(),
                instance_id: Uuid::new_v4(),
                scope,
            },
            rev: 1,
            quota: limit,
        };
        assert_eq!(ok(q.sync(&host, &r, false))["revision"], "0");
        assert_eq!(ok(q.sync(&host, &r, true))["locked"], limit.is_some());
        Ok(Self {
            _temp: temp,
            root,
            host,
            bound,
            q,
            r,
        })
    }
    fn g(&self) -> &str {
        &self.r.target.scope.generation
    }
    fn status(&self) -> Object {
        ok(self.q.sync(&self.host, &self.r, false))
    }
    fn slice(&self) -> Object {
        ok(self.q.scan(
            &self.host,
            &self.r,
            &TaskContext::cancellation_signal_for_test().0,
        ))
    }
    fn scan(&self) -> Object {
        for _ in 0..100 {
            let out = self.slice();
            if out["scanPending"] == false {
                return out;
            }
        }
        panic!("扫描未在预期片数内完成")
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let mode = match self.bound.stat(path, self.g()) {
            Ok(e) => WriteMode::IfRevision(e.revision),
            Err(e) if e.kind() == io::ErrorKind::NotFound => WriteMode::CreateNew,
            Err(e) => return Err(e),
        };
        let mut writer = self.bound.begin_write(path, self.g(), mode)?;
        writer.write_all(data)?;
        writer.commit().map(drop)
    }
}

#[test]
fn quota_concurrent_ticket_commit_and_text_publish_share_one_gate() -> Result<()> {
    let f = Fixture::new(Some(3))?;
    let rejected = f.write("empty", b"").unwrap_err();
    assert_eq!(rejected.kind(), io::ErrorKind::QuotaExceeded);
    assert!(matches!(
        fs_error(rejected).code,
        gsm_plugin_sdk::CallCode::ResourceExhausted
    ));
    fs::write(f.root.join("start"), b"abc")?;
    assert_eq!(f.scan()["locked"], false);
    let mut a = f.bound.begin_write("direct", f.g(), WriteMode::CreateNew)?;
    let mut b = f.bound.begin_write("proxy", f.g(), WriteMode::CreateNew)?;
    a.write_all(b"1234")?;
    b.write_all(b"5678")?;
    let barrier = Arc::new(Barrier::new(2));
    let handles = [a, b].map(|writer| {
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            barrier.wait();
            writer.commit_before(u64::MAX)
        })
    });
    let results = handles.map(|h| h.join().unwrap());
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter_map(|r| r.as_ref().err())
            .next()
            .unwrap()
            .kind(),
        io::ErrorKind::QuotaExceeded
    );
    let out = f.status();
    assert_eq!(out["usedBytes"], "7");
    assert_eq!(out["locked"], true);
    assert!(f.write("start", b"x").is_err());
    assert!(f.bound.open_read("start", f.g()).is_ok());
    f.bound.delete("start", f.g(), false)?;
    assert_eq!(f.status()["usedBytes"], "4");
    assert_eq!(f.status()["locked"], true);
    f.bound.delete(
        if results[0].is_ok() {
            "direct"
        } else {
            "proxy"
        },
        f.g(),
        false,
    )?;
    assert_eq!(f.status()["locked"], false);
    f.write("start", b"xyz")?;
    f.write("start", b"a")?;
    assert_eq!(f.status()["usedBytes"], "1");
    Ok(())
}

#[test]
fn quota_scan_slices_merge_edits_and_cancel_without_partial_publication() -> Result<()> {
    let f = Fixture::new(None)?;
    for i in 0..32 {
        let dir = f.root.join(format!("dir{i:02}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join("f"), b"z")?;
    }
    fs::create_dir(f.root.join(".gsm-game-backups"))?;
    fs::write(f.root.join(".gsm-game-backups/backup.zip"), b"abc")?;
    fs::hard_link(f.root.join("dir00/f"), f.root.join("link"))?;
    #[cfg(target_os = "linux")]
    std::os::unix::fs::symlink(f.root.join("dir31"), f.root.join("symlink"))?;
    #[cfg(windows)]
    fs::write(
        f.root
            .join(format!(".gsm-stage-{}", Uuid::new_v4().simple())),
        b"temp",
    )?;
    let first = f.slice();
    assert_eq!(first["scanPending"], true);
    assert!(!first.contains_key("usedBytes"));
    f.write("dir31/f", b"changed")?;
    f.write("new", b"1234")?;
    f.bound.delete("dir01/f", f.g(), false)?;
    let final_out = f.scan();
    assert_eq!(final_out["usedBytes"], "45");
    assert_eq!(final_out["scanStatus"], "ready");
    let (ctx, cancel) = TaskContext::cancellation_signal_for_test();
    assert_eq!(f.slice()["scanPending"], true);
    cancel.send(true)?;
    assert!(matches!(
        f.q.scan(&f.host, &f.r, &ctx).unwrap_err().code,
        gsm_plugin_sdk::CallCode::Cancelled
    ));
    let after = f.status();
    assert_eq!(after["scanPending"], false);
    assert_eq!(after["usedBytes"], "45");
    assert_eq!(after["scanStatus"], "stale");
    Ok(())
}

#[test]
fn quota_unknown_receipt_checks_only_pending_path_and_reloads_policy() -> Result<()> {
    let mut f = Fixture::new(Some(3))?;
    f.scan();
    fs::write(f.root.join("external"), b"external")?;
    let e =
        f.q.publish(&f.r.target.scope, Change::Write("pending"), &mut || {
            fs::write(f.root.join("pending"), b"test")?;
            Err(io::ErrorKind::ConnectionAborted.into())
        })
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
    assert!(f.write("blocked", b"x").is_err());
    assert_eq!(f.status()["usedBytes"], "4");
    assert_eq!(f.status()["locked"], true);
    f.r.rev += 1;
    f.r.quota = Some(4);
    assert_eq!(ok(f.q.sync(&f.host, &f.r, true))["locked"], false);
    assert_eq!(ok(f.q.sync(&f.host, &f.r, true))["revision"], "2");
    f.r.quota = None;
    assert!(f.q.sync(&f.host, &f.r, true).is_err());
    f.r.rev = 1;
    assert!(f.q.sync(&f.host, &f.r, true).is_err());
    f.r.rev = 2;
    f.r.quota = Some(4);
    assert_eq!(f.scan()["usedBytes"], "12");
    let reopened = Quota::open(f._temp.path())?;
    assert_eq!(reopened.lock()?.settings()?, (true, 60));
    reopened.lock()?.configure(&enabled_config(), true)?;
    assert_eq!(f.status()["usedBytes"], "12");
    assert!(reopened.check(&f.r.target.scope).is_err());
    let disabled = Config::default();
    f.q.lock()?.configure(&disabled, false)?;
    let restart = Quota::open(f._temp.path())?;
    restart.lock()?.configure(&disabled, true)?;
    restart.check(&f.r.target.scope)?;
    assert_eq!(restart.lock()?.settings()?, (false, 60));
    assert_eq!(f.status()["locked"], false);
    assert_eq!(f.status()["quotaBytes"], "4");
    f.write("disabled", b"x")?;
    f.q.lock()?.configure(&enabled_config(), false)?;
    assert_eq!(f.status()["scanStatus"], "unknown");
    assert!(f.write("blocked", b"x").is_err());
    Ok(())
}

#[test]
fn quota_tree_publication_and_changed_binding_cannot_reuse_old_sample() -> Result<()> {
    let mut f = Fixture::new(Some(3))?;
    f.scan();
    let stage = f.bound.begin_directory("new", f.g())?;
    let mut w = stage.begin_write("child")?;
    w.write_all(b"1234")?;
    w.commit()?;
    assert_eq!(f.status()["usedBytes"], "0");
    stage.commit()?;
    assert_eq!(f.status()["usedBytes"], "4");
    assert!(f.bound.mkdir("locked", f.g()).is_err());
    fs::rename(&f.root, f.root.with_file_name("old"))?;
    fs::create_dir(&f.root)?;
    assert!(f.q.sync(&f.host, &f.r, false).is_err());
    let old = f.r.target.scope.clone();
    f.r.target.scope = f.host.bind_directory(&old.file_path, f.g(), false, false)?;
    assert!(
        f.host
            .instance(&f.r.target.scope)?
            .mkdir("wrong-object", f.g())
            .is_err()
    );
    assert_eq!(f.status()["scope"], json!(old));
    assert!(!f.status().contains_key("usedBytes"));
    assert!(f.q.sync(&f.host, &f.r, true).is_err());
    f.r.rev += 1;
    assert_eq!(ok(f.q.sync(&f.host, &f.r, true))["locked"], true);
    assert_eq!(f.scan()["usedBytes"], "0");
    fs::remove_dir(&f.root)?;
    f.r.rev += 1;
    f.r.quota = None;
    assert_eq!(ok(f.q.sync(&f.host, &f.r, true))["locked"], false);
    Ok(())
}

#[test]
fn quota_large_directory_moves_and_generation_checks() -> Result<()> {
    let mut f = Fixture::new(None)?;
    for n in 0..320 {
        fs::write(f.root.join(format!("{n:03}")), b"x")?;
    }
    assert_eq!(f.scan()["usedBytes"], "320");
    f.bound.rename("000", "new", f.g())?;
    f.write("new", b"123")?;
    assert_eq!(f.status()["usedBytes"], "322");
    f.r.target.scope.generation.push_str("-other");
    assert!(f.q.sync(&f.host, &f.r, false).is_err());
    assert!(
        f.q.scan(
            &f.host,
            &f.r,
            &TaskContext::cancellation_signal_for_test().0
        )
        .is_err()
    );
    assert!(
        f.host
            .metadata_page("", f.g(), &mut MetadataCursor::default())
            .is_err()
    );
    Ok(())
}

#[test]
fn quota_counts_only_published_backup_and_world_then_reverses_once() -> Result<()> {
    let f = Fixture::new(Some(2))?;
    let op = Uuid::new_v4();
    let id = Uuid::new_v4();
    let backup = format!(".gsm-game-backups/{id}");
    let mc = ".gsm-mc-saves";
    let backup_txn = format!("{backup}/txn/{op}/out");
    let item = format!("{backup}/items/{id}");
    let trash = format!("{backup}/trash/{op}/{id}");
    let incoming = format!("{mc}/txn/{op}/new/world");
    let protect = format!("{mc}/txn/{op}/guard");
    let guard = format!("{mc}/items/{id}");
    for path in [&backup_txn, &item, &trash, &incoming, &protect, &guard] {
        fs::create_dir_all(f.root.join(path).parent().unwrap())?;
    }
    fs::create_dir_all(f.root.join(format!("{mc}/exports/{op}")))?;
    assert_eq!(f.scan()["usedBytes"], "0");
    f.write(&format!("{mc}/txn/{op}/in.zip"), b"temporary")?;
    f.write(&format!("{mc}/exports/{op}/world.zip"), b"export")?;
    for (dir, name) in [
        (&backup_txn, "backup.zip"),
        (&incoming, "level.dat"),
        (&protect, "world.zip"),
    ] {
        let stage = f.bound.begin_directory(dir, f.g())?;
        let mut w = stage.begin_write(name)?;
        w.write_all(b"1234")?;
        w.commit()?;
        stage.commit()?;
    }
    assert_eq!(f.status()["usedBytes"], "0");
    assert_eq!(f.scan()["usedBytes"], "0");
    let transfer = |access: &Access, from: &str, to: &str| -> io::Result<()> {
        let proof = access.instance_proof(from, f.g())?;
        access.move_directory(from, to, f.g(), &proof)
    };
    transfer(&f.bound, &backup_txn, &item)?;
    assert_eq!(f.status()["usedBytes"], "4");
    assert_eq!(f.status()["locked"], true);
    let cleanup = f
        .bound
        .clone()
        .with_publication(SaveTransaction::new(&f.q, true));
    transfer(&cleanup, &item, &trash)?;
    assert_eq!(f.status()["usedBytes"], "0");
    f.bound
        .delete(&format!("{trash}/backup.zip"), f.g(), false)?;
    assert_eq!(f.status()["usedBytes"], "0");
    let switching = f
        .bound
        .clone()
        .with_publication(SaveTransaction::new(&f.q, false));
    transfer(&switching, &incoming, "world")?;
    assert_eq!(f.status()["locked"], true);
    assert!(transfer(&f.bound, &protect, &guard).is_err());
    transfer(&switching, &protect, &guard)?;
    assert_eq!(f.status()["usedBytes"], "8");
    assert_eq!(f.scan()["usedBytes"], "8");
    transfer(&switching, &guard, &protect)?;
    transfer(&switching, "world", &incoming)?;
    assert_eq!(f.status()["usedBytes"], "0");
    assert_eq!(f.scan()["usedBytes"], "0");
    for path in [
        "txn/player",
        ".gsm-mc-saves/txn/my-world/x",
        "world/.gsm-mc-saves/txn/user",
        ".gsm-game-backups/not-an-id/txn/file",
    ] {
        assert!(!temporary(path));
    }
    Ok(())
}

#[test]
fn quota_config_and_decimal_wire_boundaries() {
    for minutes in [0, 1, 60, 1440, 1441] {
        let c = Config {
            running_scan_interval_minutes: minutes,
            ..Default::default()
        };
        assert_eq!(c.validate().is_ok(), (1..=1440).contains(&minutes));
    }
    for bad in [
        json!(1),
        json!(null),
        json!("0"),
        json!("+2"),
        json!("001"),
        json!("9223372036854775808"),
    ] {
        assert!(number(Some(bad)).is_err());
    }
    assert_eq!(
        ok(number(Some(json!("9223372036854000000")))),
        9223372036854000000
    );
    assert_eq!(actions().len(), 5);
}
