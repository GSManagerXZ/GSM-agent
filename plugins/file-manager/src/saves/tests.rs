use super::archive::World;
use super::*;
use zip::write::SimpleFileOptions;

thread_local! {static FAIL:std::cell::Cell<&'static str>=const{std::cell::Cell::new("")};}
pub(super) fn fail(s: &str) -> Result<()> {
    if FAIL.get() == s {
        FAIL.set("");
        bail!("test fault {s}")
    }
    Ok(())
}
pub(super) fn interrupt_after_install() {
    if FAIL.get() == "interrupt" {
        FAIL.set("");
        panic!("simulated crash after installing")
    }
}
pub(super) fn interrupt_after_stage() {
    if FAIL.get() == "interruptStage" {
        FAIL.set("");
        panic!("simulated crash after staging tree publication")
    }
}
pub(super) fn before_target_guard_check(fs: &Fs) -> Result<()> {
    if FAIL.get() == "appearWorld" {
        FAIL.set("");
        let level = fs.current()?;
        let path = inspect::target("world", &level);
        fs.access.mkdir(&path, fs.generation())?;
        let mut writer = fs.access.begin_write(
            &format!("{path}/data"),
            fs.generation(),
            WriteMode::CreateNew,
        )?;
        writer.write_all(b"appeared")?;
        writer.commit()?;
    }
    Ok(())
}
fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(data).unwrap();
    out.finish().unwrap()
}
fn java() -> Vec<u8> {
    gzip(b"\x0a\0\0\x0a\0\x04Data\0\0")
}
fn bedrock() -> Vec<u8> {
    vec![10, 0, 0, 0, 4, 0, 0, 0, 10, 0, 0, 0]
}

#[test]
fn binary_editions_and_bounds() {
    assert!(nbt::validate(&java(), false).is_ok());
    assert!(nbt::validate(&bedrock(), true).is_ok());
    assert!(nbt::validate(&java(), true).is_err());
    assert!(nbt::validate(&bedrock(), false).is_err());
    for data in [
        gzip(&[10, 0, 0, 0]),
        gzip(b"\x0a\0\0\x0a\0\x04Data\x07\0\0\xff\xff\xff\xff\0\0"),
        gzip(&[10, 0, 0].repeat(66)),
        gzip(&vec![0; nbt::MAX + 1]),
    ] {
        assert!(nbt::validate(&data, false).is_err());
    }
    let mut data = bedrock();
    data[4] = 5;
    assert!(nbt::validate(&data, true).is_err());
    data[4] = 4;
    data[8] = 9;
    assert!(nbt::validate(&data, true).is_err());
}
#[test]
fn properties_and_portable_names() -> Result<()> {
    assert_eq!(
        properties::parse(
            "#level-name=a\r\nlevel-name=first\nlevel-\\u006eame : 中\\\n  文\\ Test",
            false
        )?
        .unwrap(),
        "中文 Test"
    );
    assert_eq!(
        properties::parse("level-name= Hello  World ", true)?.unwrap(),
        "Hello  World"
    );
    for name in [
        "",
        "..",
        "a/b",
        "x:y",
        "nul.txt",
        "x\\b",
        "bar.",
        "CON",
        "mods",
        "plugins",
        ".GSM-MC-SAVES",
        "a\0b",
    ] {
        assert!(properties::safe(name).is_err(), "{name}");
    }
    assert!(properties::safe("中文 世界").is_ok());
    Ok(())
}
fn input(entries: &[(&str, &[u8])]) -> Result<File> {
    let mut zip = zip::ZipWriter::new(tempfile::tempfile()?);
    for (name, body) in entries {
        let opts = SimpleFileOptions::default();
        if name.ends_with('/') {
            zip.add_directory(*name, opts)?;
        } else if *name == "link" {
            zip.add_symlink(*name, "../x", opts)?;
        } else {
            zip.start_file(*name, opts)?;
            zip.write_all(body)?;
        }
    }
    let mut f = zip.finish()?;
    f.rewind()?;
    Ok(f)
}
#[test]
fn archive_skips_only_world_root_regular_session_lock() -> Result<()> {
    let j = java();
    let mut w = World::decode(
        input(&[
            ("level.dat", &j),
            ("session.lock", b"lock"),
            (".DS_Store", b"ignored"),
            ("datapacks/session.lock/data/data.mcfunction", b"say hi"),
            ("other/session.lock", b"nested-regular"),
        ])?,
        false,
        false,
    )?;
    assert!(!w.has_part("world/session.lock"));
    assert!(!w.has_part("world/.DS_Store"));
    assert!(w.has_part("world/datapacks/session.lock"));
    assert!(w.has_part("world/datapacks/session.lock/data/data.mcfunction"));
    assert!(w.has_part("world/other/session.lock"));
    let readback = World::decode(w.encode()?, false, true)?;
    assert!(readback.same_content(&w));
    assert!(readback.has_part("world/datapacks/session.lock/data/data.mcfunction"));
    assert!(readback.has_part("world/datapacks/session.lock"));
    assert!(readback.has_part("world/other/session.lock"));

    let mut dir = World::decode(
        input(&[
            ("level.dat", &j),
            ("session.lock/keep.txt", b"directory-not-a-file"),
        ])?,
        false,
        false,
    )?;
    assert!(dir.has_part("world/session.lock/keep.txt"));
    let readback = World::decode(dir.encode()?, false, true)?;
    assert!(readback.same_content(&dir));
    Ok(())
}

#[test]
fn archive_implicit_parent_dirs_stay_consistent_after_ignored_entries() -> Result<()> {
    let j = java();
    let mut w = World::decode(
        input(&[
            ("level.dat", &j),
            ("region/.DS_Store", b"ignored"),
            ("region/r.0.0.mca", b"region"),
        ])?,
        false,
        false,
    )?;
    assert!(w.has_part("world/region"));
    assert!(w.has_part("world/region/r.0.0.mca"));
    assert!(!w.has_part("world/region/.DS_Store"));
    let readback = World::decode(w.encode()?, false, true)?;
    assert!(readback.same_content(&w));
    assert!(readback.has_part("world/region"));

    let mut w = World::decode(
        input(&[
            ("level.dat", &j),
            ("region/r.0.0.mca", b"region"),
            ("region/.DS_Store", b"ignored"),
        ])?,
        false,
        false,
    )?;
    let readback = World::decode(w.encode()?, false, true)?;
    assert!(readback.same_content(&w));
    Ok(())
}

#[test]
fn normalize_recognizes_world_layouts_and_canonical_round_trip() -> Result<()> {
    let java = java();
    for path in ["level.dat", "Map/level.dat"] {
        let mut w = World::decode(input(&[(path, &java), ("__MACOSX/x", b"a")])?, false, false)?;
        assert_eq!(w.layout, "single");
        assert!(World::decode(w.encode()?, false, true)?.same_content(&w));
    }
    let mut w = World::decode(
        input(&[
            ("Paper/X/level.dat", &java),
            ("Paper/X_nether/level.dat", &java),
            ("Paper/X_the_end/level.dat", &java),
        ])?,
        false,
        false,
    )?;
    assert_eq!(w.layout, "split");
    assert_eq!(w.roles.len(), 3);
    assert!(World::decode(w.encode()?, false, true)?.same_content(&w));
    let mut w = World::decode(
        input(&[("worlds/A/level.dat", &bedrock()), ("worlds/A/db/", b"")])?,
        true,
        false,
    )?;
    assert_eq!(w.layout, "bedrock");
    assert!(World::decode(w.encode()?, true, true)?.same_content(&w));
    Ok(())
}
#[test]
fn normalize_rejects_ambiguous_and_unsafe_archives() -> Result<()> {
    let j = java();
    for name in [
        "../escape",
        "link",
        "A/level.dat",
        "mods/bad",
        "server.properties",
        "NUL.txt",
        "bad:a",
        "LEVEL.dat",
        "manifest.json",
    ] {
        assert!(
            World::decode(input(&[("level.dat", &j), (name, &j)])?, false, false).is_err(),
            "{name}"
        );
    }
    for names in [
        vec!["a/level.dat", "b/level.dat"],
        vec!["foo_nether/level.dat"],
        vec!["a/level.dat", "b_nether/level.dat"],
    ] {
        assert!(
            World::decode(
                input(&names.iter().map(|s| (*s, j.as_slice())).collect::<Vec<_>>())?,
                false,
                false
            )
            .is_err()
        );
    }
    assert!(World::decode(input(&[("level.dat", &bedrock())])?, true, false).is_err());
    let mut f = input(&[("level.dat", &j)])?;
    let mut data = vec![];
    f.read_to_end(&mut data)?;
    let pos = data.windows(4).position(|s| s == b"PK\x01\x02").unwrap();
    data[6] |= 1;
    data[pos + 8] |= 1;
    f.rewind()?;
    f.write_all(&data)?;
    f.rewind()?;
    assert!(World::decode(f, false, false).is_err());
    Ok(())
}

#[cfg(windows)]
mod windows {
    use super::*;
    #[test]
    fn instance_directory_move_blocks_shared_delete_then_rolls_back() -> Result<()> {
        use std::{fs, io::Write as _, os::windows::fs::OpenOptionsExt};
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("game");
        fs::create_dir(&root)?;
        let a = Access::for_node("test")?;
        let generation = a.generation()?;
        let binding = a.bind_directory(root.to_str().unwrap(), &generation, false, false)?;
        let access = a.instance(&binding)?;
        access.mkdir("world", &generation)?;
        let mut writer = access.begin_write("world/data", &generation, WriteMode::CreateNew)?;
        writer.write_all(b"previous")?;
        writer.commit()?;
        let proof = access.instance_proof("world", &generation)?;
        let held = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x02000000)
            .share_mode(1)
            .open(root.join("world"))?;
        assert!(
            access
                .move_directory("world", "moved", &generation, &proof)
                .is_err()
        );
        assert_eq!(fs::read(root.join("world").join("data"))?, b"previous");
        drop(held);
        access.move_directory("world", "moved", &generation, &proof)?;
        assert_eq!(fs::read(root.join("moved").join("data"))?, b"previous");
        let mut wrong = access.instance_proof("moved", &generation)?;
        wrong.birth = Some("0".into());
        assert!(
            access
                .move_directory("moved", "world", &generation, &wrong)
                .is_err()
        );
        access.move_directory("moved", "world", &generation, &proof)?;
        assert_eq!(fs::read(root.join("world").join("data"))?, b"previous");
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};
    struct Test {
        dir: tempfile::TempDir,
        scope: DirectoryBinding,
        access: Access,
        library: Uuid,
        edition: &'static str,
        hint: &'static str,
    }
    impl Test {
        fn new(hint: &'static str) -> Result<Self> {
            let dir = tempfile::tempdir()?;
            fs::create_dir(dir.path().join("game"))?;
            let a = Access::test_executor(dir.path())?;
            let scope = a.bind_directory("/game", "test", false, false)?;
            let access = instance::open(&a, &scope)?;
            Ok(Self {
                dir,
                scope,
                access,
                library: Uuid::new_v4(),
                edition: if hint == "bedrock" { "bedrock" } else { "java" },
                hint,
            })
        }
        fn path(&self, p: &str) -> PathBuf {
            self.dir.path().join("game").join(p)
        }
        fn world(&self, p: &str, content: &str) -> Result<()> {
            let d = self.path(p);
            fs::create_dir_all(&d)?;
            let data = if self.edition == "bedrock" {
                fs::create_dir_all(d.join("db"))?;
                bedrock()
            } else {
                java()
            };
            fs::write(d.join("level.dat"), data)?;
            fs::write(d.join("data"), content)?;
            fs::write(d.join("session.lock"), "lock")?;
            Ok(())
        }
        fn run(&self, operation: &str, mut values: Value) -> Result<Value> {
            let op = Uuid::new_v4();
            let v = values.as_object_mut().unwrap();
            v.entry("opId").or_insert(json!(op));
            v.extend(json!({"scope":self.scope,"edition":self.edition,"layoutHint":self.hint,"libraryId":self.library,"operation":operation,"requestId":op}).as_object().unwrap().clone());
            let req: Request = serde_json::from_value(values)?;
            req.validate()?;
            let state = self.dir.path().join("state");
            let view = Fs {
                access: &self.access,
                req: &req,
                state: &state,
                context: None,
            };
            if operation == "inspect" {
                view.inspect()
            } else {
                view.execute()
            }
        }
        fn pack(&self) -> Result<Value> {
            self.run(
                "pack",
                json!({"mode":"backup","saveId":Uuid::new_v4(),"source":"manual"}),
            )
        }
    }
    #[test]
    fn switch_split_to_single_rollback_and_recovery() -> Result<()> {
        let f = Test::new("split")?;
        assert_eq!(f.run("inspect", json!({}))?["levelName"], "world");
        f.world("world", "original")?;
        let save = f.pack()?;
        assert_eq!(f.run("inspect", json!({}))?["items"][0]["metaValid"], true);
        for name in ["world", "world_nether", "world_the_end"] {
            f.world(name, "current")?;
        }
        let guard = Uuid::new_v4();
        let mut params = json!({"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":guard});
        FAIL.set("beforeCommit");
        let failed = f.run("activate", params.clone()).unwrap_err();
        assert!(format!("{failed:#}").contains("test fault"), "{failed:#}");
        for p in ["world", "world_nether", "world_the_end"] {
            assert_eq!(fs::read_to_string(f.path(&format!("{p}/data")))?, "current");
        }
        assert!(!f.path(&format!("{ROOT}/items/{guard}")).exists());
        let op = Uuid::new_v4();
        params["opId"] = json!(op);
        FAIL.set("cleanup");
        let out = f.run("activate", params.clone())?;
        assert_eq!(out["committed"], true);
        assert_eq!(out["cleanupPending"], true);
        assert_eq!(out["guardSave"]["layout"], "split");
        assert!(
            !f.path("world_nether").exists()
                && !f.path("world_the_end").exists()
                && !f.path("world/session.lock").exists()
        );
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "original");
        assert_eq!(f.path("world/data").metadata()?.mode() & 0o7777, 0o644);
        assert_eq!(f.path("world").metadata()?.mode() & 0o7777, 0o755);
        assert_eq!(
            f.run("inspect", json!({}))?["pendingOps"][0]["canFinishCleanup"],
            true
        );
        assert!(
            f.run("recover", json!({"targetOpId":op,"action":"rollback"}))
                .is_err()
        );
        let receipt = f.run("recover", json!({"targetOpId":op,"action":"finishCleanup"}))?;
        assert_eq!(receipt["cleanupPending"], false);
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        params["opId"] = json!(Uuid::new_v4());
        params["replaceGuardSaveId"] = json!(guard);
        params["guardSaveId"] = json!(Uuid::new_v4());
        f.run("activate", params)?;
        assert!(!f.path(&format!("{ROOT}/items/{guard}")).exists());
        Ok(())
    }
    #[test]
    fn restart_replays_move_intents_without_trusting_replacements() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        f.world("world", "previous")?;
        let op = Uuid::new_v4();
        FAIL.set("interrupt");
        let result = std::panic::catch_unwind(|| {
            f.run("activate",json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":Uuid::new_v4()}))
        });
        assert!(result.is_err());
        let recover = |action: &str| f.run("recover", json!({"targetOpId":op,"action":action}));
        assert_eq!(recover("recheck")?["phase"], "installing");
        fs::rename(f.path("world"), f.path("moved"))?;
        f.world("world", "unrelated")?;
        assert!(recover("rollback").is_err());
        assert_eq!(recover("recheck")?["phase"], "needsReview");
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "unrelated");
        fs::rename(f.path("world"), f.path("unrelated"))?;
        fs::rename(f.path("moved"), f.path("world"))?;
        assert_eq!(recover("rollback")?["phase"], "rolledBack");
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "previous");
        assert_eq!(fs::read_to_string(f.path("unrelated/data"))?, "unrelated");
        Ok(())
    }
    #[test]
    fn read_only_target_fails_before_parking() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        f.world("world", "previous")?;
        let before = f.path("world").metadata()?.ino();
        fs::set_permissions(f.path("world"), fs::Permissions::from_mode(0o555))?;
        let error=f.run("activate",json!({"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":Uuid::new_v4()})).unwrap_err();
        fs::set_permissions(f.path("world"), fs::Permissions::from_mode(0o755))?;
        assert!(format!("{error:#}").contains("权限"), "{error:#}");
        assert_eq!(before, f.path("world").metadata()?.ino());
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "previous");
        Ok(())
    }
    #[test]
    fn bedrock_only_switches_configured_world() -> Result<()> {
        let f = Test::new("bedrock")?;
        assert_eq!(f.run("inspect", json!({}))?["levelName"], "Bedrock level");
        fs::write(f.path("server.properties"), "level-name=A B")?;
        f.world("worlds/A B", "saved")?;
        f.world("worlds/other", "keep")?;
        let s = f.pack()?;
        f.world("worlds/A B", "changed")?;
        f.run(
            "activate",
            json!({"saveId":s["saveId"],"expectedSha256":s["sha256"],"expectedLevelName":"A B","guardSaveId":Uuid::new_v4()}),
        )?;
        assert_eq!(fs::read_to_string(f.path("worlds/A B/data"))?, "saved");
        assert_eq!(fs::read_to_string(f.path("worlds/other/data"))?, "keep");
        Ok(())
    }
    #[test]
    fn activate_requires_guard_consistency_without_pending_log() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        f.world("world", "current")?;
        let op = Uuid::new_v4();
        let error = f.run("activate", json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world"})).unwrap_err();
        assert!(format!("{error:#}").contains("保护包"), "{error:#}");
        assert!(format!("{error:#}").contains("未创建未决日志"), "{error:#}");
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        assert!(
            !f.dir
                .path()
                .join(format!("state/active/op-{op}.json"))
                .exists()
        );
        assert!(
            !f.dir
                .path()
                .join(format!("state/completed/op-{op}.json"))
                .exists()
        );
        assert_eq!(f.run("inspect", json!({}))?["pendingOps"], json!([]));
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "current");
        fs::remove_dir_all(f.path("world"))?;
        let op = Uuid::new_v4();
        let guard = Uuid::new_v4();
        let error = f.run("activate", json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":guard})).unwrap_err();
        assert!(format!("{error:#}").contains("未创建未决日志"), "{error:#}");
        assert!(!f.path("world").exists());
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        assert_eq!(f.run("inspect", json!({}))?["pendingOps"], json!([]));
        Ok(())
    }
    #[test]
    fn activate_rejects_world_appearing_before_parking() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        fs::remove_dir_all(f.path("world"))?;
        let op = Uuid::new_v4();
        FAIL.set("appearWorld");
        let error = f.run("activate", json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world"})).unwrap_err();
        assert!(format!("{error:#}").contains("保护包"), "{error:#}");
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "appeared");
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        assert_eq!(f.run("inspect", json!({}))?["pendingOps"], json!([]));
        assert!(
            !f.dir
                .path()
                .join(format!("state/active/op-{op}.json"))
                .exists()
        );
        assert!(
            f.dir
                .path()
                .join(format!("state/completed/op-{op}.json"))
                .exists()
        );
        Ok(())
    }
    #[test]
    fn finish_cleanup_rechecks_published_guard_zip_hash() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "first")?;
        let save1 = f.pack()?;
        f.world("world", "current")?;
        let guard = Uuid::new_v4();
        f.run(
            "activate",
            json!({"opId":Uuid::new_v4(),"saveId":save1["saveId"],"expectedSha256":save1["sha256"],"expectedLevelName":"world","guardSaveId":guard}),
        )?;
        f.world("world", "second")?;
        let save2 = f.pack()?;
        f.world("world", "third")?;
        let guard2 = Uuid::new_v4();
        let op = Uuid::new_v4();
        FAIL.set("cleanup");
        let out = f.run(
            "activate",
            json!({"opId":op,"saveId":save2["saveId"],"expectedSha256":save2["sha256"],"expectedLevelName":"world","guardSaveId":guard2,"replaceGuardSaveId":guard}),
        )?;
        assert_eq!(out["committed"], true);
        assert_eq!(out["cleanupPending"], true);
        let zip = f.path(&format!("{ROOT}/items/{guard2}/world.zip"));
        let original = fs::read(&zip)?;
        fs::remove_file(&zip)?;
        let receipt = f.run("recover", json!({"targetOpId":op,"action":"finishCleanup"}))?;
        assert_eq!(receipt["committed"], true);
        assert_eq!(receipt["cleanupPending"], true);
        assert!(
            receipt["cleanupError"].as_str().unwrap().contains("保护包"),
            "{receipt}"
        );
        assert!(f.path(&format!("{ROOT}/items/{guard}")).exists());
        assert!(f.path(&format!("{ROOT}/txn/{op}/old/world")).exists());
        fs::write(&zip, b"truncated")?;
        let receipt = f.run("recover", json!({"targetOpId":op,"action":"finishCleanup"}))?;
        assert_eq!(receipt["cleanupPending"], true);
        assert!(f.path(&format!("{ROOT}/items/{guard}")).exists());
        assert!(f.path(&format!("{ROOT}/txn/{op}/old/world")).exists());
        fs::write(&zip, &original)?;
        let receipt = f.run("recover", json!({"targetOpId":op,"action":"finishCleanup"}))?;
        assert_eq!(receipt["cleanupPending"], false);
        assert!(!f.path(&format!("{ROOT}/items/{guard}")).exists());
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        Ok(())
    }
    #[test]
    fn interrupted_stage_publication_recovers_by_recorded_proof() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        f.world("world", "previous")?;
        let guard = Uuid::new_v4();
        let op = Uuid::new_v4();
        FAIL.set("interruptStage");
        let result = std::panic::catch_unwind(|| {
            f.run("activate", json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":guard}))
        });
        assert!(result.is_err());
        let recover = |action: &str| f.run("recover", json!({"targetOpId":op,"action":action}));
        assert_eq!(recover("recheck")?["phase"], "preparing");
        let staged = f.path(&format!("{ROOT}/txn/{op}/new/world"));
        assert!(staged.exists());
        let moved = f.path(&format!("{ROOT}/txn/{op}/new/kept"));
        fs::rename(&staged, &moved)?;
        fs::create_dir_all(staged.join("nested"))?;
        fs::write(staged.join("nested/keep"), b"unrelated")?;
        assert!(recover("rollback").is_err());
        assert_eq!(fs::read(staged.join("nested/keep"))?, b"unrelated");
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "previous");
        fs::remove_dir_all(&staged)?;
        fs::rename(&moved, &staged)?;
        assert_eq!(recover("rollback")?["phase"], "rolledBack");
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "previous");
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        assert!(!f.path(&format!("{ROOT}/items/{guard}")).exists());
        Ok(())
    }
    #[test]
    fn finish_cleanup_write_failure_stays_pending() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        f.world("world", "previous")?;
        let op = Uuid::new_v4();
        FAIL.set("complete");
        let out = f.run(
            "activate",
            json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":Uuid::new_v4()}),
        )?;
        assert_eq!(out["committed"], true);
        assert_eq!(out["cleanupPending"], true);
        assert!(
            out["cleanupError"]
                .as_str()
                .unwrap()
                .contains("test fault complete"),
            "{out}"
        );
        assert!(
            f.dir
                .path()
                .join(format!("state/active/op-{op}.json"))
                .exists()
        );
        assert!(
            !f.dir
                .path()
                .join(format!("state/completed/op-{op}.json"))
                .exists()
        );
        let inspected = f.run("inspect", json!({}))?;
        assert_eq!(inspected["pendingOps"][0]["canFinishCleanup"], true);
        let receipt = f.run("recover", json!({"targetOpId":op,"action":"finishCleanup"}))?;
        assert_eq!(receipt["committed"], true);
        assert_eq!(receipt["cleanupPending"], false);
        assert!(
            !f.dir
                .path()
                .join(format!("state/active/op-{op}.json"))
                .exists()
        );
        assert!(
            f.dir
                .path()
                .join(format!("state/completed/op-{op}.json"))
                .exists()
        );
        Ok(())
    }
    #[test]
    fn inspect_reads_only_active_logs_and_is_shallow() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        f.world("world", "previous")?;
        let op = Uuid::new_v4();
        FAIL.set("cleanup");
        let out = f.run(
            "activate",
            json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":Uuid::new_v4()}),
        )?;
        assert_eq!(out["cleanupPending"], true);
        let completed = f.dir.path().join("state/completed");
        assert!(completed.is_dir());
        for _ in 0..200 {
            fs::write(
                completed.join(format!("op-{}.json", Uuid::new_v4())),
                b"{invalid",
            )?;
        }
        std::os::unix::fs::symlink("missing-target", f.path("world/link"))?;
        let out = f.run("inspect", json!({}))?;
        assert_eq!(out["levelProblem"], "");
        assert_eq!(out["targetExists"], true);
        assert_eq!(out["targetBytes"], 0);
        assert_eq!(out["pendingOps"].as_array().unwrap().len(), 1);
        assert_eq!(out["pendingOps"][0]["opId"], json!(op));
        Ok(())
    }
    #[test]
    fn cleanup_without_journal_removes_abandoned_import_staging() -> Result<()> {
        let f = Test::new("single")?;
        let op = Uuid::new_v4();
        let dir = f.path(&format!("{ROOT}/txn/{op}"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("in.zip"), b"upload")?;
        let live = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&live);
        references::track_save_transfer(&f.scope, &format!("{ROOT}/txn/{op}/in.zip"), move || {
            weak.strong_count() != 0
        })?;
        assert!(f.run("cleanup", json!({"targetOpId":op})).is_err());
        assert!(dir.join("in.zip").exists());
        drop(live);
        let out = f.run("cleanup", json!({"targetOpId":op}))?;
        assert_eq!(out["phase"], "cleaned");
        assert_eq!(out["cleanupPending"], false);
        assert!(!dir.exists());
        let other = Uuid::new_v4();
        let other_dir = f.path(&format!("{ROOT}/txn/{other}"));
        fs::create_dir_all(&other_dir)?;
        fs::write(other_dir.join("unknown.txt"), b"keep")?;
        assert!(f.run("cleanup", json!({"targetOpId":other})).is_err());
        assert!(other_dir.join("unknown.txt").exists());
        assert!(
            f.run(
                "recover",
                json!({"targetOpId":Uuid::new_v4(),"action":"recheck"})
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn failed_rollback_is_recoverable_and_prejournal_conflicts_leave_no_log() -> Result<()> {
        let f = Test::new("single")?;
        let op = Uuid::new_v4();
        let save = Uuid::new_v4();
        let rel = format!("{ROOT}/txn/{op}/in.zip");
        fs::create_dir_all(f.path(&rel).parent().unwrap())?;
        fs::write(f.path(&rel), b"not a zip")?;
        FAIL.set("rollbackCleanup");
        let error = f
            .run(
                "normalize",
                json!({"saveId":save,"opId":op,"inputRelPath":rel,"source":"import"}),
            )
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("recover(recheck)"),
            "{error:#}"
        );
        let inspected = f.run("inspect", json!({}))?;
        assert_eq!(inspected["pendingOps"][0]["opId"], json!(op));
        let checked = f.run("recover", json!({"targetOpId":op,"action":"recheck"}))?;
        assert_eq!(checked["phase"], "needsReview");
        let rolled = f.run("recover", json!({"targetOpId":op,"action":"rollback"}))?;
        assert_eq!(rolled["phase"], "rolledBack");
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        f.world("world", "snapshot")?;
        let saved = f.pack()?;
        f.world("world", "current")?;
        let live = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&live);
        let item_path = format!(
            "{ROOT}/items/{}/world.zip",
            saved["saveId"].as_str().unwrap()
        );
        references::track_save_transfer(&f.scope, &item_path, move || weak.strong_count() != 0)?;
        let op2 = Uuid::new_v4();
        let error = f.run("activate", json!({"opId":op2,"saveId":saved["saveId"],"expectedSha256":saved["sha256"],"expectedLevelName":"world","guardSaveId":Uuid::new_v4()})).unwrap_err();
        assert!(format!("{error:#}").contains("未创建未决日志"), "{error:#}");
        assert!(
            !f.dir
                .path()
                .join(format!("state/active/op-{op2}.json"))
                .exists()
        );
        assert!(
            !f.dir
                .path()
                .join(format!("state/completed/op-{op2}.json"))
                .exists()
        );
        assert_eq!(f.run("inspect", json!({}))?["pendingOps"], json!([]));
        drop(live);
        Ok(())
    }
    #[test]
    fn import_activate_export_delete_and_forged_journal() -> Result<()> {
        let f = Test::new("single")?;
        let op = Uuid::new_v4();
        let save = Uuid::new_v4();
        let rel = format!("{ROOT}/txn/{op}/in.zip");
        fs::create_dir_all(f.path(&rel).parent().unwrap())?;
        io::copy(
            &mut input(&[("level.dat", &java())])?,
            &mut File::create(f.path(&rel))?,
        )?;
        let s = f.run(
            "normalize",
            json!({"saveId":save,"opId":op,"inputRelPath":rel,"source":"import"}),
        )?;
        f.run(
            "activate",
            json!({"saveId":save,"expectedSha256":s["sha256"],"expectedLevelName":"world"}),
        )?;
        let ex = Uuid::new_v4();
        let out = f.run("pack", json!({"mode":"export","source":"manual","opId":ex}))?;
        let path = f.path(out["exportRelPath"].as_str().unwrap());
        assert!(path.exists());
        let live = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&live);
        references::track_save_transfer(
            &f.scope,
            out["exportRelPath"].as_str().unwrap(),
            move || weak.strong_count() != 0,
        )?;
        assert!(f.run("cleanup", json!({"targetOpId":ex})).is_err());
        assert!(path.exists());
        drop(live);
        f.run("cleanup", json!({"targetOpId":ex}))?;
        assert!(!path.exists());
        let fake = Uuid::new_v4();
        fs::write(
            f.path(&format!("{ROOT}/op-{fake}.json")),
            r#"{"committed":true,"old":["world"]}"#,
        )?;
        assert!(
            f.run(
                "recover",
                json!({"targetOpId":fake,"action":"finishCleanup"})
            )
            .is_err()
        );
        assert!(
            f.run("recover", json!({"targetOpId":fake,"action":"recheck"}))
                .is_err()
        );
        assert!(
            f.run(
                "delete",
                json!({"saveId":save,"expectedSha256":"0".repeat(64)})
            )
            .is_err()
        );
        f.run(
            "delete",
            json!({"saveId":save,"expectedSha256":s["sha256"]}),
        )?;
        assert!(f.path("world/level.dat").exists());
        fs::write(f.path("server.properties"), "level-name=../bad")?;
        assert_eq!(f.run("inspect", json!({}))?["levelSource"], "invalid");
        Ok(())
    }
}
