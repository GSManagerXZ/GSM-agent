#![cfg(windows)]

use gsm_file_access::{Access, EntryKind, WriteMode};
use std::io::{self, Read, Seek, SeekFrom, Write};

#[test]
#[ignore = "手工测量本地一万项实例目录的热缓存首页"]
fn measure_instance_page() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("game");
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let scoped =
        access.instance(&access.bind_directory(root.to_str().unwrap(), &g, true, false)?)?;
    for i in 0..10_000 {
        std::fs::write(root.join(format!("entry-{i:04}")), [])?;
    }
    let mut samples = Vec::new();
    for _ in 0..21 {
        let start = std::time::Instant::now();
        let page = scoped.list("", &g, None, 100)?;
        samples.push(start.elapsed());
        assert_eq!(page.len(), 100);
        assert_eq!(page[99].name, "entry-0099");
    }
    let warm = &mut samples[1..];
    warm.sort();
    eprintln!("一万项取一百项，20 次 p50={:?} p95={:?}", warm[9], warm[18]);
    Ok(())
}

#[test]
fn access_outside_install_and_atomic_staging() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("中文 name.txt");
    let p = p.to_str().unwrap();
    let access = Access::for_node("test")?;
    let generation = access.generation()?;
    let mut stage = access.begin_write(p, &generation, WriteMode::CreateNew)?;
    stage.write_all(b"hello world")?;
    assert!(!std::path::Path::new(p).exists());
    stage.commit()?;
    let mut reader = access.open_read(p, &generation)?;
    assert_eq!(reader.metadata().kind, EntryKind::File);
    assert_eq!(reader.metadata().size, 11);
    reader.seek(SeekFrom::Start(6))?;
    let mut out = String::new();
    reader.read_to_string(&mut out)?;
    assert_eq!(out, "world");
    drop(reader);
    assert!(
        access
            .begin_write(p, &generation, WriteMode::CreateNew)
            .is_err()
    );
    let mut stage = access.begin_write(p, &generation, WriteMode::Replace)?;
    stage.write_all(b"discarded")?;
    stage.abort()?;
    assert_eq!(std::fs::read(p)?, b"hello world");
    let mut stage = access.begin_write(p, &generation, WriteMode::Replace)?;
    stage.write_all(b"bye")?;
    stage.commit()?;
    assert_eq!(std::fs::read(p)?, b"bye");
    assert!(access.open_read(p, "wrong generation").is_err());
    assert!(access.open_read(r"\\.\NUL", &generation).is_err());
    Ok(())
}

#[test]
fn replacing_hard_link_changes_only_the_requested_path() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("target.zip");
    let linked = dir.path().join("linked.zip");
    std::fs::write(&target, b"original")?;
    std::fs::hard_link(&target, &linked)?;
    let access = Access::for_node("test")?;
    let generation = access.generation()?;
    let mut writer =
        access.begin_write(target.to_str().unwrap(), &generation, WriteMode::Replace)?;
    writer.write_all(b"replacement")?;
    writer.commit()?;
    assert_eq!(std::fs::read(&target)?, b"replacement");
    assert_eq!(std::fs::read(&linked)?, b"original");
    Ok(())
}

#[test]
fn recursive_handles_and_version_guard() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let access = Access::for_node("test")?;
    let strict = access.recursive();
    let g = access.generation()?;
    let child = temp.path().join("tree");
    let dest = child.to_str().unwrap();
    let stage = strict
        .begin_directory(dest, &g)
        .map_err(|e| io::Error::other(format!("begin_directory: {e}")))?;
    stage
        .mkdir("nested")
        .map_err(|e| io::Error::other(format!("mkdir: {e}")))?;
    let mut writer = stage
        .begin_write("nested/中文")
        .map_err(|e| io::Error::other(format!("begin_write: {e}")))?;
    writer.write_all(b"original")?;
    writer
        .commit()
        .map_err(|e| io::Error::other(format!("writer.commit: {e}")))?;
    stage
        .commit()
        .map_err(|e| io::Error::other(format!("stage.commit: {e}")))?;
    assert_eq!(strict.list(dest, &g, None, 5)?[0].name, "nested");
    let name = child.join("nested/中文");
    let path = name.to_str().unwrap();
    let file = strict.stat(path, &g)?;
    let mut a = access.begin_write(path, &g, WriteMode::IfRevision(file.revision.clone()))?;
    let mut b = access.begin_write(path, &g, WriteMode::IfRevision(file.revision))?;
    a.write_all(b"new")?;
    b.write_all(b"stale")?;
    a.commit()?;
    assert!(matches!(b.commit(), Err(e) if e.kind() == io::ErrorKind::InvalidData));
    let mut reader = strict.open_read(path, &g)?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    drop(reader);
    assert_eq!(bytes, b"new");
    let file = strict.stat(path, &g)?;
    assert!(strict.delete_if(path, &g, false, "wrong").is_err());
    strict.delete_if(path, &g, false, &file.identity)?;
    let junction = temp.path().join("junction");
    let status = std::process::Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(&junction)
        .arg(child.join("nested"))
        .output()?;
    assert!(status.status.success(), "junction: {:?}", status.stderr);
    assert!(
        strict
            .list(junction.to_str().unwrap(), &g, None, 5)
            .is_err()
    );
    assert!(
        strict
            .mkdir(junction.join("untouched").to_str().unwrap(), &g)
            .is_err()
    );
    assert!(!child.join("nested/untouched").exists());
    std::fs::remove_dir(junction)?;
    let mut stage = strict.begin_directory(dest, &g)?;
    stage.mkdir("published")?;
    let mut kept = stage.begin_write("published/kept")?;
    kept.write_all(b"kept")?;
    kept.commit()?;
    stage.mkdir("discarded")?;
    let mut discarded = stage.begin_write("discarded/tmp")?;
    discarded.write_all(b"tmp")?;
    discarded.commit()?;
    stage.publish_child("published")?;
    stage.abort()?;
    assert_eq!(std::fs::read(child.join("published/kept"))?, b"kept");
    assert!(!child.join("discarded").exists());
    assert_eq!(std::fs::read_dir(temp.path())?.count(), 1);
    Ok(())
}

#[test]
fn instance_directory_move_checks_identity_and_delete_sharing() -> io::Result<()> {
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("game");
    fs::create_dir(&root)?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let binding = access.bind_directory(root.to_str().unwrap(), &g, false, false)?;
    let scoped = access.instance(&binding)?;
    scoped.mkdir("world", &g)?;
    let mut writer = scoped.begin_write("world/level.dat", &g, WriteMode::CreateNew)?;
    writer.write_all(b"level")?;
    writer.commit()?;
    let proof = scoped.instance_proof("world", &g)?;
    let held = fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x02000000)
        .share_mode(1)
        .open(root.join("world"))?;
    assert!(scoped.move_directory("world", "moved", &g, &proof).is_err());
    assert!(root.join("world").join("level.dat").exists());
    drop(held);
    scoped.move_directory("world", "moved", &g, &proof)?;
    assert!(root.join("moved").join("level.dat").exists());
    let mut wrong = scoped.instance_proof("moved", &g)?;
    wrong.birth = Some("0".into());
    assert!(scoped.move_directory("moved", "world", &g, &wrong).is_err());
    scoped.move_directory("moved", "world", &g, &proof)?;
    assert_eq!(fs::read(root.join("world").join("level.dat"))?, b"level");
    Ok(())
}

#[test]
fn instance_rejects_aliases_links_and_root_replacement() -> io::Result<()> {
    use std::fs;
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("game");
    let other = temp.path().join("outside");
    fs::create_dir(&other)?;
    fs::write(other.join("private.txt"), b"outside")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let original = access.bind_directory(root.to_str().unwrap(), &g, true, false)?;
    let scoped = access.instance(&original)?;
    fs::write(root.join("save.txt"), b"original")?;
    fs::write(root.join("existing.txt"), b"keep")?;
    fs::hard_link(other.join("private.txt"), root.join("hard"))?;
    let junction = root.join("junction");
    let fixture = std::process::Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&other)
        .output()?;
    assert!(fixture.status.success());
    for name in [
        "../outside/private.txt",
        "junction/private.txt",
        "hard",
        "save.txt:track",
        "CON.txt",
        "COM¹.dat",
        "NUL ",
        "save.txt.",
        r"C:\yes",
        "SAVE.TXT",
    ] {
        assert!(scoped.open_read(name, &g).is_err(), "{name}");
    }
    assert!(scoped.mkdir("CON.txt", &g).is_err());
    assert_eq!(
        scoped
            .list("", &g, None, 10)
            .map_err(|e| io::Error::other(format!("list: {e}")))?
            .iter()
            .filter(|e| e.kind == EntryKind::Other)
            .count(),
        2
    );
    assert!(scoped.rename("save.txt", "existing.txt", &g).is_err());
    assert_eq!(fs::read(root.join("existing.txt"))?, b"keep");
    let phase = |name| move |e| io::Error::other(format!("{name}: {e}"));
    scoped.mkdir("dirname", &g).map_err(phase("mkdir"))?;
    scoped
        .rename("save.txt", "dirname/moved.txt", &g)
        .map_err(phase("rename"))?;
    let version = scoped
        .stat("dirname/moved.txt", &g)
        .map_err(phase("stat"))?
        .revision;
    let mut staged = scoped
        .begin_write(
            "dirname/moved.txt",
            &g,
            WriteMode::IfRevision(version.clone()),
        )
        .map_err(phase("stage first"))?;
    let stale = scoped
        .begin_write("dirname/moved.txt", &g, WriteMode::IfRevision(version))
        .map_err(phase("stage second"))?;
    staged.write_all(b"new")?;
    let saved = staged
        .commit()
        .map_err(|e| io::Error::other(format!("scoped IfRevision: {e}")))?;
    assert!(stale.commit().is_err());
    assert_eq!(fs::read(root.join("dirname/moved.txt"))?, b"new");
    assert_eq!(
        scoped.stat("dirname/moved.txt", &g)?.revision,
        saved.revision
    );
    let mut expired = scoped.begin_write("expired", &g, WriteMode::CreateNew)?;
    expired.write_all(b"expired")?;
    assert!(expired.commit_before(0).is_err());
    assert!(!root.join("expired").exists());
    let mut uploading = scoped.begin_write("incoming", &g, WriteMode::CreateNew)?;
    uploading.write_all(b"upload")?;
    assert!(fs::rename(&root, temp.path().join("old")).is_err());
    uploading.abort()?;
    fs::remove_dir(junction)?;
    fs::rename(&root, temp.path().join("old"))?;
    fs::create_dir(&root)?;
    assert!(
        scoped
            .begin_write("incoming", &g, WriteMode::CreateNew)
            .is_err()
    );
    assert!(!root.join("incoming").exists());
    assert_eq!(fs::read(other.join("private.txt"))?, b"outside");
    Ok(())
}

#[test]
fn tree_writes_direct_children_once_and_publishes_only_on_commit() -> io::Result<()> {
    use std::fs;
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("game");
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let scoped =
        access.instance(&access.bind_directory(root.to_str().unwrap(), &g, true, false)?)?;
    for (client, name) in [(&scoped, "new"), (&access.recursive(), "copied")] {
        let target = root.join(name);
        let dest = if client.is_instance() {
            name
        } else {
            target.to_str().unwrap()
        };
        let stage = client.begin_directory(dest, &g)?;
        let mut partial = stage.begin_write("child")?;
        partial.write_all(b"partial")?;
        assert!(!target.exists());
        // 树内直接占用最终子项名，同名写入不能同时成功，也无需提交时二次改名。
        assert!(stage.begin_write("child").is_err());
        partial.abort()?;
        let mut writer = stage.begin_write("child")?;
        writer.write_all(b"original")?;
        writer.commit()?;
        assert!(stage.begin_write("child").is_err());
        assert!(!target.exists());
        stage.commit()?;
        assert_eq!(fs::read(target.join("child"))?, b"original");
        assert_eq!(fs::read_dir(target)?.count(), 1);
    }
    assert_eq!(fs::read_dir(root)?.count(), 2);
    Ok(())
}

#[test]
fn busy_user_file_is_not_moved_after_reader_releases_it() -> io::Result<()> {
    use std::{fs, os::windows::fs::OpenOptionsExt, sync::mpsc, thread, time::Duration};
    let temp = tempfile::tempdir()?;
    let access = Access::for_node("test")?.recursive();
    let g = access.generation()?;
    let source = temp.path().join("save");
    let dest = temp.path().join("moved");
    fs::write(&source, b"original")?;
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&source)?;
    let (done, release) = mpsc::channel();
    let result = thread::scope(|s| {
        s.spawn(move || {
            let _ = release.recv_timeout(Duration::from_secs(1));
            drop(reader);
        });
        let result = access.rename(source.to_str().unwrap(), dest.to_str().unwrap(), &g);
        let _ = done.send(());
        result
    });
    assert_eq!(result.unwrap_err().raw_os_error(), Some(32));
    assert_eq!(fs::read(&source)?, b"original");
    assert!(!dest.exists());
    access.rename(source.to_str().unwrap(), dest.to_str().unwrap(), &g)?;
    assert_eq!(fs::read(dest)?, b"original");
    Ok(())
}

#[test]
fn competing_move_and_upload_publish_only_once() -> io::Result<()> {
    use std::{fs, sync::Barrier, thread};
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("game");
    let access = Access::for_node("race")?;
    let g = access.generation()?;
    let bound =
        access.instance(&access.bind_directory(root.to_str().unwrap(), &g, true, false)?)?;
    fs::write(root.join("source"), b"initial")?;
    fs::write(root.join("target"), b"original")?;
    let stale = bound.stat("source", &g)?.revision;
    let dest = bound.stat("target", &g)?.revision;
    fs::write(root.join("source"), b"changed source")?;
    assert!(
        bound
            .instance_move("source", "target", &g, &stale, Some(&dest))
            .is_err()
    );
    let source = bound.stat("source", &g)?.revision;
    let mode = WriteMode::IfRevision(dest.clone());
    let expired = bound.begin_write("target", &g, mode.clone())?;
    assert!(expired.commit_before(0).is_err());
    assert_eq!(fs::read(root.join("target"))?, b"original");
    let mut upload = bound.begin_write("target", &g, mode)?;
    upload.write_all(b"uploaded")?;
    let barrier = Barrier::new(2);
    let (moved, uploaded) = thread::scope(|scope| {
        let moving = scope.spawn(|| {
            barrier.wait();
            bound
                .instance_move("source", "target", &g, &source, Some(&dest))
                .is_ok()
        });
        barrier.wait();
        let uploaded = upload.commit_before(u64::MAX).is_ok();
        (moving.join().unwrap(), uploaded)
    });
    assert_ne!(moved, uploaded);
    if moved {
        assert!(!root.join("source").exists());
        assert_eq!(fs::read(root.join("target"))?, b"changed source");
    } else {
        assert_eq!(fs::read(root.join("source"))?, b"changed source");
        assert_eq!(fs::read(root.join("target"))?, b"uploaded");
    }
    Ok(())
}
