use super::*;
use std::{fs, sync::Barrier};

struct Game {
    dir: tempfile::TempDir,
    scope: DirectoryBinding,
    access: Access,
    id: Uuid,
}

impl Game {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let game = dir.path().join("game");
        fs::create_dir_all(game.join("store/slot/empty"))?;
        fs::create_dir_all(game.join("settings/slot"))?;
        fs::write(game.join("store/slot/data"), b"one")?;
        fs::write(game.join("settings/slot/data"), b"two")?;
        fs::write(game.join("store/other"), b"skip")?;
        #[cfg(windows)]
        let (host, root) = (Access::for_node("backup")?, game.to_str().unwrap());
        #[cfg(target_os = "linux")]
        let (host, root) = (Access::test_executor(dir.path())?, "/game");
        let scope = host.bind_directory(root, &host.generation()?, false, false)?;
        let access = instance::open(&host, &scope)?;
        Ok(Self {
            dir,
            scope,
            access,
            id: Uuid::new_v4(),
        })
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join("game").join(p)
    }
    fn run(&self, op: &str, mut input: Value) -> Result<Value> {
        let params = input.as_object_mut().unwrap();
        params.extend(json!({"scope":self.scope,"edition":"directories","layoutHint":"directories","operation":op,"instanceId":self.id,"libraryId":self.id}).as_object().unwrap().clone());
        params.entry("opId").or_insert(json!(Uuid::new_v4()));
        params.entry("requestId").or_insert(json!(Uuid::new_v4()));
        let req: Request = serde_json::from_value(input)?;
        req.validate()?;
        let state = self.dir.path().join("state");
        let fs = Fs {
            access: &self.access,
            req: &req,
            state: &state,
            context: None,
        };
        if op == "inspect" {
            fs.inspect()
        } else {
            fs.execute()
        }
    }
    fn pack(&self, id: Uuid) -> Value {
        json!({"saveId":id,"opId":Uuid::new_v4(),"requestId":Uuid::new_v4(),"source":"manual","mode":"backup","backupDirectories":["store/slot","settings/slot"]})
    }
    fn item(&self, id: Uuid) -> String {
        format!("{BACKUPS}/{}/items/{id}", self.id)
    }
}

#[test]
fn source_conflicts_are_specific() -> Result<()> {
    for bad in [
        "",
        "/a",
        "./a",
        "../b",
        "a/",
        "a//b",
        "a\\b",
        "a/..",
        "D:/a",
        "a/NUL",
        "a.",
        ".GSM-game-backups/x",
        "a/.gsm-mc-saves/x",
        ".gsm-mc-saves",
    ] {
        assert!(validate_sources(&[bad.into()]).is_err(), "{bad}");
    }
    for other in ["a", "a/b", "A/B", "a/b/c", "A/c"] {
        assert!(validate_sources(&["a/b".into(), other.into()]).is_err());
    }
    validate_sources(&["a/b".into(), "a/c".into(), ".gsm-game-backups-old".into()])?;
    assert!(validate_sources(&[]).is_err());
    let many = (0..65).map(|i| i.to_string()).collect::<Vec<_>>();
    validate_sources(&many[..64])?;
    assert!(validate_sources(&many).is_err());
    Ok(())
}

#[test]
fn multiple_directories_lost_receipt_and_ticket_protected_delete() -> Result<()> {
    let game = Game::new()?;
    let id = Uuid::new_v4();
    let pack = game.pack(id);
    let receipt = game.run("pack", pack.clone())?;
    assert_eq!(receipt["committed"], true);
    assert_eq!(receipt["cleanupPending"], false, "{receipt}");
    assert_eq!(receipt["unpackedBytes"], 6);
    assert_eq!(game.run("pack", pack.clone())?, receipt);
    assert_eq!(
        game.run(
            "recover",
            json!({"targetOpId":pack["opId"],"action":"recheck"})
        )?,
        receipt
    );
    let mut different = pack.clone();
    different["backupDirectories"] = json!(["store"]);
    assert!(game.run("pack", different).is_err());
    assert!(game.run("pack", game.pack(id)).is_err());
    let zip = format!("{}/backup.zip", game.item(id));
    let data = fs::read(game.path(&zip))?;
    assert_eq!(receipt["sha256"], hex::encode(Sha256::digest(&data)));
    let mut archive = zip::ZipArchive::new(io::Cursor::new(data))?;
    assert_eq!(archive.len(), 5);
    assert!(archive.by_name("store/slot/empty/")?.is_dir());
    for (file, expected) in [("store/slot/data", "one"), ("settings/slot/data", "two")] {
        let mut buf = String::new();
        archive.by_name(file)?.read_to_string(&mut buf)?;
        assert_eq!(buf, expected);
    }
    let view = game.run("inspect", json!({"saveId":id}))?;
    assert_eq!(view["items"][0]["metaValid"], true, "{view}");
    assert_eq!(view["items"][0]["sha256"], receipt["sha256"]);
    assert_eq!(
        view["items"][0]["revision"],
        game.access.stat(&zip, &game.scope.generation)?.revision
    );
    let delete = json!({"saveId":id,"expectedSha256":receipt["sha256"]});
    let active = std::sync::Arc::new(());
    let weak = std::sync::Arc::downgrade(&active);
    references::track_save_transfer(&game.scope, &zip, move || weak.strong_count() != 0)?;
    assert!(game.run("delete", delete.clone()).is_err());
    drop(active);
    assert_eq!(game.run("delete", delete)?["committed"], true);
    assert!(!game.path(&game.item(id)).exists());
    assert!(!game.path(ROOT).exists());
    Ok(())
}

#[test]
fn recovery_only_cleans_original_published_objects() -> Result<()> {
    let game = Game::new()?;
    let id = Uuid::new_v4();
    let mut pack = game.pack(id);
    pack["source"] = json!("scheduled");
    let receipt = game.run("pack", pack)?;
    assert_eq!(receipt["source"], "scheduled");
    assert!(
        game.run(
            "delete",
            json!({"saveId":id,"expectedSha256":"0".repeat(64)})
        )
        .is_err()
    );
    let op = Uuid::new_v4();
    crate::saves::tests::FAIL.set("cleanup");
    let deleted = game.run(
        "delete",
        json!({"opId":op,"saveId":id,"expectedSha256":receipt["sha256"]}),
    )?;
    assert_eq!(deleted["committed"], true);
    assert_eq!(deleted["cleanupPending"], true);
    let trash = game.path(&format!("{BACKUPS}/{}/trash/{op}/{id}", game.id));
    fs::write(trash.join("unknown"), b"keep")?;
    let finish = || game.run("recover", json!({"targetOpId":op,"action":"finishCleanup"}));
    assert_eq!(finish()?["cleanupPending"], true);
    assert_eq!(fs::read(trash.join("unknown"))?, b"keep");
    fs::remove_file(trash.join("unknown"))?;
    assert_eq!(finish()?["cleanupPending"], false);
    assert!(!trash.exists());
    assert!(
        game.run("cleanup", json!({"targetOpId":Uuid::new_v4()}))
            .is_err()
    );
    Ok(())
}

#[test]
fn missing_file_or_link_does_not_publish_partial_archive() -> Result<()> {
    let game = Game::new()?;
    let id = Uuid::new_v4();
    for invalid in ["store/absent", "store/other"] {
        let mut pack = game.pack(id);
        pack["backupDirectories"][1] = json!(invalid);
        assert!(game.run("pack", pack).is_err());
    }
    fs::hard_link(game.path("store/other"), game.path("settings/slot/link"))?;
    assert!(game.run("pack", game.pack(id)).is_err());
    assert!(!game.path(&game.item(id)).exists());
    fs::remove_file(game.path("settings/slot/link"))?;
    assert_eq!(game.run("pack", game.pack(id))?["committed"], true);
    Ok(())
}

#[test]
fn nested_libraries_reject_the_whole_backup() -> Result<()> {
    let game = Game::new()?;
    let id = Uuid::new_v4();
    for name in [BACKUPS, ROOT] {
        let path = game.path(&format!("settings/slot/{name}"));
        fs::create_dir(&path)?;
        let error = game.run("pack", game.pack(id)).unwrap_err();
        assert!(format!("{error:#}").contains("受管"), "{error:#}");
        assert!(!game.path(&game.item(id)).exists());
        fs::rename(path, game.path(&format!("settings/slot/{name}-old")))?;
    }
    assert_eq!(game.run("pack", game.pack(id))?["committed"], true);
    Ok(())
}

#[test]
fn simultaneous_publish_and_same_content_replacement() -> Result<()> {
    let game = Game::new()?;
    let id = Uuid::new_v4();
    let gate = Barrier::new(2);
    let run = || {
        let pack = game.pack(id);
        gate.wait();
        game.run("pack", pack)
    };
    let (one, two) = std::thread::scope(|s| {
        let first = s.spawn(run);
        let second = run();
        (first.join().unwrap(), second)
    });
    assert_ne!(one.is_ok(), two.is_ok(), "{one:?} / {two:?}");
    let receipt = one.or(two)?;
    let item = game.path(&game.item(id));
    let del = json!({"saveId":id,"expectedSha256":receipt["sha256"]});
    fs::write(item.join("unknown"), b"keep")?;
    assert!(game.run("delete", del.clone()).is_err());
    assert_eq!(fs::read(item.join("unknown"))?, b"keep");
    fs::remove_file(item.join("unknown"))?;
    fs::rename(item.join("backup.zip"), game.path("old.zip"))?;
    fs::copy(game.path("old.zip"), item.join("backup.zip"))?;
    assert_eq!(
        game.run("inspect", json!({"saveId":id}))?["items"][0]["metaValid"],
        false
    );
    assert!(game.run("delete", del).is_err());
    assert!(item.join("backup.zip").exists());
    Ok(())
}

#[cfg(windows)]
#[test]
fn existing_root_denies_creation_and_recovers() -> Result<()> {
    use std::process::Command;
    let game = Game::new()?;
    let acl = |action: &str, rule: &str| {
        Command::new("icacls")
            .arg(game.path(""))
            .args([action, rule])
            .status()
    };
    assert!(acl("/deny", "*S-1-1-0:(AD)")?.success());
    let failed = game.run("pack", game.pack(Uuid::new_v4()));
    assert!(acl("/remove:d", "*S-1-1-0")?.success());
    let err = failed.unwrap_err();
    assert!(format!("{err:#}").contains("创建存档目录"), "{err:#}");
    assert!(!game.path(BACKUPS).exists());
    assert_eq!(
        game.run("pack", game.pack(Uuid::new_v4()))?["committed"],
        true
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn container_owned_game_root_is_not_writable_by_executor() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
    let game = Game::new()?;
    let root = game.path("");
    let owner = root.metadata()?.uid();
    let mode = if owner == 0 { 0o755 } else { 0o555 };
    fs::set_permissions(&root, fs::Permissions::from_mode(mode))?;
    // 仅测试夹具：root 运行测试时让独立线程及其本地执行器以普通文件身份操作。
    if owner == 0 {
        fs::set_permissions(game.dir.path(), fs::Permissions::from_mode(0o755))?;
        fs::create_dir(game.dir.path().join("state"))?;
        for name in ["state", ".stage"] {
            chown(game.dir.path().join(name), Some(65534), Some(65534))?;
        }
    }
    let failure = std::thread::scope(|s| {
        s.spawn(|| {
            if owner == 0 {
                // setfsuid 只作用于当前线程；线程退出即销毁，不改变测试进程的 UID。
                unsafe {
                    libc::setfsuid(65534);
                }
            }
            assert_eq!(fs::read(game.path("store/slot/data")).unwrap(), b"one");
            game.run("pack", game.pack(Uuid::new_v4())).unwrap_err()
        })
        .join()
        .unwrap()
    });
    assert_eq!(root.metadata()?.uid(), owner);
    assert_eq!(root.metadata()?.mode() & 0o777, mode);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    assert!(
        format!("{failure:#}").contains("创建存档目录"),
        "{failure:#}"
    );
    assert!(!game.path(BACKUPS).exists());
    Ok(())
}
