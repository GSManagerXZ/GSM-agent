//! 运行插件只读文件插件的已提交策略；从未配置过限额的实例不依赖文件插件。
use anyhow::{Context, Result, ensure};
use gsm_file_access::{DirectoryBinding, host_directory_proof};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::Digest;
use std::path::Path;
use uuid::Uuid;

pub(crate) fn check<'a>(state: &Path, id: Uuid, dirs: impl Iterator<Item = &'a str>) -> Result<()> {
    let root = state.join("file-manager").join("storage-quota");
    let key = format!("{}:{id}", crate::PLUGIN_ID);
    let marker = root.join(hex::encode(sha2::Sha256::digest(key.as_bytes())));
    let required = marker.try_exists()?;
    if !required && !root.join("index.sqlite").try_exists()? {
        return Ok(());
    }
    let db =
        Connection::open_with_flags(root.join("index.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("无法打开已配置实例的磁盘配额索引")?;
    let policy: Option<(bool, Option<i64>, Option<i64>, bool, String)> = db
        .query_row(
            "SELECT enabled,quota,used,dirty,scope FROM policies,settings WHERE id=?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .context("无法确认磁盘配额策略，请核对文件管理插件")?;
    let Some((enabled, quota, used, dirty, scope)) = policy else {
        ensure!(!required, "已配置的磁盘策略缺失，请核对文件插件状态");
        return Ok(());
    };
    if !enabled || quota.is_none() {
        return Ok(());
    }
    ensure!(
        !dirty && used.is_some_and(|n| n >= 0),
        "磁盘用量尚未核实，请等待统计完成"
    );
    ensure!(used <= quota, "实例磁盘用量超限，请清理文件或调整限额");
    let scope: DirectoryBinding = serde_json::from_str(&scope)?;
    ensure!(
        dirs.map(Path::new)
            .any(|dir| host_directory_proof(dir).is_ok_and(|p| p == scope.proof)),
        "启动目录与已统计的目录对象不符或不可访问，请重新核对工作目录"
    );
    Ok(())
}

#[cfg(test)]
pub(crate) fn fixture(state: &Path, id: Uuid) -> Connection {
    let root = state.join("file-manager/storage-quota");
    std::fs::create_dir_all(&root).unwrap();
    let key = format!("{}:{id}", crate::PLUGIN_ID);
    std::fs::write(
        root.join(hex::encode(sha2::Sha256::digest(key.as_bytes()))),
        [],
    )
    .unwrap();
    let db = Connection::open(root.join("index.sqlite")).unwrap();
    db.execute_batch(include_str!("file-manager/src/quota/index.sql"))
        .unwrap();
    db.execute("UPDATE settings SET enabled=1", []).unwrap();
    db.execute(
        "INSERT INTO policies(id,scope,rev,quota,base,used) VALUES(?1,'{}',1,1,'base',2)",
        [key],
    )
    .unwrap();
    db
}

#[cfg(test)]
#[test]
fn quota_gate_rechecks_directory_and_never_treats_lost_state_as_unlimited() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let state = temp.path();
    let id = Uuid::new_v4();
    let game = state.join("game");
    std::fs::create_dir(&game)?;
    let path = game.to_str().unwrap();
    let allowed = || check(state, id, std::iter::once(path)).is_ok();
    assert!(allowed());
    let db = fixture(state, id);
    assert!(!allowed());
    assert!(check(state, Uuid::new_v4(), std::iter::empty()).is_ok());
    db.execute("UPDATE policies SET quota=NULL", [])?;
    assert!(allowed());
    db.execute("UPDATE policies SET quota=1,used=NULL", [])?;
    assert!(!allowed());
    db.execute("UPDATE settings SET enabled=0", [])?;
    assert!(allowed());
    db.execute("UPDATE settings SET enabled=1", [])?;
    let binding = DirectoryBinding {
        file_path: path.into(),
        host_path: path.into(),
        generation: "g".into(),
        proof: host_directory_proof(&game)?,
        can_remove: true,
    };
    db.execute(
        "UPDATE policies SET scope=?1,used=1",
        [serde_json::to_string(&binding)?],
    )?;
    assert!(allowed());
    std::fs::rename(&game, state.join("previous"))?;
    std::fs::create_dir(&game)?;
    assert!(!allowed());
    drop(db);
    std::fs::rename(
        state.join("file-manager/storage-quota/index.sqlite"),
        state.join("lost"),
    )?;
    assert!(!allowed());
    Ok(())
}
