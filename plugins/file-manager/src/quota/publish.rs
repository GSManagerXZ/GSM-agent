use super::*;
use gsm_file_access::{Change, EntryKind, Publication};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

fn accounting(error: anyhow::Error) -> io::Error {
    io::Error::other(format!(
        "无法核对磁盘配额：{error:#}，请检查文件管理插件后重试"
    ))
}
fn allowed(policies: &[Policy]) -> io::Result<()> {
    if let Some(p) = policies.iter().find(|p| p.locked()) {
        return Err(io::Error::new(
            io::ErrorKind::QuotaExceeded,
            if p.dirty || p.used.is_none() {
                "工作目录用量尚未确认，请等待统计完成后重试"
            } else {
                "工作目录用量已超出磁盘限额，请清理文件或提高限额后重试"
            },
        ));
    }
    Ok(())
}

impl Publication for Quota {
    fn check(&self, scope: &DirectoryBinding) -> io::Result<()> {
        let index = self.lock().map_err(accounting)?;
        allowed(&index.matching(scope).map_err(accounting)?)
    }
    fn publish(
        &self,
        scope: &DirectoryBinding,
        change: Change<'_>,
        apply: &mut dyn FnMut() -> io::Result<Option<u64>>,
    ) -> io::Result<()> {
        self.publish_inner(scope, change, apply, false)
    }
}

// 仅供一个已校验的存档任务。首个目录移动仍须核对锁，之后允许同一日志继续
// 切换剩余维度、发布保护包、移回或回收，不因中途刚超额而损坏事务。
pub(crate) struct SaveTransaction {
    quota: Arc<Quota>,
    finishing: AtomicBool,
}
impl SaveTransaction {
    pub(crate) fn new(quota: &Arc<Quota>, cleanup: bool) -> Arc<Self> {
        Arc::new(Self {
            quota: quota.clone(),
            finishing: AtomicBool::new(cleanup),
        })
    }
}
impl Publication for SaveTransaction {
    fn check(&self, scope: &DirectoryBinding) -> io::Result<()> {
        self.quota.check(scope)
    }
    fn publish(
        &self,
        scope: &DirectoryBinding,
        change: Change<'_>,
        apply: &mut dyn FnMut() -> io::Result<Option<u64>>,
    ) -> io::Result<()> {
        let moving = matches!(change, Change::Move(..));
        let cleanup = self.finishing.load(Ordering::Acquire)
            && (moving || matches!(change, Change::CreateDirectory(_)));
        self.quota.publish_inner(scope, change, apply, cleanup)?;
        if moving {
            self.finishing.store(true, Ordering::Release);
        }
        Ok(())
    }
}

impl Quota {
    fn publish_inner(
        &self,
        scope: &DirectoryBinding,
        change: Change<'_>,
        apply: &mut dyn FnMut() -> io::Result<Option<u64>>,
        cleanup: bool,
    ) -> io::Result<()> {
        let mut index = self.lock().map_err(accounting)?;
        let mut policies = index.matching(scope).map_err(accounting)?;
        if !cleanup && !matches!(change, Change::Delete(_)) {
            allowed(&policies)?;
        }
        // 同名目录被换掉仍允许删除，但删除新对象不能抵扣旧样本。
        policies.retain(|p| p.scope.proof == scope.proof && p.scope.generation == scope.generation);
        if policies.is_empty() || matches!(change, Change::CreateDirectory(_)) {
            return apply().map(drop);
        }
        // 先持久落下不确定标记，避免发布后进程崩溃仍按旧数放行。外部 I/O 不占数据库事务。
        let pending = match change {
            Change::Write(path) | Change::Delete(path) => Some(path),
            _ => None,
        };
        index.mark(&policies, pending).map_err(accounting)?;
        let result = apply();
        let update = match &result {
            Ok(bytes) => index.finish(&policies, Some((&change, *bytes))),
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => Ok(()),
            Err(_) => index.finish(&policies, None),
        };
        if result
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionAborted)
            || update.is_err()
        {
            for p in &policies {
                if p.scan.is_some()
                    && let Err(e) = index.discard(p)
                {
                    eprintln!("无法撤销待核对的扫描：{e:#}");
                }
            }
        }
        if let Err(error) = update {
            // 发布已完成，不能诱导用户重传；事务回滚留下 dirty，由定向核对或下一轮校核解除。
            eprintln!("磁盘用量增量未确认，已保留待核对标记：{error:#}");
        }
        result.map(drop)
    }
}

impl Index {
    fn matching(&self, scope: &DirectoryBinding) -> Result<Vec<Policy>> {
        if !self.settings()?.0 {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .db
            .prepare_cached("SELECT id FROM policies WHERE json_extract(scope,'$.hostPath')=?")?;
        let mut out = vec![];
        for id in stmt.query_map([&scope.host_path], |r| r.get::<_, String>(0))? {
            let mut p = Policy::read(&self.db, &id?)?.context("原磁盘策略已丢失")?;
            if p.scope.proof != scope.proof || p.scope.generation != scope.generation {
                p.dirty = true;
            }
            out.push(p);
        }
        Ok(out)
    }

    fn mark(&mut self, policies: &[Policy], path: Option<&str>) -> Result<()> {
        let tx = self.db.transaction()?;
        for p in policies {
            tx.execute(
                "UPDATE policies SET dirty=1,pending=?1 WHERE id=?2",
                params![path.filter(|_| !p.dirty && p.used.is_some()), p.id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn reconcile(&mut self, bound: &Access, p: &Policy) -> Result<()> {
        let Some(path) = &p.pending else {
            return Ok(());
        };
        let size = match bound.stat(path, &p.scope.generation) {
            Ok(item) if item.kind == EntryKind::File => Some(item.size),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            _ => return Ok(()), // 目录、链接或证据不足，必须等待重新校核。
        };
        let tx = self.db.transaction()?;
        patch(&tx, p, &Change::Write(path), size)?;
        tx.execute(
            "UPDATE policies SET dirty=0,pending=NULL WHERE id=?",
            [&p.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn finish(
        &mut self,
        policies: &[Policy],
        update: Option<(&Change<'_>, Option<u64>)>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        for p in policies {
            if let Some((change, size)) = update {
                patch(&tx, p, change, size)?;
            }
            if let Some((Change::Move(_, _), None)) = update
                && let Some(scan) = &p.scan
            {
                // 整树移动会改变未走完的目录队列和枚举顺序，重新开始未发布的这一份。
                let next = Uuid::new_v4().to_string();
                tx.execute("INSERT OR IGNORE INTO retired VALUES(?)", [scan])?;
                tx.execute(
                    "UPDATE policies SET scan=?1,subtotal=0 WHERE id=?2",
                    params![next, p.id],
                )?;
                tx.execute("INSERT INTO dirs VALUES(?,'')", [next])?;
                self.cursors.remove(&p.id);
            }
            tx.execute(
                "UPDATE policies SET dirty=?1,pending=?2 WHERE id=?3",
                params![p.dirty, p.pending, p.id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn patch(db: &Connection, p: &Policy, change: &Change<'_>, size: Option<u64>) -> Result<()> {
    for (bucket, staging) in p
        .used
        .map(|_| (&p.base, false))
        .into_iter()
        .chain(p.scan.as_ref().map(|b| (b, true)))
    {
        let mut delta = 0i64;
        let mut set = |path: &str, size: Option<u64>| -> Result<()> {
            let size = size.map(i64::try_from).transpose()?;
            let old: i64 = db
                .prepare_cached("SELECT size FROM files WHERE bucket=? AND path=?")?
                .query_row(params![bucket, path], |r| r.get(0))
                .optional()?
                .unwrap_or_default();
            if let Some(value) = size {
                db.prepare_cached("INSERT OR REPLACE INTO files VALUES(?,?,?)")?
                    .execute(params![bucket, path, value])?;
            } else {
                db.execute(
                    "DELETE FROM files WHERE bucket=? AND path=?",
                    params![bucket, path],
                )?;
            }
            if !temporary(path) {
                delta = delta
                    .checked_add(size.unwrap_or_default() - old)
                    .context("磁盘增量超过可统计范围")?;
            }
            Ok(())
        };
        match *change {
            Change::Write(path) => set(path, size)?,
            Change::Delete(path) => set(path, None)?,
            Change::Move(from, to) if size.is_some() => {
                set(from, None)?;
                set(to, size)?;
            }
            Change::Move(from, to) if !staging => {
                set(to, None)?;
                if temporary(from) != temporary(to) {
                    let bytes:i64=db.query_row("SELECT coalesce(sum(size),0) FROM files WHERE bucket=?1 AND path>=?2||'/' AND path<?2||'0'",params![bucket,from],|r|r.get(0))?;
                    delta = delta
                        .checked_add(if temporary(from) { bytes } else { -bytes })
                        .context("目录发布增量超过可统计范围")?;
                }
                db.execute("UPDATE files SET path=?1||substr(path,length(?2)+1) WHERE bucket=?3 AND (path=?2 OR (path>=?2||'/' AND path<?2||'0'))",params![to,from,bucket])?;
            }
            Change::Move(_, _) => continue,
            Change::Tree {
                target,
                child,
                files,
            } => {
                for (path, len) in files {
                    if child.is_some_and(|top| path.split('/').next() != Some(top)) {
                        continue;
                    }
                    let path = if target.is_empty() {
                        path.clone()
                    } else {
                        format!("{target}/{path}")
                    };
                    set(&path, Some(*len))?;
                }
            }
            Change::CreateDirectory(_) => (),
        }
        let sql = if staging {
            "UPDATE policies SET subtotal=subtotal+?1 WHERE id=?2 AND typeof(subtotal+?1)='integer' AND subtotal+?1>=0"
        } else {
            "UPDATE policies SET used=used+?1 WHERE id=?2 AND typeof(used+?1)='integer' AND used+?1>=0"
        };
        ensure!(
            db.execute(sql, params![delta, p.id])? == 1,
            "磁盘用量超出可统计范围"
        );
    }
    Ok(())
}
