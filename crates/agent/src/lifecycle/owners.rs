use crate::store::{Package, Snapshot, Store};
use anyhow::{Context, Result, ensure};
use std::{fs, io, path::PathBuf, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const OWNER_DIR: &str = "plugin-owners";
const MARKER: &[u8] = b"gsm-owner-v1\n";
const LIMIT: Duration = Duration::from_secs(10);

fn directory(store: &Store) -> Result<Option<PathBuf>> {
    let directory = store.state_directory().join(OWNER_DIR);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && !redirected(&metadata),
                "插件所有者目录不是普通目录"
            );
            Ok(Some(directory))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn marker(store: &Store, plugin_id: &str) -> Result<Option<PathBuf>> {
    ensure!(
        crate::store::valid_identifier(plugin_id),
        "插件所有者标识无效"
    );
    let Some(directory) = directory(store)? else {
        return Ok(None);
    };
    let path = directory.join(plugin_id);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file()
                    && !redirected(&metadata)
                    && metadata.len() == MARKER.len() as u64,
                "插件 {plugin_id} 的所有者标记无效"
            );
            ensure!(
                fs::read(&path)? == MARKER,
                "插件 {plugin_id} 的所有者协议不兼容"
            );
            Ok(Some(path))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn redirected(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn redirected(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

pub async fn check(store: &Store, snapshot: &Snapshot) -> Result<()> {
    for item in snapshot.plugins.values() {
        control(store, &item.active, "check").await?;
    }
    // 没有载荷就无法证明孤立所有者可删除，例如用户已降级框架或手工丢失记录。
    if let Some(dir) = directory(store)? {
        for entry in fs::read_dir(dir)? {
            let id = entry?.file_name();
            ensure!(
                id.to_str()
                    .is_some_and(|id| snapshot.plugins.contains_key(id)),
                "存在没有活动插件记录的独立所有者；请先恢复兼容插件"
            );
        }
    }
    Ok(())
}

pub async fn stop(store: &Store, snapshot: &Snapshot, ids: &[String], check: bool) -> Result<()> {
    let ids: std::collections::BTreeSet<_> = ids.iter().map(String::as_str).collect();
    for &id in &ids {
        if let Some(item) = snapshot.plugins.get(id) {
            control(store, &item.active, "check")
                .await
                .with_context(|| format!("无法确认 {id} 的独立进程可以停止"))?;
        } else {
            ensure!(
                marker(store, id)?.is_none(),
                "插件 {id} 缺少可核验载荷，不能停止独立进程"
            );
        }
    }
    if !check {
        for id in ids {
            retire(store, snapshot, id)
                .await
                .with_context(|| format!("未确认 {id} 的独立进程已经退出"))?;
        }
    }
    Ok(())
}

pub async fn retire(store: &Store, snapshot: &Snapshot, id: &str) -> Result<()> {
    if let Some(item) = snapshot.plugins.get(id) {
        control(store, &item.active, "retire").await?;
    } else {
        ensure!(
            marker(store, id)?.is_none(),
            "插件 {id} 缺少可核验载荷，不能清理独立所有者"
        );
    }
    Ok(())
}

pub fn forget(store: &Store, id: &str) -> Result<()> {
    if let Some(path) = marker(store, id)? {
        fs::remove_file(&path)?;
        match fs::remove_dir(path.parent().expect("owned marker parent")) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn control(store: &Store, active: &Package, operation: &str) -> Result<()> {
    let id = &active.manifest.plugin_id;
    if marker(store, id)?.is_none() {
        return Ok(());
    }
    let binary = store
        .verify(active)
        .context("没有可核验的插件载荷以检查独立所有者")?;
    let mut command = Command::new(binary);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    command
        .args(["owner", operation, "--state"])
        .arg(store.state_directory())
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in ["SystemRoot", "WINDIR", "TMP", "TEMP", "TMPDIR", "PATH"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = command.spawn().context("无法启动独立所有者检查")?;
    let mut stderr = child.stderr.take().context("缺少独立所有者回执管道")?;
    let mut detail = Vec::new();
    let result = timeout(LIMIT, async {
        let read = async {
            (&mut stderr).take(8192).read_to_end(&mut detail).await?;
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
            Ok::<_, io::Error>(())
        };
        let (_, status) = tokio::try_join!(read, child.wait())?;
        Ok::<_, io::Error>(status)
    })
    .await
    .with_context(|| format!("插件 {id} 未在时限内确认独立所有者可清理，未卸载"))??;
    ensure!(
        result.success(),
        "插件 {id} 的独立所有者尚不可卸载：{}",
        String::from_utf8_lossy(&detail).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_marker_is_legacy_but_orphan_or_corrupt_marker_fails_closed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let empty = Snapshot::default();
        check(&store, &empty).await?;
        retire(&store, &empty, "demo.echo").await?;

        let owners = dir.path().join(OWNER_DIR);
        fs::create_dir(&owners)?;
        fs::write(owners.join("terminal.pty"), MARKER)?;
        assert!(check(&store, &empty).await.is_err());
        assert!(retire(&store, &empty, "terminal.pty").await.is_err());
        assert!(marker(&store, "terminal.pty")?.is_some());
        assert!(marker(&store, "../terminal.pty").is_err());

        fs::write(owners.join("terminal.pty"), "invalid")?;
        assert!(marker(&store, "terminal.pty").is_err());
        assert!(owners.join("terminal.pty").is_file());
        Ok(())
    }
}
