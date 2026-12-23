use super::*;
use std::{fs, io::Write};

#[test]
fn core_fallback_stops_before_local_publication() {
    use crate::deploy::core_candidate;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("server.jar");
    let failure = error(CallCode::Unavailable, "下载源暂不可用");
    assert!(matches!(
        core_candidate(Err(failure), &target, |_| {}),
        Ok(None)
    ));

    let verified = Verified {
        file: stage_in(dir.path()).unwrap(),
        downloaded: Downloaded {
            size: 0,
            sha1: String::new(),
            sha256: String::new(),
        },
    };
    fs::write(&target, b"original").unwrap();
    let result = core_candidate(Ok(verified), &target, |_| panic!("提交失败不应切换来源"));
    assert!(matches!(
        result,
        Err(CallError {
            code: CallCode::Unavailable,
            ..
        })
    ));
    assert_eq!(fs::read(target).unwrap(), b"original");
}

#[test]
fn only_one_competing_core_download_is_published() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("server.jar");
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let publish = |byte: u8| {
            let mut file = stage_in(dir.path()).unwrap();
            file.write_all(&[byte]).unwrap();
            ready.wait();
            commit_download(file, &target, Publish::ServerJar)
        };
        let first = scope.spawn(move || publish(1));
        let second = publish(2);
        let first = first.join().unwrap();
        let (winner, conflict) = if first.is_ok() {
            (1, second)
        } else {
            (2, first)
        };
        assert_eq!(
            conflict.unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&target).unwrap(), [winner]);
    });
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "仅在隔离 Linux 环境中以 root 创建两种真实身份的临时夹具"]
fn container_jar_permissions() -> std::io::Result<()> {
    use std::io::ErrorKind::PermissionDenied;
    use std::os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown, symlink},
            process::CommandExt,
        },
    };

    let shared = Path::new("shared");
    let jar = shared.join("server.jar");
    let installer = shared.join("installer.jar");
    let archive = shared.join("server.zip");
    if unsafe { libc::geteuid() } == 0 {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755))?;
        let gid = 30000 + std::process::id() % 10000;
        let agent = gid + 1;
        let game = gid + 2;
        for (name, uid, group, mode) in [
            ("shared", 0, gid, 0o2770),
            ("locked", 0, 0, 0o755),
            ("mismatch", agent, gid + 3, 0o2770),
        ] {
            let path = dir.path().join(name);
            fs::create_dir(&path)?;
            chown(&path, Some(uid), Some(group))?;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
        let binary = fs::File::open(std::env::current_exe()?)?;
        for (role, uid) in [("agent", agent), ("game", game)] {
            let status =
                std::process::Command::new(format!("/proc/self/fd/{}", binary.as_raw_fd()))
                    .args([
                        "--exact",
                        "net::tests::container_jar_permissions",
                        "--ignored",
                        "--nocapture",
                    ])
                    .current_dir(dir.path())
                    .env("GSM_CONTAINER_ACTIVATION", "1")
                    .env("GSM_MC_TEST_ROLE", role)
                    .gid(gid)
                    .uid(uid)
                    .status()?;
            assert!(status.success(), "{role} 子进程失败：{status}");
        }
        let file = fs::metadata(dir.path().join(jar))?;
        assert_eq!(
            (file.uid(), file.gid(), file.mode() & 0o7777),
            (agent, gid, 0o640)
        );
        for (name, mode, count) in [
            ("shared", 0o2770, 4),
            ("locked", 0o755, 0),
            ("mismatch", 0o2770, 0),
        ] {
            let path = dir.path().join(name);
            assert_eq!(fs::metadata(&path)?.mode() & 0o7777, mode);
            assert_eq!(fs::read_dir(path)?.count(), count);
        }
    } else if std::env::var("GSM_MC_TEST_ROLE").as_deref() == Ok("agent") {
        assert_eq!(
            stage_in(Path::new("locked")).unwrap_err().kind(),
            PermissionDenied
        );
        let wrong = Path::new("mismatch");
        let err = commit_download(
            stage_in(wrong)?,
            &wrong.join("server.jar"),
            Publish::ServerJar,
        )
        .unwrap_err();
        assert!(err.to_string().contains("共享组"));

        // O_PATH 句柄可查身份但不能 fchmod，确保权限失败不会留下成品或暂存。
        let path = stage_in(shared)?.into_temp_path();
        let file = fs::File::options()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(&path)?;
        let staged = tempfile::NamedTempFile::from_parts(file, path);
        let err = commit_download(staged, &jar, Publish::ServerJar).unwrap_err();
        assert!(err.to_string().contains("读取权限失败"));
        assert_eq!(fs::read_dir(shared)?.count(), 0);

        for (path, publish) in [
            (&installer, Publish::ReplacePrivate),
            (&archive, Publish::NewPrivate),
            (&jar, Publish::ServerJar),
        ] {
            let mut staged = stage_in(shared)?;
            staged.write_all(b"fixture")?;
            assert_eq!(staged.as_file().metadata()?.mode() & 0o7777, 0o600);
            commit_download(staged, path, publish)?;
        }
        let link = shared.join("existing.jar");
        symlink("installer.jar", &link)?;
        for path in [&link, &installer] {
            let err = commit_download(stage_in(shared)?, path, Publish::ServerJar).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(path)?, b"fixture");
            assert_eq!(fs::metadata(path)?.mode() & 0o7777, 0o600);
        }
        assert!(link.is_symlink());
    } else {
        assert_eq!(std::env::var("GSM_MC_TEST_ROLE").as_deref(), Ok("game"));
        assert_eq!(fs::read(&jar)?, b"fixture");
        assert_eq!(
            fs::File::options()
                .write(true)
                .open(jar)
                .unwrap_err()
                .kind(),
            PermissionDenied
        );
        for path in [installer, archive] {
            assert_eq!(fs::read(path).unwrap_err().kind(), PermissionDenied);
        }
    }
    Ok(())
}
