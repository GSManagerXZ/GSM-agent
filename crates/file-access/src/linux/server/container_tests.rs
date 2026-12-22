use super::*;
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    process::Command,
    time::{Duration, Instant},
};
use uuid::Uuid;

// 只有隔离的子进程会切换根和身份，不接触机器上的 /data、登记文件或监听端点。
#[test]
fn container_executor() -> io::Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let name = "linux::server::container_tests::container_executor";
    if let Ok(role) = std::env::var("GSM_EXECUTOR_FIXTURE") {
        let node = std::env::var("GSM_TEST_NODE").unwrap();
        let generation = std::env::var("GSM_TEST_GENERATION").unwrap();
        rc(unsafe { libc::chroot(c".".as_ptr()) })?;
        rc(unsafe { libc::chdir(c"/".as_ptr()) })?;
        if role == "server" || role == "reject" {
            let data = fs::metadata("/data")?;
            let staging = format!(
                ".gsm-file-staging-{}",
                Uuid::parse_str(&generation).unwrap().simple()
            );
            let result = run([
                "--container-node",
                &node,
                "--root",
                "/data",
                "--root-dev",
                &data.dev().to_string(),
                "--root-ino",
                &data.ino().to_string(),
                "--generation",
                &generation,
                "--staging",
                &staging,
                "--run-uid",
                "30126",
                "--run-gid",
                "30123",
                "--peer-uid",
                "30124",
            ]
            .into_iter()
            .map(str::to_owned));
            if role == "reject" {
                let error = result.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert!(error.to_string().contains("staging directory"));
                return Ok(());
            }
            return result;
        }
        rc(unsafe { libc::setgroups(0, std::ptr::null()) })?;
        rc(unsafe { libc::setgid(30123) })?;
        if role == "game" {
            rc(unsafe { libc::setuid(30125) })?;
            assert_eq!(fs::read("/data/good/config")?, b"updated");
            fs::write("/data/good/config", b"saved")?;
            assert!(fs::read("/data/old/private").is_err());
            assert!(fs::write("/data/old/new", b"forbidden").is_err());
            return Ok(());
        }
        rc(unsafe { libc::setuid(30124) })?;
        let access = crate::Access::for_node(&node)?;
        assert_eq!(
            access.instance_capabilities()?,
            (generation.clone(), true, true)
        );
        assert!(access.mkdir("/bad", &Uuid::new_v4().to_string()).is_err());
        assert!(access.mkdir("/escape/sub", &generation).is_err());
        access.mkdir("/good", &generation)?;
        let write = |path, mode, body: &[u8]| {
            let mut writer = access.begin_write(path, &generation, mode)?;
            writer.write_all(body)?;
            writer.commit()
        };
        let created = write("/good/config", crate::WriteMode::CreateNew, b"new")?;
        assert_eq!(fs::metadata("/data/good/config")?.mode() & 0o7777, 0o660);
        write(
            "/good/config",
            crate::WriteMode::IfRevision(created.revision),
            b"updated",
        )?;
        assert!(fs::write("/data/old/new", b"forbidden").is_err());
        write("/old/private", crate::WriteMode::Replace, b"updated")?;
        write("/old/temporary", crate::WriteMode::CreateNew, b"new")?;
        access.delete("/old/temporary", &generation, false)?;
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let path = temp.path();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    for dir in [
        "data",
        "etc/gsm/file-manager",
        "run/gsm-file-manager",
        "private",
    ] {
        fs::create_dir_all(path.join(dir))?;
    }
    let data = path.join("data");
    std::os::unix::fs::chown(&data, None, Some(30123))?;
    fs::set_permissions(&data, fs::Permissions::from_mode(0o2770))?;
    let old = data.join("old");
    fs::create_dir(&old)?;
    fs::set_permissions(&old, fs::Permissions::from_mode(0o755))?;
    let private = old.join("private");
    fs::write(&private, b"original")?;
    fs::set_permissions(&private, fs::Permissions::from_mode(0o600))?;
    let original = fs::metadata(&private)?;
    std::os::unix::fs::symlink("/private", path.join("data/escape"))?;
    let node = Uuid::new_v4().simple().to_string();
    let generation = Uuid::new_v4().to_string();
    let socket = format!("run/gsm-file-manager/{node}.sock");
    let registration = serde_json::json!({"socket":format!("/{socket}"),"executorUid":0,"generation":generation,"root":"/data"});
    fs::write(
        path.join(format!("etc/gsm/file-manager/{node}.json")),
        registration.to_string(),
    )?;
    let launch = |role| {
        Command::new(std::env::current_exe()?)
            .current_dir(path)
            .env("GSM_EXECUTOR_FIXTURE", role)
            .env("GSM_TEST_NODE", &node)
            .env("GSM_TEST_GENERATION", &generation)
            .args(["--exact", name, "--nocapture"])
            .spawn()
    };
    let mut server = launch("server")?;
    let result = (|| -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.join(&socket).exists() {
            if server.try_wait()?.is_some() || Instant::now() > deadline {
                return Err(io::Error::other("执行器监听未就绪"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !launch("client")?.wait()?.success() {
            return Err(io::Error::other("文件执行器握手或边界检查失败"));
        }
        assert!(launch("game")?.wait()?.success());
        Ok(())
    })();
    if server.try_wait()?.is_none() {
        rc(unsafe { libc::kill(server.id() as i32, libc::SIGTERM) })?;
    }
    assert!(server.wait()?.success());
    result?;
    let config = fs::metadata(data.join("good/config"))?;
    assert_eq!(
        (config.uid(), config.gid(), config.mode() & 0o7777),
        (30126, 30123, 0o660)
    );
    assert_eq!(fs::read(data.join("good/config"))?, b"saved");
    let replaced = fs::metadata(&private)?;
    assert_eq!(
        (replaced.uid(), replaced.gid(), replaced.mode()),
        (original.uid(), original.gid(), original.mode())
    );
    assert_eq!(fs::read(private)?, b"updated");
    assert_eq!(fs::metadata(&old)?.mode() & 0o7777, 0o755);
    assert!(!old.join("temporary").exists());
    assert_eq!(fs::metadata(path.join("data/good"))?.uid(), 30126);
    assert!(!path.join("data/bad").exists() && !path.join("private/sub").exists());
    let staging = data.join(format!(
        ".gsm-file-staging-{}",
        Uuid::parse_str(&generation).unwrap().simple()
    ));
    let meta = fs::metadata(&staging)?;
    assert_eq!(
        (meta.uid(), meta.gid(), meta.mode() & 0o7777),
        (30126, 30123, 0o700)
    );
    fs::remove_file(path.join(socket))?;
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o2750))?;
    let mut reject = launch("reject")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while reject.try_wait()?.is_none() {
        if Instant::now() > deadline {
            reject.kill()?;
            reject.wait()?;
            return Err(io::Error::other("执行器未拒绝组可读的存量暂存目录"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(reject.wait()?.success());
    assert_eq!(fs::metadata(staging)?.mode() & 0o7777, 0o2750);
    assert_eq!(fs::metadata(data)?.mode() & 0o7777, 0o2770);
    Ok(())
}
