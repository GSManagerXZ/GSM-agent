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
fn clone_excludes_only_top_level_junction_before_classification() -> io::Result<()> {
    use gsm_file_access::{CloneRequest, CloneStep};
    use std::fs;

    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let outside = temp.path().join("outside");
    fs::create_dir(&source)?;
    fs::create_dir(&outside)?;
    fs::write(source.join("keep.txt"), b"ok")?;
    let junction = source.join("Runtime");
    let make_junction = |path: &std::path::Path| -> io::Result<()> {
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(path)
            .arg(&outside)
            .output()?;
        assert!(output.status.success(), "junction: {:?}", output.stderr);
        Ok(())
    };
    make_junction(&junction)?;
    let access = Access::for_node("test")?;
    let generation = access.generation()?;
    let run = |name: &str, exclude: &[String]| -> io::Result<()> {
        let target = temp.path().join(name);
        let mut stage = access.begin_clone(CloneRequest {
            source: source.to_str().unwrap(),
            target: target.to_str().unwrap(),
            generation: &generation,
            expected_source: None,
            exclude_top_level: exclude,
        })?;
        while let CloneStep::Continue(_) = stage.advance(1, 64 * 1024)? {}
        Ok(())
    };
    let exclude = &["runtime".to_string()];
    run("copy", exclude)?;
    assert_eq!(fs::read(temp.path().join("copy/keep.txt"))?, b"ok");
    assert_eq!(fs::read_dir(temp.path().join("copy"))?.count(), 1);
    assert_eq!(
        run("rejected", &[]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    fs::remove_dir(junction)?;
    fs::create_dir(source.join("sub"))?;
    let nested = source.join("sub").join("Runtime");
    make_junction(&nested)?;
    assert_eq!(
        run("nested", exclude).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    fs::remove_dir(nested)?;
    fs::create_dir(source.join("sub/.GSM-game-backups"))?;
    fs::create_dir(source.join("sub/.gsm-game-backups-old"))?;
    fs::create_dir(source.join("sub/.gsm-mc-saves"))?;
    run(
        "backup",
        &[".gsm-game-backups".to_owned(), ".gsm-mc-saves".to_owned()],
    )?;
    let sub = temp.path().join("backup/sub");
    assert!(!sub.join(".GSM-game-backups").exists());
    assert!(sub.join(".gsm-game-backups-old").exists());
    assert!(sub.join(".gsm-mc-saves").exists());
    Ok(())
}

#[test]
fn clone_directory_publishes_tree_and_refuses_bad_targets() -> io::Result<()> {
    use gsm_file_access::CloneRequest;
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::write(source.join("a.txt"), b"one")?;
    fs::create_dir(source.join("sub"))?;
    fs::write(source.join("sub/b.txt"), b"two")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    assert!(access.clone_version(&g)?);
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    let receipt = loop {
        match stage.advance(8, 1024 * 1024)? {
            gsm_file_access::CloneStep::Continue(_) => continue,
            gsm_file_access::CloneStep::Done(receipt) => break receipt,
        }
    };
    assert_eq!(receipt.entries, 3);
    assert_eq!(receipt.bytes, 6);
    assert_eq!(fs::read(target.join("a.txt"))?, b"one");
    assert_eq!(fs::read(target.join("sub/b.txt"))?, b"two");
    // 目标已存在、目标位于源内部时，建立事务必须直接拒绝。
    let again = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    assert!(access.begin_clone(again).is_err());
    let inside_target = source.join("inside");
    let inside = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: inside_target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    assert!(access.begin_clone(inside).is_err());
    assert!(!source.join("inside").exists());
    assert_eq!(fs::read_dir(temp.path())?.count(), 2);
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

/// B5：暂存树已含符号链接时取消清理也必须 100% 干净。
/// 需要 SeCreateSymbolicLinkPrivilege；缺权限的环境按环境限制通过。
#[test]
fn clone_abort_cleans_staging_that_already_holds_symlinks() -> io::Result<()> {
    use gsm_file_access::{CloneRequest, CloneStep};
    use std::fs;
    use std::os::windows::fs::symlink_file;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::create_dir(source.join("lib"))?;
    fs::write(source.join("lib/so"), b"so")?;
    if symlink_file(r"lib\so", source.join("current")).is_err() {
        eprintln!("环境缺少符号链接特权，跳过暂存符号链接清理验证");
        return Ok(());
    }
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    // 推进到复制阶段（链接已写入暂存树）再取消。
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress)
                if progress.phase == gsm_file_access::ClonePhase::Copying =>
            {
                break;
            }
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    stage.abort()?;
    assert_eq!(
        fs::read_dir(temp.path())?.count(),
        1,
        "暂存与目标都不得残留"
    );
    Ok(())
}

/// B10：复制完成、发布前目标被抢占时返回确定的 AlreadyExists，
/// 暂存无残留且抢占目标保持原样，绝不升级为结果未知。
#[test]
fn clone_publish_conflict_is_a_definite_failure() -> io::Result<()> {
    use gsm_file_access::{ClonePhase, CloneRequest, CloneStep};
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::write(source.join("data"), b"value")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => break,
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    fs::create_dir(&target)?;
    fs::write(target.join("marker"), b"unrelated")?;
    let error = stage.advance(8, 1024 * 1024).expect_err("conflict");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    stage.abort()?;
    assert_eq!(fs::read(target.join("marker"))?, b"unrelated");
    assert_eq!(fs::read_dir(temp.path())?.count(), 2);
    Ok(())
}

/// 源句柄允许共享删除：进入提交阶段后源目录被改名并在原址重建时，
/// 每次改名发布前必须重开比对源身份，拒绝把旧树发布出去。
#[test]
fn clone_commit_refuses_swapped_source_directory() -> io::Result<()> {
    use gsm_file_access::{ClonePhase, CloneRequest, CloneStep};
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::write(source.join("a.txt"), b"original")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => break,
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    // 换源：源目录被改名走，原址建一个内容不同的新目录。
    fs::rename(&source, temp.path().join("moved"))?;
    fs::create_dir(&source)?;
    fs::write(source.join("a.txt"), b"replacement")?;
    let error = stage.advance(8, 1024 * 1024).expect_err("swapped source");
    assert_eq!(
        error.kind(),
        io::ErrorKind::InvalidData,
        "换源后必须按身份变化拒绝发布：{error}"
    );
    assert!(!target.exists(), "旧树不得发布到原址新目录");
    stage
        .abort()
        .map_err(|e| io::Error::other(format!("abort: {e}")))?;
    assert_eq!(
        fs::read(temp.path().join("moved/a.txt"))?,
        b"original",
        "改名走的源目录必须原样保留"
    );
    assert_eq!(
        fs::read(source.join("a.txt"))?,
        b"replacement",
        "原址新目录不得被覆盖"
    );
    assert_eq!(fs::read_dir(temp.path())?.count(), 2, "暂存不得残留");
    Ok(())
}

/// 目标父目录只在开始时解析同样存在缺口：进入提交阶段后，暂存树根
/// 句柄仍以 DELETE 访问权（共享 7）打开在目标父目录的子树内。NTFS 对
/// 子树内仍有任何打开句柄的目录执行 FileRenameInformation 确定返回
/// os error 5（FILE_SHARE_DELETE 只放行句柄自身，不放行祖先目录改名），
/// 换父在源头即被阻断，PublishGuard::pin 根本轮不到执行。此处直接
/// 验证这道屏障，并确认改名未发生、旧树未发布；关闭子树句柄后的
/// 真实换父与 PublishGuard 拒绝发布见 relative.rs 的
/// publish_guard_tests。
#[test]
fn clone_commit_refuses_swapped_target_parent() -> io::Result<()> {
    use gsm_file_access::{ClonePhase, CloneRequest, CloneStep};
    use std::fs;
    let temp = tempfile::tempdir()?;
    let outer = temp.path().join("outer");
    let source = temp.path().join("game");
    let target = outer.join("clone");
    fs::create_dir(&source)?;
    fs::create_dir(&outer)?;
    fs::write(source.join("a.txt"), b"original")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => break,
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    // 换父：目标父目录子树内仍有暂存句柄时，改名必须被 NTFS 以
    // os error 5 拒绝，原父目录与暂存都原位未动。
    let rename_error = fs::rename(&outer, temp.path().join("outer-moved"))
        .expect_err("持暂存子树句柄时换父必须被 NTFS 拒绝");
    assert_eq!(rename_error.raw_os_error(), Some(5), "{rename_error}");
    assert!(
        !temp.path().join("outer-moved").exists(),
        "换父改名不得部分成功"
    );
    assert!(!target.exists(), "不得发布到原址新父目录");
    stage
        .abort()
        .map_err(|e| io::Error::other(format!("abort: {e}")))?;
    assert_eq!(
        fs::read_dir(&outer)?.count(),
        0,
        "原父目录内的暂存必须清理干净"
    );
    assert_eq!(
        fs::read_dir(temp.path())?.count(),
        2,
        "暂存与目标都不得残留"
    );
    Ok(())
}

/// B7：SUBST 卷根别名与源目录同卷号+文件 ID 时必须拒绝克隆。
/// 需要subst可用且存在空闲盘符；否则按环境限制跳过。
#[test]
fn clone_refuses_subst_volume_root_alias() -> io::Result<()> {
    use gsm_file_access::CloneRequest;
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    fs::create_dir(&source)?;
    fs::write(source.join("data"), b"value")?;
    let mut letter = None;
    for candidate in b"VYZXW" {
        let drive = format!("{}:", *candidate as char);
        let status = std::process::Command::new("subst")
            .arg(&drive)
            .arg(&source)
            .output()?;
        if status.status.success() {
            letter = Some(drive);
            break;
        }
    }
    let Some(drive) = letter else {
        eprintln!("环境无法建立 SUBST 卷根别名，跳过卷根拦截验证");
        return Ok(());
    };
    // B10：映射建立成功后立即注册 RAII 清理；任何 panic/提前返回都
    // 必定撤销盘符映射，不向系统泄漏 X: 之类的 SUBST。
    struct SubstGuard(String);
    impl Drop for SubstGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("subst")
                .arg(&self.0)
                .arg("/D")
                .output();
        }
    }
    let _guard = SubstGuard(drive.clone());
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: &format!(r"{drive}\copy"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let error = access
        .begin_clone(request)
        .err()
        .expect("volume-root alias refused");
    assert!(error.to_string().contains("位于源目录内部"), "{error}");
    assert!(
        std::process::Command::new("subst")
            .arg(&drive)
            .arg("/D")
            .output()?
            .status
            .success(),
        "subst 清理必须把盘符与删除标记分开传参"
    );
    drop(_guard);
    assert_eq!(fs::read_dir(temp.path())?.count(), 1);
    Ok(())
}

/// NIT 3：大单文件分块写入后字节进度实时累加，不必等 EOF。
#[test]
fn clone_byte_progress_advances_per_chunk_before_eof() -> io::Result<()> {
    use gsm_file_access::{CloneRequest, CloneStep};
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    let payload: Vec<u8> = (0..4 * 64 * 1024).map(|i| (i % 251) as u8).collect();
    fs::write(source.join("big.bin"), &payload)?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    // B9：全程统一 64 KiB 预算推进；256 KiB 文件用例不得用大预算单步
    // 完成扫描+复制并丢弃进度，否则中间进度值必为空。
    let mut seen = Vec::new();
    loop {
        match stage.advance(8, 64 * 1024)? {
            CloneStep::Continue(progress)
                if progress.phase == gsm_file_access::ClonePhase::Copying =>
            {
                seen.push(progress.copied_bytes);
            }
            CloneStep::Continue(_) => continue,
            CloneStep::Done(receipt) => {
                assert_eq!(receipt.bytes, payload.len() as u64);
                break;
            }
        }
    }
    assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "{seen:?}");
    assert!(
        seen.iter().any(|v| *v > 0 && *v < payload.len() as u64),
        "分块进度必须早于 EOF 上报：{seen:?}"
    );
    assert_eq!(fs::read(target.join("big.bin"))?, payload);
    Ok(())
}

/// B3：SUBST 盘符映射源目录的子目录时，目标 `X:\copy` 的真实物理位置
/// 落在源树内部，必须凭父句柄最终物理路径的祖先身份核查拒绝。
#[test]
fn clone_refuses_subst_target_inside_source_tree() -> io::Result<()> {
    use gsm_file_access::CloneRequest;
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let sub = source.join("sub");
    fs::create_dir_all(&sub)?;
    fs::write(source.join("data"), b"value")?;
    let mut letter = None;
    for candidate in b"VYZXW" {
        let drive = format!("{}:", *candidate as char);
        let status = std::process::Command::new("subst")
            .arg(&drive)
            .arg(&sub)
            .output()?;
        if status.status.success() {
            letter = Some(drive);
            break;
        }
    }
    let Some(drive) = letter else {
        eprintln!("环境无法建立 SUBST 卷根别名，跳过源树内部拦截验证");
        return Ok(());
    };
    struct SubstGuard(String);
    impl Drop for SubstGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("subst")
                .arg(&self.0)
                .arg("/D")
                .output();
        }
    }
    let _guard = SubstGuard(drive.clone());
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: &format!(r"{drive}\copy"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let error = access
        .begin_clone(request)
        .err()
        .expect("SUBST 隐藏的源树内部目标必须拒绝");
    assert!(error.to_string().contains("位于源目录内部"), "{error}");
    assert!(!sub.join("copy").exists(), "源树内不得出现暂存或目标");
    assert_eq!(fs::read_dir(temp.path())?.count(), 1);
    Ok(())
}

/// B6：发布前暂存树被塞入额外条目时，整树条目身份复核拒绝发布；
/// 取消后暂存（含外来条目）100% 干净。嵌套场景：未记录条目位于已
/// 记录的暂存子目录内部且带只读属性，已核实目录遇 DirectoryNotEmpty
/// 必须先安全清空残项再删，绝不让清理提前失败留下暂存树。
#[test]
fn clone_commit_rejects_extra_staged_entries() -> io::Result<()> {
    use gsm_file_access::{ClonePhase, CloneRequest, CloneStep};
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::write(source.join("data"), b"value")?;
    fs::create_dir(source.join("sub"))?;
    fs::write(source.join("sub/data"), b"nested")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => break,
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    // 外部篡改：向暂存根与已记录的暂存子目录各塞入未记录文件，
    // 子目录内的残项带只读属性。
    let staged = fs::read_dir(temp.path())?
        .map(|item| item.expect("entry").path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".gsm-stage-"))
        })
        .expect("private staging tree visible in the target parent");
    fs::write(staged.join("planted"), b"extra")?;
    fs::write(staged.join("sub/planted"), b"readonly extra")?;
    let mut permissions = fs::metadata(staged.join("sub/planted"))?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(staged.join("sub/planted"), permissions)?;
    let error = stage.advance(8, 1024 * 1024).expect_err("tamper refused");
    assert_eq!(
        error.kind(),
        io::ErrorKind::InvalidData,
        "条目身份复核失败必须按 changed 拒绝：{error}"
    );
    assert!(!target.exists(), "篡改后不得发布");
    stage
        .abort()
        .map_err(|e| io::Error::other(format!("abort: {e}")))?;
    assert_eq!(
        fs::read_dir(temp.path())?.count(),
        1,
        "暂存树（含外来条目）必须清理干净"
    );
    Ok(())
}

/// B7：暂存子文件带只读属性且发布前目标被抢占时，返回确定的
/// AlreadyExists，暂存清理成功，绝不静默吞掉清理失败或误报成功。
#[test]
fn clone_conflict_with_readonly_children_cleans_staging() -> io::Result<()> {
    use gsm_file_access::{ClonePhase, CloneRequest, CloneStep};
    use std::fs;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::write(source.join("ro.txt"), b"readonly")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => break,
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    // B10：writer 只复制字节，源只读属性不会带进暂存树；直接把已记录的
    // 暂存子文件设为只读，删除句柄缺 FILE_WRITE_ATTRIBUTES 也必须能剥离。
    let staged = fs::read_dir(temp.path())?
        .map(|item| item.expect("entry").path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".gsm-stage-"))
        })
        .expect("private staging tree visible in the target parent");
    let staged_file = staged.join("ro.txt");
    let mut permissions = fs::metadata(&staged_file)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&staged_file, permissions)?;
    fs::create_dir(&target)?;
    fs::write(target.join("jam"), b"unrelated")?;
    let error = stage.advance(8, 1024 * 1024).expect_err("conflict");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    // 冲突后显式 abort：只读子文件的剥离与清理失败必须如实上报。
    stage
        .abort()
        .map_err(|e| io::Error::other(format!("abort: {e}")))?;
    assert_eq!(fs::read(target.join("jam"))?, b"unrelated");
    assert_eq!(
        fs::read_dir(temp.path())?.count(),
        2,
        "只读暂存子项不得残留"
    );
    Ok(())
}

/// B3：已记录的只读暂存子项若是同卷目录外外部原件的硬链接，取消清理
/// 时剥离只读会同时篡改暂存树之外的外部原件。清理必须保留只读属性并
/// 明确报清理失败，绝不静默波及外部文件。
#[test]
fn clone_abort_preserves_external_readonly_hardlink_of_recorded_child() -> io::Result<()> {
    use gsm_file_access::{ClonePhase, CloneRequest, CloneStep};
    use std::fs::{self, hard_link};
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::write(source.join("ro.txt"), b"readonly")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => break,
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    let staged = fs::read_dir(temp.path())?
        .map(|item| item.expect("entry").path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".gsm-stage-"))
        })
        .expect("private staging tree visible in the target parent");
    let staged_file = staged.join("ro.txt");
    let mut permissions = fs::metadata(&staged_file)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&staged_file, permissions)?;
    // 外部对已记录暂存子项新增硬链接：两次身份比较必然相等，剥离只读
    // 会去掉暂存树之外外部原件的只读属性。发布前整树复核先于改名执行，
    // 多硬链接的已记录项被按 PermissionDenied 拒绝，走不到目标冲突，
    // 因此直接断言提交失败并在此路径上触发 abort。
    let outside = temp.path().join("outside.txt");
    hard_link(&staged_file, &outside)?;
    let error = stage.advance(8, 1024 * 1024).expect_err("conflict");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    // 取消清理必须失败：多硬链接只读项保留只读属性，外部原件不受影响。
    let abort_error = stage
        .abort()
        .expect_err("multi-link readonly child must fail cleanup");
    assert_eq!(
        abort_error.kind(),
        io::ErrorKind::PermissionDenied,
        "{abort_error}"
    );
    assert_eq!(fs::read(&outside)?, b"readonly", "外部原件内容不变");
    assert!(
        fs::metadata(&outside)?.permissions().readonly(),
        "外部原件只读属性必须保留"
    );
    assert!(
        staged_file.exists(),
        "多硬链接只读暂存项在清理被拒后不得消失"
    );
    Ok(())
}

/// B3：未记录残项若是同卷目录外的只读硬链接（身份比较必然相等），
/// 兜底清理剥离只读同样会篡改外部原件；sweep 路径必须保留只读并
/// 明确报清理失败。
///
/// 注入方向：暂存根句柄在提交阶段以 DELETE 访问权保持打开，而
/// CreateHardLinkW 与 FileLinkInformation 的内核路径（WDK
/// IopOpenLinkOrRenameTarget）重开目标父目录时申请
/// FILE_WRITE_DATA | SYNCHRONIZE 且共享模式不含 FILE_SHARE_DELETE，
/// 与已授予的 DELETE 位确定冲突（os error 32），外部原件无法直接
/// 链接进暂存树。因此反向注入：先在暂存树内新建只读残项（新名字
/// 创建不做父目录重开，不受 DELETE 持有影响；已记录项同理可按路径
/// 重开属性），再对暂存树外的外部原件补硬链接——未记录只读多硬
/// 链接残项的最终状态与原意图完全一致。
#[test]
fn clone_abort_preserves_external_readonly_hardlink_of_planted_entry() -> io::Result<()> {
    use gsm_file_access::{ClonePhase, CloneRequest, CloneStep};
    use std::fs::{self, hard_link};
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("game");
    let target = temp.path().join("clone");
    fs::create_dir(&source)?;
    fs::write(source.join("data"), b"value")?;
    let access = Access::for_node("test")?;
    let g = access.generation()?;
    let request = CloneRequest {
        source: source.to_str().expect("utf-8"),
        target: target.to_str().expect("utf-8"),
        generation: &g,
        expected_source: None,
        exclude_top_level: &[],
    };
    let mut stage = access.begin_clone(request)?;
    loop {
        match stage.advance(8, 1024 * 1024)? {
            CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => break,
            CloneStep::Continue(_) => continue,
            CloneStep::Done(_) => panic!("clone should not have published"),
        }
    }
    let staged = fs::read_dir(temp.path())?
        .map(|item| item.expect("entry").path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".gsm-stage-"))
        })
        .expect("private staging tree visible in the target parent");
    // 反向注入：先在暂存树内新建未记录只读残项，再硬链接到暂存树外
    // 的外部原件（链接目标父目录为不含 DELETE 持有的临时根，与通过
    // 的已记录项孪生测试同一内核路径）。未记录残项阻断发布，兜底清理
    // 时绝不能剥离外部原件的只读属性。
    let planted = staged.join("planted");
    fs::write(&planted, b"original")?;
    let mut permissions = fs::metadata(&planted)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&planted, permissions)?;
    let outside = temp.path().join("outside.bin");
    hard_link(&planted, &outside)?;
    let error = stage.advance(8, 1024 * 1024).expect_err("tamper refused");
    assert_eq!(
        error.kind(),
        io::ErrorKind::InvalidData,
        "未记录残项必须按 changed 拒绝发布：{error}"
    );
    let abort_error = stage
        .abort()
        .expect_err("multi-link readonly planted entry must fail cleanup");
    assert_eq!(
        abort_error.kind(),
        io::ErrorKind::PermissionDenied,
        "{abort_error}"
    );
    assert_eq!(fs::read(&outside)?, b"original", "外部原件内容不变");
    assert!(
        fs::metadata(&outside)?.permissions().readonly(),
        "外部原件只读属性必须保留"
    );
    assert!(planted.exists(), "多硬链接只读残项在清理被拒后不得消失");
    Ok(())
}
