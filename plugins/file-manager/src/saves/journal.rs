//! The private journal is the sole commit authority. A rename intent includes
//! both names and the original directory proof, so losing its reply is safe.
use super::archive::World;
use super::*;
use std::fs;

#[derive(Serialize, Deserialize, Clone)]
struct Move {
    from: String,
    to: String,
    proof: DirectoryProof,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Journal {
    op_id: Uuid,
    request_id: Uuid,
    kind: String,
    scope: DirectoryBinding,
    library_id: Uuid,
    edition: String,
    digest: String,
    phase: String,
    committed: bool,
    restored: bool,
    guard_save_id: Option<Uuid>,
    txn: Option<DirectoryProof>,
    scratch: Vec<(String, DirectoryProof)>,
    input: Option<Entry>,
    trash: Option<DirectoryProof>,
    old: Vec<Move>,
    new: Vec<Move>,
    publish: Option<Move>,
    retire: Option<Move>,
    receipt: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    backup_files: Vec<Entry>,
}
impl Request {
    fn txn(&self, id: Uuid) -> String {
        format!("{}/txn/{id}", self.root())
    }
    fn trash(&self, id: Uuid) -> String {
        format!("{}/trash/{id}", self.root())
    }
    fn item(&self, id: Uuid) -> String {
        format!("{}/items/{id}", self.root())
    }
    fn reserved(&self, id: Uuid) -> Vec<String> {
        let mut paths = vec![self.txn(id), self.trash(id)];
        if self.instance_id.is_none() {
            paths.push(export(id));
        }
        paths
    }
}
fn export(id: Uuid) -> String {
    format!("{ROOT}/exports/{id}")
}
impl Journal {
    fn terminal(&self) -> bool {
        matches!(self.phase.as_str(), "complete" | "rolledBack")
    }
    fn result(&self) -> Value {
        let mut out = self.receipt.clone();
        out["committed"] = json!(self.committed);
        out["phase"] = json!(if self.phase == "complete" {
            "committed"
        } else {
            &self.phase
        });
        out["cleanupPending"] = json!(self.committed && !self.terminal());
        out
    }
    fn record(&mut self, fs: &Fs, phase: &str) -> Result<()> {
        #[cfg(test)]
        {
            if phase == "complete" {
                super::tests::fail("complete")?;
            }
            super::tests::cancel_on_phase(phase)?;
        }
        let mut disk = self.clone();
        disk.phase = phase.into();
        fs.store(&disk)?;
        self.phase = disk.phase;
        Ok(())
    }
    /// Create an empty scratch directory and record its proof before the
    /// directory becomes visible, so a crash can never leave an unclaimed or
    /// misclaimed object inside the transaction.
    fn create(&mut self, fs: &Fs, path: &str) -> Result<DirectoryProof> {
        let stage = fs.access.begin_directory(path, fs.generation())?;
        let proof = stage.proof()?;
        self.claim(fs, path, &proof)?;
        stage
            .commit()
            .context("暂存目录发布失败，请检查目标属主与文件执行器版本")?;
        #[cfg(test)]
        super::tests::interrupt_after_scratch();
        Ok(proof)
    }
    fn claim(&mut self, fs: &Fs, path: &str, proof: &DirectoryProof) -> Result<()> {
        self.scratch.push((path.into(), proof.clone()));
        self.record(fs, "preparing")
    }
    fn step(
        &mut self,
        fs: &Fs,
        phase: &str,
        from: String,
        to: String,
        proof: DirectoryProof,
    ) -> Result<()> {
        ensure!(fs.entry(&to)?.is_none(), "发布目标已被占用：{to}");
        let m = Move { proof, from, to };
        let pos = match phase {
            "parking" => {
                self.old.push(m);
                self.old.len() - 1
            }
            "installing" => {
                self.new.push(m);
                self.new.len() - 1
            }
            _ => {
                self.publish = Some(m);
                0
            }
        };
        self.record(fs, phase)?;
        fs.forward(match phase {
            "parking" => &self.old[pos],
            "installing" => &self.new[pos],
            _ => self.publish.as_ref().unwrap(),
        })
    }
    fn rollback(&mut self, fs: &Fs) -> Result<()> {
        ensure!(!self.committed, "已提交，禁止回滚");
        if self.phase == "rolledBack" {
            return Ok(());
        }
        if !self.restored {
            let result = (|| -> Result<()> {
                self.record(fs, "rollingBack")?;
                for m in self
                    .publish
                    .iter()
                    .chain(self.new.iter().rev())
                    .chain(self.old.iter().rev())
                {
                    // During replay an old role may already occupy the new target.
                    if fs.matches(&m.from, &m.proof)? {
                        if fs.entry(&m.to)?.is_some() {
                            let old = self
                                .old
                                .iter()
                                .find(|old| old.from == m.to)
                                .context("回滚目标两端同时存在")?;
                            ensure!(fs.matches(&m.to, &old.proof)?, "目标存在未知目录，保留现场");
                        }
                    } else {
                        ensure!(
                            fs.entry(&m.from)?.is_none() && fs.matches(&m.to, &m.proof)?,
                            "回滚目录缺失或身份不明，保留现场"
                        );
                        fs.access
                            .move_directory(&m.to, &m.from, fs.generation(), &m.proof)?;
                    }
                }
                for m in &self.old {
                    ensure!(fs.matches(&m.from, &m.proof)?, "旧世界还原失败");
                }
                Ok(())
            })();
            if let Err(e) = result {
                self.record(fs, "needsReview")?;
                return Err(e);
            }
            self.restored = true;
            self.record(fs, "restored")?;
        }
        if let Err(e) = self.cleanup_dirs(fs) {
            self.record(fs, "needsReview")?;
            return Err(e);
        }
        self.record(fs, "rolledBack")
    }
    fn cleanup_dirs(&self, fs: &Fs) -> Result<()> {
        #[cfg(test)]
        super::tests::fail("rollbackCleanup")?;
        let base = fs.req.txn(self.op_id);
        if let Some(proof) = &self.txn
            && fs.entry(&base)?.is_some()
        {
            ensure!(fs.matches(&base, proof)?, "事务目录已被替换");
            // Remove role trees separately so the transaction wrappers do not
            // count against the archive's maximum depth or number of entries.
            for m in &self.old {
                if fs.entry(&m.to)?.is_some() {
                    ensure!(self.committed, "未提交，不清理旧世界");
                    fs.remove(&m.to, &m.proof)?;
                }
            }
            // Never recursively remove the transaction wrapper. Unknown or
            // replaced objects (including user-created old/) must survive.
            for (path, expected) in self.scratch.iter().rev() {
                if fs.entry(path)?.is_none() {
                    continue;
                }
                ensure!(fs.matches(path, expected)?, "暂存对象已被替换：{path}");
                if fs.req.instance_id.is_some() {
                    self.remove_backup(fs, path, expected)?;
                } else if path == &format!("{base}/old") || path == &format!("{base}/new") {
                    fs.access
                        .delete_if(path, fs.generation(), true, &expected.identity)?;
                } else {
                    fs.remove(path, expected)?;
                }
            }
            if let Some(input) = &self.input {
                let path = format!("{base}/in.zip");
                if let Some(current) = fs.entry(&path)? {
                    ensure!(current.revision == input.revision, "上传文件已被替换");
                    fs.access
                        .delete_if(&path, fs.generation(), false, &input.identity)?;
                }
            }
            fs.access
                .delete_if(&base, fs.generation(), true, &proof.identity)?;
        }
        if let Some(proof) = &self.trash {
            let path = fs.req.trash(self.op_id);
            if fs.entry(&path)?.is_some() {
                ensure!(fs.matches(&path, proof)?, "回收目录已被替换");
                if let Some(m) = &self.retire
                    && fs.entry(&m.to)?.is_some()
                {
                    ensure!(self.committed, "未提交不能清理保护包");
                    fs.remove(&m.to, &m.proof)?;
                }
                if let Some(m) = &self.publish
                    && self.kind == "delete"
                    && self.committed
                    && fs.entry(&m.to)?.is_some()
                {
                    if fs.req.instance_id.is_some() {
                        self.remove_backup(fs, &m.to, &m.proof)?;
                    } else {
                        fs.remove(&m.to, &m.proof)?;
                    }
                }
                fs.access
                    .delete_if(&path, fs.generation(), true, &proof.identity)?;
            }
        }
        Ok(())
    }
    // 不能递归删除受管条目：即使目录未替换，内部也可能混入其他文件。
    fn remove_backup(&self, fs: &Fs, path: &str, proof: &DirectoryProof) -> Result<()> {
        ensure!(fs.matches(path, proof)?, "备份目录已替换，保留现场");
        let remaining = fs.access.list(path, fs.generation(), None, 3)?;
        ensure!(
            remaining.iter().all(|e| self.backup_files.contains(e)),
            "备份内容已替换或混入未知条目，保留现场"
        );
        for e in remaining {
            fs.access.delete_if(
                &format!("{path}/{}", e.name),
                fs.generation(),
                false,
                &e.identity,
            )?;
        }
        fs.access
            .delete_if(path, fs.generation(), true, &proof.identity)?;
        Ok(())
    }
    fn finish(&mut self, fs: &Fs) -> Result<()> {
        ensure!(self.committed, "尚未提交，禁止补清理");
        if self.terminal() {
            return Ok(());
        }
        #[cfg(test)]
        super::tests::fail("cleanup")?;
        for m in &self.new {
            ensure!(
                fs.matches(&m.to, &m.proof)?,
                "已安装世界身份变化，保留旧世界"
            )
        }
        if let Some(m) = &self.publish
            && self.kind != "delete"
        {
            ensure!(fs.matches(&m.to, &m.proof)?, "已发布存档身份变化，保留现场")
        }
        if self.kind == "activate"
            && let Some(id) = self.guard_save_id
        {
            let sha = self
                .receipt
                .get("guardSave")
                .and_then(|v| v.get("sha256"))
                .and_then(Value::as_str)
                .context("私有日志缺少保护包摘要记录")?;
            let path = format!("{}/world.zip", fs.req.item(id));
            // 已提交后的复核不响应取消：存档已发布，取消不能把它变成待恢复。
            fs.zip_settled(&path, Some(sha))
                .with_context(|| format!("已发布保护包复核失败，保留旧世界与旧保护包：{path}"))?;
        }
        if let Some(m) = &self.retire {
            if fs.entry(&m.from)?.is_some() {
                ensure!(
                    fs.matches(
                        &fs.req.trash(self.op_id),
                        self.trash.as_ref().context("缺少回收目录证明")?
                    )?,
                    "保护包回收目录变化"
                );
                fs.forward(m)?;
            }
        }
        self.cleanup_dirs(fs)?;
        self.record(fs, "complete")
    }
}

impl Fs<'_> {
    fn backup_entries(&self, path: &str) -> Result<Vec<Entry>> {
        let entries = self.access.list(path, self.generation(), None, 3)?;
        ensure!(
            entries.len() == 2
                && entries[0].name == "backup.zip"
                && entries[1].name == "meta.json"
                && entries.iter().all(|e| e.kind == EntryKind::File),
            "备份目录缺少文件或混入其他对象，请核对原包"
        );
        Ok(entries)
    }
    fn published_backup(&self, id: Uuid, library: Uuid) -> Result<Journal> {
        let path = self.req.item(id);
        let meta: Value = serde_json::from_slice(&self.small(&format!("{path}/meta.json"))?)?;
        let op = serde_json::from_value(meta["opId"].clone())?;
        let j = self.load(op)?;
        let m = j.publish.as_ref().context("缺少原备份发布证明")?;
        ensure!(
            j.committed
                && j.kind == "pack"
                && j.library_id == library
                && j.receipt == meta
                && meta["instanceId"] == json!(self.req.instance_id)
                && meta["saveId"] == json!(id)
                && m.to == path
                && self.matches(&path, &m.proof)?
                && self.backup_entries(&path)? == j.backup_files,
            "备份目录、文件或元数据与原发布记录不符，请核对原包"
        );
        Ok(j)
    }
    pub(super) fn inspect_backup(&self, id: Uuid, library: Option<Uuid>) -> Result<Value> {
        let zip = self
            .entry(&format!("{}/backup.zip", self.req.item(id)))?
            .filter(|e| e.kind == EntryKind::File);
        let original = library
            .and_then(|lib| self.published_backup(id, lib).ok())
            .filter(|j| j.backup_files.first() == zip.as_ref());
        Ok(
            json!({"saveId":id,"zipExists":zip.is_some(),"sizeBytes":zip.as_ref().map_or(0, |e| e.size),
            "metaValid":original.is_some(),"revision":zip.map(|e|e.revision),"sha256":original.map(|j|j.receipt["sha256"].clone())}),
        )
    }
    fn matches(&self, path: &str, proof: &DirectoryProof) -> Result<bool> {
        Ok(self.directory(path)? && self.proof(path)? == *proof)
    }
    fn forward(&self, m: &Move) -> Result<()> {
        self.access
            .move_directory(&m.from, &m.to, self.generation(), &m.proof)?;
        ensure!(self.matches(&m.to, &m.proof)?, "移动后目录身份变化");
        Ok(())
    }
    fn remove(&self, path: &str, proof: &DirectoryProof) -> Result<()> {
        ensure!(self.matches(path, proof)?, "待清理目录身份已变化");
        ce(tree::remove(
            self.access,
            self.generation(),
            path,
            &proof.identity,
        ))?;
        Ok(())
    }
    fn active_dir(&self) -> PathBuf {
        self.state.join("active")
    }
    fn completed_dir(&self) -> PathBuf {
        self.state.join("completed")
    }
    fn log_file(&self, terminal: bool, id: Uuid) -> PathBuf {
        let dir = if terminal {
            self.completed_dir()
        } else {
            self.active_dir()
        };
        dir.join(format!("op-{id}.json"))
    }
    fn active_log(&self, id: Uuid) -> PathBuf {
        self.log_file(false, id)
    }
    fn completed_log(&self, id: Uuid) -> PathBuf {
        self.log_file(true, id)
    }
    fn store(&self, j: &Journal) -> Result<()> {
        let terminal = j.terminal();
        let dir = if terminal {
            self.completed_dir()
        } else {
            self.active_dir()
        };
        fs::create_dir_all(&dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(&mut temp, j)?;
        temp.as_file().sync_all()?;
        temp.persist(self.log_file(terminal, j.op_id))?;
        #[cfg(unix)]
        File::open(&dir)?.sync_all()?;
        if terminal {
            match fs::remove_file(self.active_log(j.op_id)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            #[cfg(unix)]
            File::open(&self.state)?.sync_all()?;
        }
        Ok(())
    }
    fn load(&self, id: Uuid) -> Result<Journal> {
        let completed = self.completed_log(id);
        let path = if completed.try_exists()? {
            completed
        } else {
            self.active_log(id)
        };
        let j: Journal = serde_json::from_reader(
            File::open(path)
                .context("缺少插件私有事务日志")?
                .take(1 << 20),
        )?;
        ensure!(
            j.op_id == id
                && j.scope == self.req.scope
                && j.edition == self.req.edition
                && self.req.library_id.is_none_or(|lib| lib == j.library_id),
            "目录绑定、库或版别已变化，禁止操作原事务"
        );
        Ok(j)
    }
    pub fn pending(&self) -> Result<Vec<Value>> {
        let mut out = vec![];
        let dir = self.active_dir();
        if !dir.try_exists()? {
            return Ok(out);
        }
        for e in fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|x| x.strip_prefix("op-")?.strip_suffix(".json"))
                .and_then(|x| Uuid::parse_str(x).ok())
            else {
                continue;
            };
            if self.completed_log(id).try_exists()? {
                continue;
            }
            let j: Journal = serde_json::from_reader(File::open(e.path())?.take(1 << 20))?;
            if !j.terminal() {
                let valid = j.scope == self.req.scope && j.edition == self.req.edition;
                out.push(json!({"opId":id,"kind":j.kind,"phase":j.phase,"committed":j.committed,"canRollback":valid&&!j.committed,"canFinishCleanup":valid&&j.committed}));
            }
        }
        Ok(out)
    }
    fn cleanup_staged(&self, id: Uuid) -> Result<Value> {
        ensure!(self.pending()?.is_empty(), "存在未完成或引用中的事务");
        if let Some(lib) = self.library()? {
            ensure!(
                lib.edition == self.req.edition
                    && self.req.library_id.is_none_or(|x| x == lib.library_id),
                "原库标识变化，禁止自动清理"
            );
        }
        let targets = [
            ("txn", self.req.txn(id), &["in.zip"][..]),
            ("exports", export(id), &["world.zip"][..]),
            ("trash", self.req.trash(id), &[][..]),
        ];
        let _reservation = references::reserve(
            &self.req.scope,
            targets.iter().map(|(_, path, _)| path.clone()).collect(),
        )?;
        let mut plan = vec![];
        for (_, path, allowed) in targets {
            match self.entry(&path)? {
                None => continue,
                Some(e) if e.kind == EntryKind::Directory => {}
                Some(_) => bail!("清理目标不是目录：{path}"),
            }
            let proof = self.proof(&path)?;
            let entries = self.access.list(&path, self.generation(), None, 3)?;
            ensure!(entries.len() <= 1, "暂存目录包含未知内容，未清理：{path}");
            if let Some(e) = entries.first() {
                ensure!(
                    e.kind == EntryKind::File && allowed.contains(&e.name.as_str()),
                    "暂存目录包含未知内容，未清理：{path}"
                );
            }
            plan.push((path, proof, entries.into_iter().next()));
        }
        let mut removed = 0;
        for (path, proof, entry) in plan {
            if let Some(e) = entry {
                self.access.delete_if(
                    &format!("{path}/{}", e.name),
                    self.generation(),
                    false,
                    &e.identity,
                )?;
            }
            ensure!(self.matches(&path, &proof)?, "暂存目录已被替换：{path}");
            ensure!(
                self.access
                    .list(&path, self.generation(), None, 1)?
                    .is_empty(),
                "暂存目录包含未知内容，未清理：{path}"
            );
            self.access
                .delete_if(&path, self.generation(), true, &proof.identity)?;
            removed += 1;
        }
        Ok(
            json!({"opId":id,"phase":"cleaned","committed":false,"cleanupPending":false,"removedDirs":removed}),
        )
    }
    fn recover(&self) -> Result<Value> {
        let r = self.req;
        let target = r.target_op_id.unwrap();
        let has_log =
            self.completed_log(target).try_exists()? || self.active_log(target).try_exists()?;
        if !has_log {
            if r.operation == "cleanup" && r.instance_id.is_none() {
                return self.cleanup_staged(target);
            }
            bail!("缺少插件私有事务日志");
        }
        let mut j = self.load(target)?;
        if r.operation == "cleanup" || r.action.as_deref() != Some("recheck") {
            ensure!(
                self.library()?
                    .is_some_and(|lib| lib.library_id == j.library_id && lib.edition == j.edition),
                "原库标识变化，禁止自动恢复"
            );
        }
        if r.operation == "cleanup"
            && j.kind == "normalize"
            && j.phase == "rolledBack"
            && j.txn.is_none()
        {
            // normalize failed before any transaction proof was recorded, so
            // cleanup_dirs would skip the uploaded archive entirely. Sweep it
            // with the same restricted rules as a missing journal: only in.zip
            // is removable and unknown content keeps the operation failing.
            return self.cleanup_staged(target);
        }
        let mut paths = r.reserved(j.op_id);
        for m in j.publish.iter().chain(&j.retire) {
            paths.extend([m.from.clone(), m.to.clone()]);
        }
        let _reservation = references::reserve(&r.scope, paths)?;
        if r.operation == "cleanup" {
            ensure!(
                j.terminal() && self.pending()?.is_empty(),
                "存在未完成或引用中的事务"
            );
            j.cleanup_dirs(self)?;
            if j.committed
                && let Some(m) = &j.publish
                && m.to == export(j.op_id)
                && self.entry(&m.to)?.is_some()
            {
                self.remove(&m.to, &m.proof)?;
            }
            return Ok(j.result());
        }
        match r.action.as_deref() {
            Some("rollback") => j.rollback(self)?,
            Some("finishCleanup") => {
                if let Err(e) = j.finish(self) {
                    ensure!(j.committed, "{e}");
                    let mut out = j.result();
                    out["cleanupPending"] = json!(true);
                    out["cleanupError"] = json!(format!("{e:#}"));
                    return Ok(out);
                }
            }
            Some("recheck") => {
                if !j.terminal() && !j.restored {
                    for m in j.old.iter().chain(&j.new).chain(j.publish.iter()) {
                        let a = self.matches(&m.from, &m.proof)?;
                        let b = self.matches(&m.to, &m.proof)?;
                        if a == b && !(j.committed && j.old.iter().any(|old| old.from == m.from)) {
                            let mut out = j.result();
                            out["phase"] = json!("needsReview");
                            return Ok(out);
                        }
                    }
                }
            }
            _ => bail!("不支持的恢复动作"),
        }
        Ok(j.result())
    }
    pub fn execute(&self) -> Result<Value> {
        let r = self.req;
        fs::create_dir_all(self.state)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.state.join("lock"))?;
        lock.try_lock().context("已有存档任务执行中")?;
        if matches!(r.operation.as_str(), "recover" | "cleanup") {
            // recover / cleanup 不新建写事务，保留原有入口取消判定。
            self.check()?;
            return self.recover();
        }
        let op = r.op_id.unwrap();
        let digest = hex::encode(Sha256::digest(serde_json::to_vec(r)?));
        if self.completed_log(op).try_exists()? || self.active_log(op).try_exists()? {
            let j = self.load(op)?;
            ensure!(
                j.digest == digest && j.committed,
                "操作号已使用，请核对原事务"
            );
            return Ok(j.result());
        }
        ensure!(self.pending()?.is_empty(), "存在未完成的存档操作，请先恢复");
        // 已持锁核验既有日志（completed / active）与未决冲突、且尚未创建新
        // 事务：此处才是写操作的首次取消检查。同 opId 重放已提交操作返回
        // 真实回执、待恢复操作返回冲突错误，两者绝不误报 Cancelled。
        self.check()?;
        let mut paths = r.reserved(op);
        if let Some(id) = r.export_op_id {
            paths.push(export(id));
        }
        paths.extend(
            [r.save_id, r.guard_save_id, r.replace_guard_save_id]
                .into_iter()
                .flatten()
                .map(|id| r.item(id)),
        );
        let _reservation = references::reserve(&r.scope, paths)
            .map_err(|e| anyhow::anyhow!("{e:#}（未创建未决日志）"))?;
        if r.operation == "activate" {
            let level = self.current()?;
            let targets = self.targets(&level)?;
            let exists = !targets.is_empty();
            ensure!(
                exists == r.guard_save_id.is_some(),
                "目标世界存在性与保护包编号不一致，请重新预览（未创建未决日志）"
            );
        }
        let library_id = self.ensure_library()?;
        let mut j = Journal {
            op_id: op,
            request_id: r.request_id.unwrap(),
            kind: r.operation.clone(),
            scope: r.scope.clone(),
            library_id,
            edition: r.edition.clone(),
            digest,
            phase: String::new(),
            committed: false,
            restored: false,
            guard_save_id: r.guard_save_id,
            txn: None,
            scratch: vec![],
            input: None,
            trash: None,
            old: vec![],
            new: vec![],
            publish: None,
            retire: None,
            receipt: if r.instance_id.is_some() {
                json!({"opId":op,"requestId":r.request_id,"instanceId":r.instance_id,"libraryId":library_id,"saveId":r.save_id,"sha256":r.expected_sha256})
            } else {
                json!({})
            },
            backup_files: vec![],
        };
        j.record(self, "preparing")?;
        let result = self.prepare(&mut j).and_then(|_| {
            self.check()?;
            ensure!(
                self.library()?
                    .is_some_and(|lib| lib.library_id == j.library_id && lib.edition == j.edition),
                "存档库标识发生变化"
            );
            for m in j.new.iter().chain(j.publish.iter()).chain(j.old.iter()) {
                ensure!(self.matches(&m.to, &m.proof)?, "提交前目录身份变化")
            }
            if r.instance_id.is_some() {
                let target = &j.publish.as_ref().context("备份缺少发布记录")?.to;
                ensure!(
                    self.backup_entries(target)? == j.backup_files,
                    "提交前备份内容已变化，请核对现场"
                );
            }
            j.committed = true;
            j.record(self, "committed")
        });
        if let Err(e) = result {
            // A directory sync can fail after the journal rename. Never undo
            // a visible commit, and never guess if the journal is unreadable.
            j = self.load(op)?;
            if !j.committed {
                if let Err(rollback) = j.rollback(self) {
                    bail!(
                        "{e:#}；回滚未完成，已保留待恢复日志，请通过 recover(recheck) 核对：{rollback:#}"
                    );
                }
                return Err(e);
            }
            return Ok(j.result());
        }
        if let Err(e) = j.finish(self) {
            let mut out = j.result();
            out["cleanupPending"] = json!(true);
            out["cleanupError"] = json!(format!("{e:#}"));
            return Ok(out);
        }
        Ok(j.result())
    }
    fn prepare(&self, j: &mut Journal) -> Result<()> {
        let r = self.req;
        let op = j.op_id;
        if r.operation == "delete" || r.operation == "activate" && r.replace_guard_save_id.is_some()
        {
            self.access.mkdir(&r.trash(op), self.generation())?;
            j.trash = Some(self.proof(&r.trash(op))?);
            j.record(self, "preparing")?;
        }
        if r.operation == "delete" {
            let (id, path) = if let Some(id) = r.save_id {
                (id, r.item(id))
            } else {
                let id = r.export_op_id.unwrap();
                (id, export(id))
            };
            let proof = self.proof(&path)?;
            if r.instance_id.is_some() {
                let original = self.published_backup(id, j.library_id)?;
                ensure!(
                    original.receipt["sha256"].as_str().is_some_and(
                        |s| s.eq_ignore_ascii_case(r.expected_sha256.as_deref().unwrap())
                    ),
                    "备份原摘要不符，禁止删除"
                );
                self.zip(&format!("{path}/backup.zip"), r.expected_sha256.as_deref())?;
                j.backup_files = original.backup_files;
            } else if r.expected_sha256.is_some() {
                self.zip(&format!("{path}/world.zip"), r.expected_sha256.as_deref())?;
            }
            ensure!(self.matches(&path, &proof)?, "删除目标已被替换");
            return j.step(
                self,
                "deleting",
                path,
                format!("{}/{id}", r.trash(op)),
                proof,
            );
        }
        let base = r.txn(op);
        if r.operation == "normalize" {
            let entries = self.access.list(&base, self.generation(), None, 2)?;
            ensure!(
                entries.len() == 1
                    && entries[0].name == "in.zip"
                    && entries[0].kind == EntryKind::File,
                "导入事务只能包含 in.zip"
            );
            j.input = Some(entries[0].clone());
        } else {
            self.access.mkdir(&base, self.generation())?;
        }
        j.txn = Some(self.proof(&base)?);
        j.record(self, "preparing")?;
        if r.operation == "activate" {
            return self.activate(j, &base);
        }
        if r.instance_id.is_some() {
            let out = format!("{base}/out");
            let dest = r.item(r.save_id.unwrap());
            ensure!(self.entry(&dest)?.is_none(), "备份编号已被占用，不能覆盖");
            let stage = self.access.begin_directory(&out, self.generation())?;
            let proof = stage.proof()?;
            (j.receipt, j.backup_files) = match self.stage_backup(&stage) {
                Ok(result) => result,
                Err(cause) => {
                    stage.abort().with_context(|| {
                        format!("{cause:#}；无法确认暂存备份已清理，请核查现场")
                    })?;
                    return Err(cause);
                }
            };
            j.claim(self, &out, &proof)?;
            stage
                .commit()
                .context("暂存备份发布失败，请检查目录权限后重试")?;
            let entries = self.backup_entries(&out)?;
            ensure!(
                entries
                    .iter()
                    .zip(&j.backup_files)
                    .all(|(a, b)| a.identity == b.identity),
                "暂存备份对象已被替换"
            );
            j.backup_files = entries;
            j.record(self, "verifying")?;
            self.zip(&format!("{out}/backup.zip"), j.receipt["sha256"].as_str())?;
            self.check()?;
            return j.step(self, "publishing", out, dest, proof);
        }
        let mut world = if r.operation == "normalize" {
            let (file, _) = self.zip(
                r.input_rel_path.as_ref().unwrap(),
                r.expected_sha256.as_deref(),
            )?;
            World::decode(file, r.bedrock(), false)?
        } else {
            let level = self.current()?;
            let targets = self.targets(&level)?;
            let w = World::snapshot(self, &level, &targets)?;
            ensure!(
                self.current()? == level && self.targets(&level)? == targets,
                "打包时目标世界已改变"
            );
            w
        };
        let out = format!("{base}/out");
        let dest = if let Some(id) = r.save_id {
            r.item(id)
        } else {
            export(op)
        };
        let proof = j.create(self, &out)?;
        j.receipt = world.save(self, &out, r.save_id, &r.source)?;
        if r.operation == "pack" {
            ensure!(self.current()? == world.level, "打包期间 level-name 已变化");
        }
        if r.save_id.is_none() {
            j.receipt["exportRelPath"] = json!(format!("{dest}/world.zip"));
        }
        self.check()?;
        j.step(self, "publishing", out, dest, proof)
    }
    fn activate(&self, j: &mut Journal, base: &str) -> Result<()> {
        let r = self.req;
        let (input, _) = self.zip(
            &format!("{}/world.zip", r.item(r.save_id.unwrap())),
            r.expected_sha256.as_deref(),
        )?;
        let mut world = World::decode(input, r.bedrock(), true)?;
        ensure!(
            world.layout != "split" || r.layout_hint == "split",
            "分离维度包需要分离布局"
        );
        let level = self.current()?;
        #[cfg(test)]
        super::tests::before_target_guard_check(self)?;
        let targets = self.targets(&level)?;
        ensure!(
            !targets.is_empty() == r.guard_save_id.is_some(),
            "目标世界存在性与保护包编号不一致，请重新预览"
        );
        let old = targets
            .iter()
            .map(|(_, p)| self.proof(p))
            .collect::<Result<Vec<_>>>()?;
        let guard = format!("{base}/guard");
        let mut meta = Value::Null;
        let mut guard_proof = None;
        let mut old_world = None;
        if !targets.is_empty() {
            let mut current = World::snapshot(self, &level, &targets)
                .context("当前世界无法安全保护，停止切换")?;
            if let Some(id) = r.guard_save_id {
                ensure!(self.entry(&r.item(id))?.is_none(), "保护包编号已存在");
                guard_proof = Some(j.create(self, &guard)?);
                meta = current.save(self, &guard, Some(id), "switchGuard")?;
                if let Some(prev) = r.replace_guard_save_id
                    && self.directory(&r.item(prev))?
                {
                    j.retire = Some(Move {
                        from: r.item(prev),
                        to: format!("{}/{prev}", r.trash(j.op_id)),
                        proof: self.proof(&r.item(prev))?,
                    });
                }
            }
            current.release_data()?;
            old_world = Some(current);
        } else {
            ensure!(r.guard_save_id.is_none(), "预期保护的旧世界已不存在");
        }
        if r.bedrock() && !self.directory("worlds")? {
            self.access
                .begin_directory("worlds", self.generation())?
                .commit_inheriting("")?;
        }
        let new = format!("{base}/new");
        let parked = format!("{base}/old");
        j.create(self, &new)?;
        j.create(self, &parked)?;
        let mut staged = vec![];
        for role in world.roles.clone() {
            let path = format!("{new}/{}", role.rsplit('/').next().unwrap());
            let dest = inspect::target(&role, &level);
            let claim_path = path.clone();
            let proof = world.stage(self, &role, &path, &dest, |proof| {
                j.claim(self, &claim_path, proof)
            })?;
            staged.push((path, dest, proof));
        }
        world.release_data()?;
        if let Some(old) = old_world {
            old.check_source(self)?;
        }
        j.receipt = json!({"levelName":level,"layout":world.layout,"guardSave":meta});
        self.check()?;
        ensure!(
            self.current()? == level && self.targets(&level)? == targets,
            "切换前目标发生变化"
        );
        for ((role, path), proof) in targets.iter().zip(old) {
            ensure!(self.matches(path, &proof)?, "旧世界已被替换");
            j.step(
                self,
                "parking",
                path.clone(),
                format!("{parked}/{}", role.rsplit('/').next().unwrap()),
                proof,
            )?;
        }
        for (from, to, proof) in staged {
            ensure!(self.matches(&from, &proof)?, "新世界已被替换");
            j.step(self, "installing", from, to, proof)?;
        }
        #[cfg(test)]
        super::tests::interrupt_after_install();
        j.record(self, "verifying")?;
        let installed = self.targets(&level)?;
        ensure!(
            self.current()? == level && installed.iter().map(|x| &x.0).eq(world.roles.iter()),
            "安装后世界角色不符"
        );
        let check = World::snapshot(self, &world.level, &installed)?;
        ensure!(check.same_content(&world), "安装后世界摘要不符");
        if let Some(id) = r.guard_save_id {
            self.zip(
                &format!("{guard}/world.zip"),
                j.receipt["guardSave"]["sha256"].as_str(),
            )?;
            j.step(
                self,
                "verifying",
                guard,
                r.item(id),
                guard_proof.context("缺少保护包目录证明")?,
            )?;
        }
        #[cfg(test)]
        super::tests::fail("beforeCommit")?;
        Ok(())
    }
}
