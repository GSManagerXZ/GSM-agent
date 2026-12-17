use super::*;
use sha2::Sha512;
use std::{
    fs,
    io::{Cursor, Write},
};

#[test]
fn writer_failures_keep_panel_reason_at_start() {
    for code in ["[MC_MOD_DIR_DENIED]", "[MC_MOD_DOCKER_WRITER_UNAVAILABLE]"] {
        let message = format!("{code} 未发布");
        assert_eq!(
            unavailable(anyhow::anyhow!(message.clone())).message,
            message
        );
        assert!(
            unknown(anyhow::anyhow!(message))
                .message
                .starts_with("[MC_MOD_REVIEW]")
        );
    }
}

/// 每种加载器各自的 JAR 描述文件。
fn descriptor(core: ModLoader) -> (&'static str, &'static str) {
    match core {
        ModLoader::Paper
        | ModLoader::Spigot
        | ModLoader::Bukkit
        | ModLoader::Purpur
        | ModLoader::Folia
        | ModLoader::Leaves
        | ModLoader::Pufferfish => ("plugin.yml", "name: fixture"),
        ModLoader::Forge => ("META-INF/mods.toml", "modLoader=\"javafml\""),
        ModLoader::Neoforge => ("META-INF/neoforge.mods.toml", "modLoader=\"javafml\""),
        ModLoader::Fabric => ("fabric.mod.json", r#"{"id":"fixture"}"#),
    }
}

fn jar_bytes(core: ModLoader) -> Vec<u8> {
    let (name, data) = descriptor(core);
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(data.as_bytes()).unwrap();
    zip.finish().unwrap().into_inner()
}

/// `root/node` 是节点状态目录，实例目录放在旁边的 `root/server with spaces`。
pub(super) fn fixture(core: ModLoader) -> (tempfile::TempDir, Store, Target, Release, Vec<u8>) {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("node")).unwrap();
    let store = Store::open(&root.path().join("node")).unwrap();
    let directory = root.path().join("server with spaces");
    fs::create_dir(&directory).unwrap();
    let t = Target {
        instance_id: Uuid::new_v4(),
        revision: "1".into(),
        deployment_task_id: Some(Uuid::new_v4()),
        mode: "native".into(),
        directory,
        core,
        minecraft_version: Some("1.21.1".into()),
        build: Some("42".into()),
    };
    let bytes = jar_bytes(core);
    let r = Release {
        source: "modrinth".into(),
        project_id: "project".into(),
        version_id: "version".into(),
        file_id: "file".into(),
        name: "mod+1.0.jar".into(),
        size: bytes.len() as u64,
        algorithm: "sha512".into(),
        digest: hex::encode(Sha512::digest(&bytes)),
        minecraft_version: "1.21.1".into(),
        loader: core,
        server_side: true,
        required: vec![],
        conflicts: vec![],
    };
    (root, store, t, r, bytes)
}

/// 没有本节点部署记录的实例：省略部署任务与构建号，只保留版本。
fn standalone(core: ModLoader) -> (tempfile::TempDir, Store, Target, Release, Vec<u8>) {
    let (root, store, mut t, r, bytes) = fixture(core);
    t.deployment_task_id = None;
    t.build = None;
    (root, store, t, r, bytes)
}

fn prepare(target: &Target, file: &Release) -> Prepare {
    Prepare {
        target: target.clone(),
        file: file.clone(),
        url: "https://test.invalid/file".into(),
        request_id: "original".into(),
        snapshot: "a".repeat(64),
    }
}

#[test]
fn upstream_and_name_checks() {
    let (_root, store, mut t, r, _) = fixture(ModLoader::Fabric);
    assert!(t.validate(store.data_root()).is_ok() && r.validate(&t).is_ok());
    for name in [
        "../a.jar",
        "..\\a.jar",
        "/x.jar",
        "D:alt.jar",
        "a.jar:bad.jar",
        "NUL.jar",
        "a.zip",
    ] {
        let mut bad = r.clone();
        bad.name = name.into();
        assert!(bad.validate(&t).is_err());
    }
    for mutate in [
        |f: &mut Release| f.minecraft_version = "1.20".into(),
        |f: &mut Release| f.loader = ModLoader::Forge,
        |f: &mut Release| f.server_side = false,
        |f: &mut Release| f.size = 0,
        |f: &mut Release| f.file_id.clear(),
        |f: &mut Release| f.digest.clear(),
    ] {
        let mut bad = r.clone();
        mutate(&mut bad);
        assert!(bad.validate(&t).is_err());
    }
    // 绑定原部署任务时仍必须是本节点能部署的加载器，并给出版本与构建号。
    t.core = ModLoader::Neoforge;
    assert!(t.validate(store.data_root()).is_err());
    t.core = ModLoader::Fabric;
    t.build = None;
    assert!(t.validate(store.data_root()).is_err());
    t.build = Some(String::new());
    assert!(t.validate(store.data_root()).is_err());
    t.build = Some("42".into());
    t.minecraft_version = None;
    assert!(t.validate(store.data_root()).is_err());
    t.deployment_task_id = Some(Uuid::nil());
    t.minecraft_version = Some("1.21.1".into());
    assert!(t.validate(store.data_root()).is_err());
}

#[test]
fn standalone_targets_accept_every_loader_and_require_versions_only_for_install() {
    let tickets = Tickets::default();
    for core in ModLoader::ALL {
        let (root, store, t, r, _) = standalone(core);
        assert_eq!(t.folder(), core.folder());
        assert!(t.validate(store.data_root()).is_ok());
        assert!(r.validate(&t).is_ok());
        // 列举与查证用的目标可以不带版本；prepare 必须带与发行文件一致的版本。
        let mut bare = t.clone();
        bare.minecraft_version = None;
        assert!(bare.validate(store.data_root()).is_ok());
        let missing = tickets
            .issue(store.data_root(), prepare(&bare, &r))
            .unwrap_err();
        assert!(missing.to_string().contains("Minecraft 版本"), "{missing}");
        let mut wrong = r.clone();
        wrong.minecraft_version = "1.20".into();
        let mismatch = tickets
            .issue(store.data_root(), prepare(&t, &wrong))
            .unwrap_err();
        assert!(
            mismatch.to_string().contains("Minecraft 版本"),
            "{mismatch}"
        );
        let mut other = r.clone();
        other.loader = ModLoader::ALL
            .into_iter()
            .find(|loader| loader.folder() != core.folder())
            .unwrap();
        let loader = tickets
            .issue(store.data_root(), prepare(&t, &other))
            .unwrap_err();
        assert!(loader.to_string().contains("加载器"), "{loader}");
        let result = tickets.issue(store.data_root(), prepare(&t, &r)).unwrap();
        assert!(result["ticketId"].is_string());
        assert!(result.get("url").is_none() && !result.to_string().contains("test.invalid"));
        // 伪造的实例、修订号、运行方式和目录一律拒绝。
        let node = store.data_root();
        let mut bad = t.clone();
        bad.instance_id = Uuid::nil();
        assert!(bad.validate(node).is_err());
        for revision in ["0", "x", "", "-1"] {
            let mut bad = t.clone();
            bad.revision = revision.into();
            assert!(bad.validate(node).is_err(), "{revision}");
        }
        let mut bad = t.clone();
        bad.mode = "docker".into();
        assert_eq!(bad.validate(node).is_ok(), cfg!(target_os = "linux"));
        let mut bad = t.clone();
        bad.mode = "native ".into();
        assert!(bad.validate(node).is_err());
        let private = root.path().join("node").join("minecraft-deployment-data");
        // 含 /./、// 或结尾多余分隔符的写法在 Path 比较下与私有状态目录路径等价，必须原样拒绝；
        // 就连落在私有状态目录之外的目录，不规范写法也不接受。
        let spellings = [
            private.join("deployments"),
            root.path()
                .join("node")
                .join(".")
                .join("minecraft-deployment-data")
                .join("x"),
            root.path()
                .join("node")
                .join("")
                .join("minecraft-deployment-data")
                .join("x"),
            PathBuf::from(format!("{}/", private.join("x").display())),
            PathBuf::from(format!("{}/.", t.directory.display())),
            PathBuf::from(format!("{}//", t.directory.display())),
        ];
        #[cfg(unix)]
        let spellings = {
            let mut all = spellings.to_vec();
            all.push(PathBuf::from(format!("/{}", private.join("x").display())));
            all
        };
        #[cfg(not(unix))]
        let spellings = spellings.to_vec();
        for directory in spellings.into_iter().chain([
            PathBuf::from("mc"),
            root.path().join("server with spaces/../other"),
            root.path()
                .join("node")
                .join("state")
                .join("..")
                .join("state"),
        ]) {
            let mut bad = t.clone();
            bad.directory = directory.clone();
            assert!(bad.validate(node).is_err(), "{}", directory.display());
        }
        // 结尾的单个分隔符是旧版部署记录的落盘写法：目标校验接受并保留拼写，
        // 目录照常按去尾斜杠的实际路径做链接检查后打开。
        let mut legacy = t.clone();
        legacy.directory = PathBuf::from(format!("{}/", t.directory.display()));
        assert!(legacy.validate(store.data_root()).is_ok());
        assert_eq!(legacy.folder(), t.folder());
        let opened = Directory::open(&legacy.directory).unwrap();
        opened.verify().unwrap();
        private_state(&opened, store.data_root()).unwrap();
        assert!(opened.child(t.folder(), true).unwrap().is_some());
        let mut bad = t.clone();
        bad.minecraft_version = Some(String::new());
        assert!(bad.validate(node).is_err());
        let mut bad = t.clone();
        bad.build = Some(String::new());
        assert!(bad.validate(node).is_err());
        // 绑定原部署任务只对部署核心开放。
        let mut bound = t.clone();
        bound.deployment_task_id = Some(Uuid::new_v4());
        bound.build = Some("42".into());
        assert_eq!(
            bound.validate(node).is_ok(),
            core.deployable().is_some(),
            "{core:?}"
        );
    }
}

#[test]
fn every_loader_only_accepts_jars_with_its_own_descriptor() -> Result<()> {
    for core in ModLoader::ALL {
        let (_root, _store, t, _, bytes) = standalone(core);
        let path = t.directory.join("candidate.jar");
        let mut file = files::open_file(&path, true)?;
        file.write_all(&bytes)?;
        files::jar(&mut file, &t)?;
        drop(file);
        fs::remove_file(&path)?;
        for other in ModLoader::ALL
            .into_iter()
            .filter(|other| descriptor(*other).0 != descriptor(core).0)
        {
            let path = t.directory.join("candidate.jar");
            let mut file = files::open_file(&path, true)?;
            file.write_all(&jar_bytes(other))?;
            assert!(
                files::jar(&mut file, &t).is_err(),
                "{core:?} 接受了 {:?} 的描述文件",
                descriptor(other).0
            );
            drop(file);
            fs::remove_file(&path)?;
        }
        // 只有 Fabric 检查仅客户端标记；插件类与 NeoForge 的描述文件原样接受。
        if core == ModLoader::Fabric {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())?;
            zip.write_all(br#"{"id":"fixture","environment":"client"}"#)?;
            let path = t.directory.join("client.jar");
            let mut file = files::open_file(&path, true)?;
            file.write_all(&zip.finish()?.into_inner())?;
            assert!(files::jar(&mut file, &t).is_err());
        }
    }
    Ok(())
}

#[test]
fn snapshot_binds_instance_and_directory_but_not_optional_versions() -> Result<()> {
    let (_root, store, t, _, _) = standalone(ModLoader::Fabric);
    let root = Directory::open(&t.directory)?;
    let dir = root.child(t.folder(), true)?.unwrap();
    let list = files::inventory(&store, &t, Some(&dir))?;
    let base = snapshot(&t, &root, Some(&dir), &list)?;
    // 面板列举时省略版本、安装时补上版本，快照不变；部署记录也不改变目录内容。
    let mut variants = vec![];
    let mut bare = t.clone();
    bare.minecraft_version = None;
    variants.push(bare);
    let mut built = t.clone();
    built.build = Some("9".into());
    variants.push(built);
    let mut bound = t.clone();
    bound.deployment_task_id = Some(Uuid::new_v4());
    variants.push(bound);
    for variant in variants {
        assert_eq!(snapshot(&variant, &root, Some(&dir), &list)?, base);
    }
    for mutate in [
        |t: &mut Target| t.revision = "2".into(),
        |t: &mut Target| t.instance_id = Uuid::new_v4(),
        |t: &mut Target| t.mode = "docker".into(),
        |t: &mut Target| t.core = ModLoader::Neoforge,
    ] {
        let mut other = t.clone();
        mutate(&mut other);
        assert_ne!(snapshot(&other, &root, Some(&dir), &list)?, base);
    }
    fs::write(dir.path.join("added.jar"), b"jar")?;
    let changed = files::inventory(&store, &t, Some(&dir))?;
    assert_ne!(snapshot(&t, &root, Some(&dir), &changed)?, base);
    Ok(())
}

#[test]
fn opened_directories_are_rechecked_against_the_real_private_state() -> Result<()> {
    let (root, store, t, _, _) = standalone(ModLoader::Fabric);
    let outside = Directory::open(&t.directory)?;
    private_state(&outside, store.data_root())?;
    // 词法校验已经拒绝私有状态目录；即使绕过它直接打开，按真实路径的复核也要拒绝。
    let inside = Directory::open(&store.data_root().join("mods"))?;
    let denied = private_state(&inside, store.data_root()).unwrap_err();
    assert!(denied.to_string().contains("私有状态"), "{denied}");
    // 目标目录把私有状态目录包含进来同样算重叠。
    let parent = Directory::open(root.path())?;
    assert!(private_state(&parent, store.data_root()).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn trailing_separator_does_not_bypass_the_link_check_when_opening() -> Result<()> {
    let (_base, _, t, _, _) = standalone(ModLoader::Fabric);
    let real = t.directory.join("real");
    let alias = t.directory.join("alias");
    fs::create_dir(&real)?;
    std::os::unix::fs::symlink(&real, &alias)?;
    // 带尾斜杠时系统会把末级链接解析成目录；打开目录仍按实际路径拒绝。
    assert!(Directory::open(Path::new(&format!("{}/", alias.display()))).is_err());
    assert!(Directory::open(&alias).is_err());
    assert!(!real.join(t.folder()).exists());
    let opened = Directory::open(Path::new(&format!("{}/", real.display())))?;
    opened.verify()?;
    assert!(opened.child(t.folder(), true)?.is_some());
    assert!(real.join(t.folder()).is_dir());
    Ok(())
}

#[test]
fn serialized_targets_and_checks_keep_the_recorded_wire_and_omit_standalone_fields() {
    let (_root, _store, bound, _, _) = fixture(ModLoader::Paper);
    let wire = serde_json::to_value(&bound).unwrap();
    assert_eq!(
        wire["deploymentTaskId"],
        json!(bound.deployment_task_id.unwrap())
    );
    assert_eq!(wire["core"], "paper");
    assert_eq!(wire["minecraftVersion"], "1.21.1");
    assert_eq!(wire["build"], "42");
    let (_root, _store, standalone, _, _) = standalone(ModLoader::Purpur);
    let wire = serde_json::to_value(&standalone).unwrap();
    assert_eq!(wire["core"], "purpur");
    assert!(wire.get("deploymentTaskId").is_none());
    assert!(wire.get("build").is_none());
    // 旧版请求把可选字段写成 null 时等同于省略。
    let mut legacy = wire.clone();
    legacy["deploymentTaskId"] = json!(null);
    legacy["build"] = json!(null);
    let parsed: Target = serde_json::from_value(legacy).unwrap();
    assert_eq!(parsed.deployment_task_id, None);
    assert_eq!(parsed.build, None);
    let mut unknown = wire.clone();
    unknown["loader"] = json!("purpur");
    assert!(serde_json::from_value::<Target>(unknown).is_err());
    let mode_only = MinecraftCheck::mode_only("docker", standalone.folder());
    assert_eq!(
        serde_json::to_value(&mode_only).unwrap(),
        json!({"mode":"docker","folder":"plugins","environmentId":null,"engineId":null})
    );
    assert_eq!(mode_only.folder.as_deref(), Some("plugins"));
    assert!(
        CheckRequest {
            task_id: Uuid::new_v4(),
            instance_id: Some(Uuid::new_v4()),
            revision: Some("1".into()),
            minecraft: Some(mode_only),
        }
        .minecraft
        .unwrap()
        .launch()
        .is_none()
    );
}

#[test]
fn dependencies_require_verified_source_and_version() {
    let (_root, _store, _t, mut r, _) = fixture(ModLoader::Fabric);
    let mut dep = r.clone();
    dep.project_id = "lib".into();
    let proof = files::Proof::new(Uuid::new_v4(), &dep, "hash".into(), "id".into());
    let mut list = [Entry {
        name: dep.name,
        sha256: Some("hash".into()),
        installed: Some(proof),
    }];
    r.required.push(Dependency {
        project_id: "lib".into(),
        version_id: Some("version".into()),
    });
    assert!(r.dependencies(&[]).is_err());
    assert!(r.dependencies(&list).is_ok());
    r.conflicts = std::mem::take(&mut r.required);
    assert!(r.dependencies(&list).is_err());
    list[0].installed.as_mut().unwrap().version_id = "other".into();
    assert!(r.dependencies(&list).is_ok());
}

#[test]
fn ticket_bound_to_request_consumed_once_and_not_in_receipt() {
    let (_root, store, target, file, _) = fixture(ModLoader::Fabric);
    let tickets = Tickets::default();
    for url in [
        "",
        "http://test.invalid/file",
        "https://user@test.invalid/file",
    ] {
        let mut p = prepare(&target, &file);
        p.url = url.into();
        assert!(tickets.issue(store.data_root(), p).is_err());
    }
    let mut p = prepare(&target, &file);
    p.url = "https://test.invalid/file?temporary=redacted".into();
    let result = tickets.issue(store.data_root(), p).unwrap();
    assert!(!result.to_string().contains("redacted"));
    let id = serde_json::from_value(result["ticketId"].clone()).unwrap();
    assert!(tickets.take(id, "other").is_err());
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let compete = || {
            barrier.wait();
            tickets.take(id, "original").is_ok()
        };
        let a = s.spawn(compete);
        let b = s.spawn(compete);
        assert_ne!(a.join().unwrap(), b.join().unwrap());
    });
}

#[test]
fn replaced_directory_or_link_does_not_receive_files() {
    let (_base, _, t, _, _) = fixture(ModLoader::Paper);
    let root = Directory::open(&t.directory).unwrap();
    let dir = root.child(t.folder(), true).unwrap().unwrap();
    let original = t.directory.join(t.folder());
    let other = t.directory.join("other");
    let moved = fs::rename(&original, &other);
    #[cfg(windows)]
    assert!(moved.is_err());
    #[cfg(unix)]
    {
        moved.unwrap();
        fs::create_dir(&original).unwrap();
        assert!(dir.verify().is_err());
        fs::remove_dir(&original).unwrap();
    }
    drop(dir);
    #[cfg(windows)]
    {
        fs::rename(&original, &other).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&original)
            .arg(&other)
            .output()
            .unwrap();
        assert!(status.status.success());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other, &original).unwrap();
    assert!(root.child(t.folder(), true).is_err());
    assert_eq!(fs::read_dir(other).unwrap().count(), 0);
}

#[test]
fn loader_directory_must_not_overlap_private_state() -> Result<()> {
    for core in [ModLoader::Fabric, ModLoader::Paper] {
        let (_base, _store, t, _, _) = standalone(core);
        let root = Directory::open(&t.directory)?;
        let private = t.directory.join(t.folder());
        for create in [true, false] {
            assert!(
                loader_dir(&root, &t, create, &private)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("私有状态")
            );
        }
    }
    Ok(())
}

#[test]
fn installed_project_survives_switch_to_standalone() -> Result<()> {
    let (_base, store, mut t, mut r, bytes) = fixture(ModLoader::Fabric);
    let root = Directory::open(&t.directory)?;
    let dir = root.child(t.folder(), true)?.unwrap();
    let path = dir.path.join(&r.name);
    fs::write(&path, &bytes)?;
    let proof = files::Proof::new(
        Uuid::new_v4(),
        &r,
        hex::encode(Sha256::digest(&bytes)),
        gsm_steam_maintenance::object_id(&path)?,
    );
    proof.save(&store, &t)?;
    t.deployment_task_id = None;
    t.build = None;
    t.minecraft_version = Some("1.21.2".into());
    let list = files::inventory(&store, &t, Some(&dir))?;
    assert_eq!(list[0].installed.as_ref(), Some(&proof));
    r.name = "other.jar".into();
    assert!(r.dependencies(&list).is_err());
    r.required.push(Dependency {
        project_id: r.project_id.clone(),
        version_id: None,
    });
    r.project_id = "other".into();
    r.dependencies(&list)?;
    r.conflicts = std::mem::take(&mut r.required);
    assert!(r.dependencies(&list).is_err());
    fs::write(&path, b"changed")?;
    assert!(
        files::inventory(&store, &t, Some(&dir))?[0]
            .installed
            .is_none()
    );
    Ok(())
}

#[test]
fn legacy_deployment_proof_is_visible_without_binding() -> Result<()> {
    for trailing in [false, true] {
        check_legacy_deployment_proof(trailing)?;
    }
    Ok(())
}

fn check_legacy_deployment_proof(trailing: bool) -> Result<()> {
    let (_base, store, mut t, r, bytes) = fixture(ModLoader::Fabric);
    let task = t.deployment_task_id.take().unwrap();
    let record = Record {
        directory: if trailing {
            t.directory.join("")
        } else {
            t.directory.clone()
        },
        core: Core::Fabric,
        minecraft_version: "1.21.4".into(),
        build: None,
        runtime: None,
        launch: None,
        java_major: 21,
        java_program: PathBuf::from("/jre/bin/java"),
        artifact: crate::state::Artifact {
            file: "server.jar".into(),
            url: None,
            sha1: None,
            sha256: None,
            size: 3,
            source: "msl".into(),
        },
        status: Status::Deployed,
        eula: Eula::Accepted,
        server_properties: crate::state::Properties::Written,
        template: None,
        notes: vec![],
        updated_at_ms: 1,
        task_id: Some(task.to_string()),
    };
    store.save(&record).map_err(failure)?;
    let root = Directory::open(&t.directory)?;
    let dir = root.child(t.folder(), true)?.unwrap();
    let path = dir.path.join(&r.name);
    fs::write(&path, &bytes)?;
    let proof = files::Proof::new(
        Uuid::new_v4(),
        &r,
        hex::encode(Sha256::digest(&bytes)),
        gsm_steam_maintenance::object_id(&path)?,
    );
    let hash = hex::encode(Sha256::digest(serde_json::to_vec(&(
        Some(task),
        &proof.identity,
        &r.name,
    ))?));
    fs::write(
        store
            .data_root()
            .join("mods")
            .join(format!("file-{hash}.json")),
        serde_json::to_vec(&proof)?,
    )?;
    let plain = t.directory.clone();
    for directory in [plain.clone(), plain.join("")] {
        t.directory = directory;
        let list = files::inventory(&store, &t, Some(&dir))?;
        assert_eq!(
            list[0].installed.as_ref(),
            Some(&proof),
            "record={:?}, target={:?}",
            record.directory,
            t.directory
        );
    }
    Ok(())
}
