use super::*;
use std::{fs, sync::mpsc, thread, time::Duration};

fn fixture() -> Result<(tempfile::TempDir, PathBuf)> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?.join("data");
    platform::create_directory(&base)?;
    Ok((tmp, base))
}

fn put(path: &Path, bytes: &[u8]) -> Result<()> {
    platform::create_file(path)?.write_all(bytes)?;
    Ok(())
}

fn no_generate() -> Result<Vec<u8>> {
    panic!("不应生成替代密钥")
}

#[test]
fn signing_reuses_owner_and_prefers_matching_explicit_private_key() -> Result<()> {
    let (_tmp, base) = fixture()?;
    let owner_dir = base.join(OWNER_DIR);
    platform::create_directory(&owner_dir)?;
    let owner = generate()?;
    let owner_public = release_public_key_from_pkcs8(&owner)?;
    put(&owner_dir.join(OWNER_FILE), &owner)?;
    let selected = resolve(None, None, || Ok(base.clone()), no_generate)?;
    assert_eq!(selected.public, owner_public);
    assert!(!base.join(DEV_DIR).exists());
    assert_eq!(
        resolve(None, Some(owner_public), || Ok(base.clone()), no_generate)?.public,
        owner_public
    );
    let explicit = base.join("explicit.pk8");
    let custom = generate()?;
    let custom_public = release_public_key_from_pkcs8(&custom)?;
    put(&explicit, &custom)?;
    let unused_default = || panic!("显式私钥不查询默认位置");
    assert_eq!(
        resolve(Some(&explicit), None, unused_default, no_generate)?.public,
        custom_public
    );
    assert_eq!(
        resolve(
            Some(&explicit),
            Some(custom_public),
            unused_default,
            no_generate
        )?
        .public,
        custom_public
    );
    assert!(
        resolve(
            Some(&explicit),
            Some(owner_public),
            unused_default,
            no_generate
        )
        .is_err()
    );
    let missing = base.join("private-path-not-in-errors.pk8");
    let failure = resolve(
        Some(&missing),
        Some(owner_public),
        unused_default,
        no_generate,
    )
    .err()
    .context("显式私钥缺失不应通过")?;
    assert!(!format!("{failure:#}").contains("private-path-not-in-errors"));
    Ok(())
}

#[test]
fn signing_does_not_replace_missing_explicit_trust_or_damaged_local_keys() -> Result<()> {
    let (_tmp, base) = fixture()?;
    let trusted = release_public_key_from_pkcs8(&generate()?)?;
    assert!(resolve(None, Some(trusted), || Ok(base.clone()), no_generate).is_err());
    assert!(!base.join(DEV_DIR).exists());
    let path = base.join(OWNER_DIR);
    platform::create_directory(&path)?;
    let path = path.join(OWNER_FILE);
    let local = generate()?;
    put(&path, &local)?;
    assert!(resolve(None, Some(trusted), || Ok(base.clone()), no_generate).is_err());
    assert_eq!(fs::read(&path)?, local);
    fs::write(&path, b"not a key")?;
    assert!(resolve(None, None, || Ok(base.clone()), no_generate).is_err());
    assert_eq!(fs::read(&path)?, b"not a key");
    assert!(!base.join(DEV_DIR).exists());
    Ok(())
}

#[test]
fn signing_publishes_one_complete_private_key_despite_concurrent_first_builds() -> Result<()> {
    let (_tmp, base) = fixture()?;
    let public = thread::scope(|scope| -> Result<_> {
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (first_tx, first_rx) = mpsc::channel();
        let (second_tx, second_rx) = mpsc::channel();
        let builds = [first_rx, second_rx].map(|go| {
            let arrived = arrived_tx.clone();
            let base = &base;
            scope.spawn(move || {
                resolve(
                    None,
                    None,
                    || Ok(base.clone()),
                    || {
                        let key = generate()?;
                        arrived.send(())?;
                        go.recv_timeout(Duration::from_secs(10))?;
                        Ok(key)
                    },
                )
                .map(|selected| selected.public)
            })
        });
        for _ in 0..2 {
            // 两个调用都已经观察到密钥不存在、各自生成了不同候选，再放行实际发布。
            arrived_rx.recv_timeout(Duration::from_secs(10))?;
        }
        first_tx.send(())?;
        second_tx.send(())?;
        let [first, second] = builds;
        let first = first.join().unwrap()?;
        assert_eq!(first, second.join().unwrap()?);
        Ok(first)
    })?;
    let dev = base.join(DEV_DIR);
    assert_eq!(fs::read_dir(&dev)?.count(), 1);
    assert!(dev.join(DEV_FILE).is_file());
    assert_eq!(
        resolve(None, None, || Ok(base.clone()), no_generate)?.public,
        public
    );
    assert_eq!(
        resolve(None, Some(public), || Ok(base.clone()), no_generate)?.public,
        public
    );
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&dev)?.permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(dev.join(DEV_FILE))?.permissions().mode() & 0o777,
            0o600
        );
    }
    Ok(())
}

#[test]
fn signing_rejects_linked_private_key_without_falling_back() -> Result<()> {
    let (_tmp, base) = fixture()?;
    let owner = base.join(OWNER_DIR);
    platform::create_directory(&owner)?;
    let original = base.join("original");
    put(&original, &generate()?)?;
    fs::hard_link(&original, owner.join(OWNER_FILE))?;
    assert!(resolve(None, None, || Ok(base.clone()), no_generate).is_err());
    assert!(!base.join(DEV_DIR).exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn signing_rejects_insecure_key_mode_and_symlink() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (_tmp, base) = fixture()?;
    let owner = base.join(OWNER_DIR);
    platform::create_directory(&owner)?;
    let key = owner.join(OWNER_FILE);
    put(&key, &generate()?)?;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
    assert!(resolve(None, None, || Ok(base.clone()), no_generate).is_err());
    fs::rename(&key, base.join("original"))?;
    symlink(base.join("original"), &key)?;
    assert!(resolve(None, None, || Ok(base.clone()), no_generate).is_err());
    assert!(!base.join(DEV_DIR).exists());
    Ok(())
}
