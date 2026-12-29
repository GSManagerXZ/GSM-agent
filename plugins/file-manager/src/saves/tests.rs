use super::archive::World;
use super::*;
#[cfg(target_os = "linux")]
use gsm_plugin_sdk::CallCode;
use zip::write::SimpleFileOptions;

thread_local! {pub(super) static FAIL:std::cell::Cell<&'static str>=const{std::cell::Cell::new("")};}
pub(super) fn fail(s: &str) -> Result<()> {
    if FAIL.get() == s {
        FAIL.set("");
        bail!("test fault {s}")
    }
    Ok(())
}
thread_local! {
    static CANCEL_AFTER: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    static CANCEL_SIGNAL: std::cell::RefCell<Option<tokio::sync::watch::Sender<bool>>> =
        const { std::cell::RefCell::new(None) };
}
/// 在指定事务日志阶段写入后再置取消标志，模拟 Panel 在提交前或提交后
/// 才送达的 CancelTask。
#[cfg(target_os = "linux")]
pub(super) fn arm_cancel_after(phase: &'static str, sender: tokio::sync::watch::Sender<bool>) {
    CANCEL_SIGNAL.replace(Some(sender));
    CANCEL_AFTER.set(phase);
}
/// 供 `Journal::record` 在落盘指定阶段时触发已预备的取消请求。
pub(super) fn cancel_on_phase(phase: &str) -> Result<()> {
    if CANCEL_AFTER.get() == phase {
        CANCEL_AFTER.set("");
        CANCEL_SIGNAL.with_borrow_mut(|sender| {
            if let Some(sender) = sender.take() {
                sender.send_replace(true);
            }
        });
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
pub(super) fn interrupt_after_scratch() {
    if FAIL.get() == "interruptScratch" {
        FAIL.set("");
        panic!("simulated crash after scratch directory publication")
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
#[test]
fn items_limit_accepts_integral_struct_numbers_only() {
    assert_eq!(items_limit_of(Some(&json!(200.0))).ok(), Some(Some(200)));
    assert_eq!(items_limit_of(Some(&json!(200))).ok(), Some(Some(200)));
    assert_eq!(items_limit_of(Some(&json!(1.0))).ok(), Some(Some(1)));
    assert_eq!(items_limit_of(None).ok(), Some(None));
    assert_eq!(items_limit_of(Some(&Value::Null)).ok(), Some(None));
    for invalid in [
        json!(0),
        json!(0.0),
        json!(1.5),
        json!(201.0),
        json!(200.5),
        json!(-1.0),
        json!("200"),
        json!(true),
    ] {
        assert!(items_limit_of(Some(&invalid)).is_err(), "{invalid}");
    }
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
fn archive_filters_only_junk_files_and_top_level_import_metadata() -> Result<()> {
    let j = java();
    let mut w = World::decode(
        input(&[
            ("level.dat", &j),
            (".DS_Store", b"junk"),
            ("region/Thumbs.db", b"junk"),
            ("datapacks/Thumbs.db/pack.mcmeta", b"pack"),
            ("datapacks/.DS_Store/keep", b"dir"),
            ("__MACOSX/drop", b"x"),
            ("nested/__MACOSX/keep", b"y"),
        ])?,
        false,
        false,
    )?;
    assert!(!w.has_part("world/.DS_Store"));
    assert!(!w.has_part("world/region/Thumbs.db"));
    assert!(w.has_part("world/datapacks/Thumbs.db"));
    assert!(w.has_part("world/datapacks/Thumbs.db/pack.mcmeta"));
    assert!(w.has_part("world/datapacks/.DS_Store/keep"));
    assert!(!w.has_part("world/__MACOSX/drop"));
    assert!(w.has_part("world/nested/__MACOSX/keep"));
    let readback = World::decode(w.encode()?, false, true)?;
    assert!(readback.same_content(&w));
    assert!(readback.has_part("world/datapacks/Thumbs.db/pack.mcmeta"));
    assert!(readback.has_part("world/nested/__MACOSX/keep"));

    // Only a top-level __MACOSX directory is metadata; a regular file with
    // that name inside the world is data and stays preserved.
    let w = World::decode(
        input(&[("level.dat", &j), ("__MACOSX", b"file")])?,
        false,
        false,
    )?;
    assert!(w.has_part("world/__MACOSX"));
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
        fn run(&self, operation: &str, values: Value) -> Result<Value> {
            self.run_ctx(operation, values, None)
        }
        fn run_ctx(
            &self,
            operation: &str,
            mut values: Value,
            context: Option<&TaskContext>,
        ) -> Result<Value> {
            let op = Uuid::new_v4();
            let v = values.as_object_mut().unwrap();
            v.entry("opId").or_insert(json!(op));
            // 显式传入的 requestId 保持不变：模拟同 opId 同输入、仅换外层
            // 任务 request_id 的重放，事务摘要保持一致。
            v.extend(json!({"scope":self.scope,"edition":self.edition,"layoutHint":self.hint,"libraryId":self.library,"operation":operation}).as_object().unwrap().clone());
            v.entry("requestId").or_insert(json!(op));
            let req: Request = serde_json::from_value(values)?;
            req.validate()?;
            let state = self.dir.path().join("state");
            let view = Fs {
                access: &self.access,
                req: &req,
                state: &state,
                context,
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
        assert_eq!(
            f.run("inspect", json!({"includeItems":true}))?["items"][0]["metaValid"],
            true
        );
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
    fn interrupted_scratch_publication_recovers_by_recorded_proof() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = Uuid::new_v4();
        let op = Uuid::new_v4();
        FAIL.set("interruptScratch");
        let result = std::panic::catch_unwind(|| {
            f.run(
                "pack",
                json!({"mode":"backup","saveId":save,"source":"manual","opId":op}),
            )
        });
        assert!(result.is_err());
        let out = f.path(&format!("{ROOT}/txn/{op}/out"));
        assert!(out.exists());
        let recover = |action: &str| f.run("recover", json!({"targetOpId":op,"action":action}));
        assert_eq!(recover("recheck")?["phase"], "preparing");
        assert_eq!(recover("rollback")?["phase"], "rolledBack");
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        assert!(!f.path(&format!("{ROOT}/items/{save}")).exists());
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "snapshot");
        assert_eq!(f.run("inspect", json!({}))?["pendingOps"], json!([]));
        Ok(())
    }
    #[test]
    fn scratch_swap_in_is_refused_and_preserved_on_rollback() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        f.world("world", "previous")?;
        let guard = Uuid::new_v4();
        let op = Uuid::new_v4();
        FAIL.set("interruptScratch");
        let result = std::panic::catch_unwind(|| {
            f.run(
                "activate",
                json!({"opId":op,"saveId":save["saveId"],"expectedSha256":save["sha256"],"expectedLevelName":"world","guardSaveId":guard}),
            )
        });
        assert!(result.is_err());
        let scratch = f.path(&format!("{ROOT}/txn/{op}/guard"));
        assert!(scratch.exists());
        let unrelated = f.path("unrelated");
        fs::rename(&scratch, &unrelated)?;
        fs::create_dir_all(&scratch)?;
        fs::write(scratch.join("world.zip"), b"unrelated")?;
        assert!(
            f.run("recover", json!({"targetOpId":op,"action":"rollback"}))
                .is_err()
        );
        assert_eq!(fs::read(scratch.join("world.zip"))?, b"unrelated");
        assert!(unrelated.is_dir());
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "previous");
        fs::remove_dir_all(&scratch)?;
        fs::rename(&unrelated, &scratch)?;
        let rolled = f.run("recover", json!({"targetOpId":op,"action":"rollback"}))?;
        assert_eq!(rolled["phase"], "rolledBack");
        assert!(!scratch.exists());
        assert!(!unrelated.exists());
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "previous");
        Ok(())
    }
    #[test]
    fn pack_keeps_junk_named_directories_and_drops_only_junk_files() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        fs::create_dir_all(f.path("world/datapacks/Thumbs.db"))?;
        fs::write(f.path("world/datapacks/Thumbs.db/pack.mcmeta"), b"pack")?;
        fs::create_dir_all(f.path("world/__MACOSX"))?;
        fs::write(f.path("world/__MACOSX/keep"), b"keep")?;
        fs::create_dir_all(f.path("world/.DS_Store"))?;
        fs::write(f.path("world/.DS_Store/inner"), b"dir")?;
        fs::create_dir_all(f.path("world/region"))?;
        fs::write(f.path("world/region/.DS_Store"), b"junk")?;
        fs::write(f.path("world/region/Thumbs.db"), b"junk")?;
        let save = f.pack()?;
        let zip = File::open(f.path(&format!(
            "{ROOT}/items/{}/world.zip",
            save["saveId"].as_str().unwrap()
        )))?;
        let mut w = World::decode(zip, false, true)?;
        assert!(w.has_part("world/datapacks/Thumbs.db/pack.mcmeta"));
        assert!(w.has_part("world/__MACOSX/keep"));
        assert!(w.has_part("world/.DS_Store/inner"));
        assert!(!w.has_part("world/region/.DS_Store"));
        assert!(!w.has_part("world/region/Thumbs.db"));
        let readback = World::decode(w.encode()?, false, true)?;
        assert!(readback.same_content(&w));
        assert!(readback.has_part("world/datapacks/Thumbs.db/pack.mcmeta"));
        Ok(())
    }
    #[test]
    fn cleanup_after_prejournal_normalize_failure_removes_upload() -> Result<()> {
        let f = Test::new("single")?;
        let op = Uuid::new_v4();
        let dir = f.path(&format!("{ROOT}/txn/{op}"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("in.zip"), b"upload")?;
        fs::write(dir.join("extra.txt"), b"keep")?;
        let error = f
            .run(
                "normalize",
                json!({"saveId":Uuid::new_v4(),"opId":op,"inputRelPath":format!("{ROOT}/txn/{op}/in.zip"),"source":"import"}),
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("导入事务"), "{error:#}");
        assert!(f.run("cleanup", json!({"targetOpId":op})).is_err());
        assert!(dir.join("in.zip").exists());
        assert!(dir.join("extra.txt").exists());
        fs::remove_file(dir.join("extra.txt"))?;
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
        assert_eq!(out["removedDirs"], 1);
        assert!(!dir.exists());
        Ok(())
    }
    #[test]
    fn inspect_items_are_cursor_paginated() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = f.pack()?;
        let mut ids = vec![save["saveId"].as_str().unwrap().to_string()];
        let base = f.path(&format!("{ROOT}/items"));
        for _ in 0..249 {
            let id = Uuid::new_v4().to_string();
            fs::create_dir_all(base.join(&id))?;
            ids.push(id);
        }
        ids.sort();
        let mut cursor = String::new();
        let mut seen = vec![];
        loop {
            let mut params = json!({"includeItems":true,"itemsLimit":100});
            if !cursor.is_empty() {
                params["itemsCursor"] = json!(cursor);
            }
            let out = f.run("inspect", params)?;
            assert_eq!(out["itemsScanned"], true);
            for item in out["items"].as_array().unwrap() {
                seen.push(item["saveId"].as_str().unwrap().to_string());
            }
            cursor = out["nextItemsCursor"].as_str().unwrap().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        assert_eq!(seen, ids);
        let out = f.run("inspect", json!({"includeItems":true}))?;
        assert_eq!(out["items"].as_array().unwrap().len(), 200);
        let cursor = out["nextItemsCursor"].as_str().unwrap();
        assert!(!cursor.is_empty());
        let out = f.run("inspect", json!({"includeItems":true,"itemsCursor":cursor}))?;
        assert_eq!(out["items"].as_array().unwrap().len(), 50);
        assert_eq!(out["nextItemsCursor"], "");
        // Real gRPC turns Protobuf Struct numbers into doubles: 200.0 parses.
        let out = f.run("inspect", json!({"includeItems":true,"itemsLimit":200.0}))?;
        assert_eq!(out["items"].as_array().unwrap().len(), 200);
        for limit in [json!(0), json!(0.0), json!(1.5), json!(201.0), json!("200")] {
            assert!(
                f.run("inspect", json!({"includeItems":true,"itemsLimit":limit}))
                    .is_err(),
                "{limit}"
            );
        }
        let out = f.run("inspect", json!({}))?;
        assert_eq!(out["items"], json!([]));
        assert_eq!(out["itemsScanned"], false);
        assert_eq!(out["nextItemsCursor"], "");
        Ok(())
    }
    #[test]
    fn default_inspect_skips_oversized_item_libraries_and_pagination_advances() -> Result<()> {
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
        let base = f.path(&format!("{ROOT}/items"));
        for i in 0..(tree::MAX_ITEMS + 1) {
            fs::write(base.join(format!("bulk-{i:05}")), b"")?;
        }
        let out = f.run("inspect", json!({}))?;
        assert_eq!(out["items"], json!([]));
        assert_eq!(out["itemsScanned"], false);
        assert_eq!(out["nextItemsCursor"], "");
        assert_eq!(out["pendingOps"][0]["opId"], json!(op));
        assert_eq!(out["pendingOps"][0]["canFinishCleanup"], true);
        let mut pages = 0;
        let mut items = 0;
        let mut cursor = String::new();
        loop {
            let mut params = json!({"includeItems":true,"itemsLimit":200});
            if !cursor.is_empty() {
                params["itemsCursor"] = json!(cursor);
            }
            let out = f.run("inspect", params)?;
            items += out["items"].as_array().unwrap().len();
            pages += 1;
            cursor = out["nextItemsCursor"].as_str().unwrap().to_string();
            if cursor.is_empty() {
                break;
            }
            assert!(pages <= 200, "pagination did not terminate");
        }
        assert_eq!(items, 2);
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
    #[test]
    fn cancel_mid_run_reports_cancelled_with_clean_rollback() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = Uuid::new_v4();
        let op = Uuid::new_v4();
        let (context, cancel) = TaskContext::cancellation_signal_for_test();
        assert!(context.is_running_task());
        // 没有真实的取消请求时不能伪报取消。
        assert!(matches!(
            context.complete_cancelled().code,
            CallCode::OutcomeUnknown
        ));
        // 打包运行中（提交前）收到 Panel 的 CancelTask：快照读取在中途被打断。
        arm_cancel_after("preparing", cancel);
        let error = f
            .run_ctx(
                "pack",
                json!({"mode":"backup","saveId":save,"source":"manual","opId":op}),
                Some(&context),
            )
            .unwrap_err();
        assert!(error.downcast_ref::<Cancelled>().is_some(), "{error:#}");
        // 任务回执是协作取消，而不是普通失败。
        assert!(context.is_cancellation_requested());
        assert!(matches!(
            context.complete_cancelled().code,
            CallCode::Cancelled
        ));
        // 目标未发布，事务已回滚清理干净，无残留活跃未决日志。
        assert!(!f.path(&format!("{ROOT}/items/{save}")).exists());
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
        assert!(
            !f.dir
                .path()
                .join(format!("state/active/op-{op}.json"))
                .exists()
        );
        let log = f.dir.path().join(format!("state/completed/op-{op}.json"));
        let journal: Value = serde_json::from_reader(File::open(&log)?)?;
        assert_eq!(journal["phase"], "rolledBack");
        assert_eq!(journal["committed"], false);
        assert_eq!(fs::read_to_string(f.path("world/data"))?, "snapshot");
        assert_eq!(f.run("inspect", json!({}))?["pendingOps"], json!([]));
        Ok(())
    }
    #[test]
    fn cancel_after_commit_keeps_genuine_success_receipt() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = Uuid::new_v4();
        let op = Uuid::new_v4();
        let (context, cancel) = TaskContext::cancellation_signal_for_test();
        // 提交落盘之后再置取消标志：发布之后的取消不能伪报取消或失败。
        arm_cancel_after("committed", cancel);
        let out = f.run_ctx(
            "pack",
            json!({"mode":"backup","saveId":save,"source":"manual","opId":op}),
            Some(&context),
        )?;
        // 取消请求真实存在，但任务保留真实成功回执。
        assert!(context.is_cancellation_requested());
        assert_eq!(out["committed"], true);
        assert_eq!(out["phase"], "committed");
        assert_eq!(out["cleanupPending"], false);
        // 已发布存档完好存在，可完整读回规范包。
        let zip = f.path(&format!("{ROOT}/items/{save}/world.zip"));
        let readback = World::decode(File::open(&zip)?, false, true)?;
        assert!(readback.has_part("world/level.dat"));
        assert!(readback.has_part("world/data"));
        assert!(f.path(&format!("{ROOT}/items/{save}/meta.json")).exists());
        assert!(!f.path(&format!("{ROOT}/txn/{op}")).exists());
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
    fn cancel_during_bulk_wait_replays_committed_receipt() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        let save = Uuid::new_v4();
        let op = Uuid::new_v4();
        // 固定完整输入（含 requestId）：重放仅换外层任务 request_id，事务摘要不变。
        let request =
            json!({"mode":"backup","saveId":save,"source":"manual","opId":op,"requestId":op});
        let first = f.run("pack", request.clone())?;
        assert_eq!(first["committed"], true);
        // 模拟重放任务在排队等待 bridge_bulk 期间已收到 Panel 的 CancelTask。
        let (context, cancel) = TaskContext::cancellation_signal_for_test();
        cancel.send_replace(true);
        assert!(context.is_cancellation_requested());
        // 同 opId 已有已完成日志：返回真实已提交回执，绝不误报 Cancelled。
        let replay = f.run_ctx("pack", request, Some(&context))?;
        assert!(context.is_cancellation_requested());
        assert_eq!(replay["committed"], true);
        assert_eq!(replay["phase"], "committed");
        assert_eq!(replay["cleanupPending"], false);
        assert_eq!(replay["saveId"], first["saveId"]);
        assert_eq!(replay["sha256"], first["sha256"]);
        assert!(
            f.dir
                .path()
                .join(format!("state/completed/op-{op}.json"))
                .exists()
        );
        Ok(())
    }
    #[test]
    fn cancel_during_bulk_wait_keeps_active_journal_conflict() -> Result<()> {
        let f = Test::new("single")?;
        let op = Uuid::new_v4();
        let save = Uuid::new_v4();
        let rel = format!("{ROOT}/txn/{op}/in.zip");
        fs::create_dir_all(f.path(&rel).parent().unwrap())?;
        fs::write(f.path(&rel), b"not a zip")?;
        let request =
            json!({"saveId":save,"opId":op,"inputRelPath":rel,"source":"import","requestId":op});
        // 回滚清理失败，留下活跃的 needsReview 未决日志。
        FAIL.set("rollbackCleanup");
        let error = f.run("normalize", request.clone()).unwrap_err();
        assert!(
            format!("{error:#}").contains("recover(recheck)"),
            "{error:#}"
        );
        assert!(
            f.dir
                .path()
                .join(format!("state/active/op-{op}.json"))
                .exists()
        );
        // 模拟重放任务在排队等待 bridge_bulk 期间已收到 Panel 的 CancelTask。
        let (context, cancel) = TaskContext::cancellation_signal_for_test();
        cancel.send_replace(true);
        // 活跃未决日志优先于取消：按既有冲突语义报错，绝不误报 Cancelled。
        let replay = f.run_ctx("normalize", request, Some(&context)).unwrap_err();
        assert!(replay.downcast_ref::<Cancelled>().is_none(), "{replay:#}");
        assert!(format!("{replay:#}").contains("操作号已使用"), "{replay:#}");
        assert!(
            f.dir
                .path()
                .join(format!("state/active/op-{op}.json"))
                .exists()
        );
        Ok(())
    }
    #[test]
    fn cancel_before_new_op_returns_cancelled_without_journal() -> Result<()> {
        let f = Test::new("single")?;
        f.world("world", "snapshot")?;
        // 模拟排队等待 bridge_bulk 期间已被取消的全新操作。
        let (context, cancel) = TaskContext::cancellation_signal_for_test();
        cancel.send_replace(true);
        let error = f
            .run_ctx(
                "pack",
                json!({"mode":"backup","saveId":Uuid::new_v4(),"source":"manual"}),
                Some(&context),
            )
            .unwrap_err();
        // 既无旧日志、也无冲突且尚未创建新事务：此时才允许协作取消。
        assert!(error.downcast_ref::<Cancelled>().is_some(), "{error:#}");
        assert_eq!(f.run("inspect", json!({}))?["pendingOps"], json!([]));
        Ok(())
    }
}
