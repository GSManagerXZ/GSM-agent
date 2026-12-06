#![cfg(windows)]

use gsm_file_access::{Access, EntryKind, WriteMode};
use std::io::{self, Read, Seek, SeekFrom, Write};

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
