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

pub(super) fn fixture(core: Core) -> (tempfile::TempDir, Store, Target, Release, Vec<u8>) {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path()).unwrap();
    let directory = root.path().join("server with spaces");
    fs::create_dir(&directory).unwrap();
    let t = Target {
        instance_id: Uuid::new_v4(),
        revision: "1".into(),
        deployment_task_id: Uuid::new_v4(),
        mode: "native".into(),
        directory,
        core,
        minecraft_version: "1.21.1".into(),
        build: "42".into(),
    };
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let (name, data) = match core {
        Core::Paper => ("plugin.yml", "name: fixture"),
        Core::Forge => ("META-INF/mods.toml", "modLoader=\"javafml\""),
        _ => ("fabric.mod.json", r#"{"id":"fixture"}"#),
    };
    zip.start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(data.as_bytes()).unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    let r = Release {
        source: "modrinth".into(),
        project_id: "project".into(),
        version_id: "version".into(),
        file_id: "file".into(),
        name: "mod+1.0.jar".into(),
        size: bytes.len() as u64,
        algorithm: "sha512".into(),
        digest: hex::encode(Sha512::digest(&bytes)),
        minecraft_version: t.minecraft_version.clone(),
        loader: core,
        server_side: true,
        required: vec![],
        conflicts: vec![],
    };
    (root, store, t, r, bytes)
}

#[test]
fn upstream_and_name_checks() {
    let (_root, _store, mut t, r, _) = fixture(Core::Fabric);
    assert!(t.validate().is_ok() && r.validate(&t).is_ok());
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
        |f: &mut Release| f.loader = Core::Forge,
        |f: &mut Release| f.server_side = false,
        |f: &mut Release| f.size = 0,
        |f: &mut Release| f.file_id.clear(),
        |f: &mut Release| f.digest.clear(),
    ] {
        let mut bad = r.clone();
        mutate(&mut bad);
        assert!(bad.validate(&t).is_err());
    }
    t.core = Core::Vanilla;
    assert!(t.validate().is_err());
}

#[test]
fn dependencies_require_verified_source_and_version() {
    let (_root, _store, _t, mut r, _) = fixture(Core::Fabric);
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
    let (_root, _store, target, file, _) = fixture(Core::Fabric);
    let tickets = Tickets::default();
    let prepare = |url: &str| Prepare {
        target: target.clone(),
        file: file.clone(),
        url: url.into(),
        request_id: "original".into(),
        snapshot: "a".repeat(64),
    };
    for url in [
        "",
        "http://test.invalid/file",
        "https://user@test.invalid/file",
    ] {
        assert!(tickets.issue(prepare(url)).is_err());
    }
    let result = tickets
        .issue(prepare("https://test.invalid/file?temporary=redacted"))
        .unwrap();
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
    let (_base, _, t, _, _) = fixture(Core::Paper);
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
