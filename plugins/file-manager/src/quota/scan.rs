use super::*;
use gsm_file_access::EntryKind;
use std::time::{Duration, Instant};

// 每片归还宿主任务槽；片间保留的是目录游标和未发布索引，不运行后台扫描。
const PAGES: usize = 16;
const BUDGET: Duration = Duration::from_millis(120);

impl Quota {
    pub(super) fn scan(
        &self,
        access: &Access,
        req: &Request,
        ctx: &TaskContext,
    ) -> Result<Object, CallError> {
        let bound = instance::open(access, &req.target.scope).map_err(fs_error)?;
        let start = Instant::now();
        for _ in 0..PAGES {
            let mut index = self.lock().map_err(failure)?;
            let key = req.target.key();
            let policy = Policy::read(&index.db, &key)
                .map_err(failure)?
                .filter(|p| p.scope == req.target.scope && p.rev == req.rev)
                .ok_or_else(|| CallError::invalid("磁盘策略或工作目录已变化，未继续旧扫描"))?;
            if !index.settings().map_err(failure)?.0 {
                return Err(unavailable("磁盘统计已关闭，未继续扫描"));
            }
            let more = match index.page(&bound, &policy, ctx) {
                Ok(more) => more,
                Err(error) => {
                    index.discard(&policy).map_err(failure)?;
                    if ctx.is_cancellation_requested() {
                        return Err(ctx.complete_cancelled());
                    }
                    return Err(failure(error));
                }
            };
            if !more || start.elapsed() >= BUDGET {
                return index.status(&req.target).map_err(failure);
            }
            drop(index);
            std::thread::yield_now();
        }
        self.lock()
            .map_err(failure)?
            .status(&req.target)
            .map_err(failure)
    }
}

impl Index {
    pub(super) fn discard(&mut self, p: &Policy) -> Result<()> {
        let tx = self.db.transaction()?;
        if let Some(scan) = &p.scan {
            tx.execute("INSERT OR IGNORE INTO retired VALUES(?)", [scan])?;
        }
        tx.execute(
            "UPDATE policies SET scan=NULL,subtotal=0,dirty=1 WHERE id=?",
            [&p.id],
        )?;
        tx.commit()?;
        self.cursors.remove(&p.id);
        Ok(())
    }
    fn page(&mut self, bound: &Access, p: &Policy, ctx: &TaskContext) -> Result<bool> {
        ensure!(!ctx.is_cancellation_requested(), "磁盘扫描已取消");
        let scan = p.scan.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
        let dir = if p.scan.is_some() {
            self.db.query_row(
                "SELECT path FROM dirs WHERE bucket=? ORDER BY path LIMIT 1",
                [&scan],
                |r| r.get::<_, String>(0),
            )?
        } else {
            String::new()
        };
        let cursor = self.cursors.entry(p.id.clone()).or_default();
        // 只在单页内与发布互斥。文件系统访问不在事务中，整树从不持锁。
        let page = match bound.metadata_page(&dir, &p.scope.generation, cursor) {
            Ok(page) => page,
            Err(e) if !dir.is_empty() && e.kind() == std::io::ErrorKind::NotFound => {
                gsm_file_access::MetadataPage {
                    entries: Vec::new(),
                    next: None,
                }
            }
            Err(e) => return Err(e).context("授权目录元数据读取失败"),
        };
        let tx = self.db.transaction()?;
        if p.scan.is_none() {
            tx.execute("INSERT INTO dirs VALUES(?,'')", [&scan])?;
            tx.execute(
                "UPDATE policies SET scan=?1,subtotal=0 WHERE id=?2",
                params![scan, p.id],
            )?;
        }
        let mut total: i64 = 0;
        for (name, kind, size) in page.entries {
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            instance::relative_path(&path, false)?;
            match kind {
                EntryKind::Directory => {
                    tx.execute(
                        "INSERT OR IGNORE INTO dirs VALUES(?,?)",
                        params![scan, path],
                    )?;
                }
                EntryKind::File => {
                    let size = i64::try_from(size)?;
                    // 片间发布的路径已按最新大小写进暂存索引；不能再次相加。
                    if tx
                        .prepare_cached("INSERT OR IGNORE INTO files VALUES(?,?,?)")?
                        .execute(params![scan, path, size])?
                        != 0
                        && !temporary(&path)
                    {
                        total = total.checked_add(size).context("磁盘用量超过可统计范围")?;
                    }
                }
                EntryKind::Other => (),
            }
        }
        if page.next.is_none() {
            tx.execute(
                "DELETE FROM dirs WHERE bucket=? AND path=?",
                params![scan, dir],
            )?;
            self.cursors.remove(&p.id);
        }
        let more: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM dirs WHERE bucket=?)",
            [&scan],
            |r| r.get(0),
        )?;
        let sum: i64 = tx.query_row(
            "SELECT subtotal+?1 FROM policies WHERE id=?2",
            params![total, p.id],
            |r| r.get(0),
        )?;
        if more {
            tx.execute(
                "UPDATE policies SET subtotal=?1 WHERE id=?2",
                params![sum, p.id],
            )?;
        } else {
            tx.execute("INSERT OR IGNORE INTO retired VALUES(?)", [&p.base])?;
            tx.execute("UPDATE policies SET used=?1,sampled=?2,dirty=0,pending=NULL,base=scan,scan=NULL,subtotal=0 WHERE id=?3",params![sum,chrono::Utc::now().to_rfc3339(),p.id])?;
        }
        // 切换快照只改指针，旧索引按页回收，避免最后一片集中删除数百万条。
        if let Some(old) = tx
            .query_row(
                "SELECT bucket FROM retired ORDER BY rowid LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            let n=tx.execute("DELETE FROM files WHERE rowid IN (SELECT rowid FROM files WHERE bucket=? LIMIT 512)",[&old])?;
            let d = tx.execute(
                "DELETE FROM dirs WHERE rowid IN (SELECT rowid FROM dirs WHERE bucket=? LIMIT 512)",
                [&old],
            )?;
            if n < 512 && d < 512 {
                tx.execute("DELETE FROM retired WHERE bucket=?", [old])?;
            }
        }
        ensure!(!ctx.is_cancellation_requested(), "磁盘扫描已取消");
        tx.commit()?;
        Ok(more)
    }
}
