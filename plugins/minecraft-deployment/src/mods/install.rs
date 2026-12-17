use super::*;
#[cfg(any(target_os = "linux", test))]
#[path = "writer.rs"]
mod writer;
use crate::state;
use files::{Proof, digest, metadata, open_file};
use gsm_network_sdk::{DownloadEvent, NetworkClient, NetworkError, Protocol, RequestOptions};
use gsm_steam_maintenance::{Lease, Scope, Store as Leases, object_id};
use std::{
    fs::{self, File},
    io::Write,
    num::NonZeroU64,
};
#[cfg(target_os = "linux")]
pub(super) use writer::recover_helper;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    task_id: Uuid,
    request_id: String,
    target: Target,
    root: Scope,
    folder: Option<Scope>,
    temp_id: Option<String>,
    proof: Option<Proof>,
    already_installed: bool,
    #[cfg(any(target_os = "linux", test))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer: Option<writer::Pending>,
}
fn path(store: &Store, id: Uuid) -> PathBuf {
    store
        .data_root()
        .join("mods")
        .join(format!("task-{id}.json"))
}
impl Journal {
    fn save(&self, store: &Store) -> Result<()> {
        state::persist(&path(store, self.task_id), &serde_json::to_vec(self)?)
            .context("持久化安装查证记录失败")
    }
    fn temp(&self, dir: &Directory) -> PathBuf {
        dir.path.join(format!(".gsm-{}.part", self.task_id))
    }
    fn release(&self, store: &Store) -> Result<()> {
        let mut guard = Leases::new(store.node_state()).lock()?;
        if let Some(lease) = guard.get(self.task_id) {
            ensure!(
                lease.instance == Some(self.target.instance_id),
                "原占用实例身份改变，未释放"
            );
            guard.release(self.task_id, &self.root)?;
        }
        Ok(())
    }
    fn clean(&self, dir: &Directory) -> Result<()> {
        let temp = self.temp(dir);
        if let Some(meta) = metadata(&temp)? {
            ensure!(
                meta.is_file()
                    && !paths::redirected(&meta)
                    && self.temp_id.as_ref() == Some(&object_id(&temp)?),
                "暂存文件身份不明，未删除"
            );
            fs::remove_file(temp).context("清理本次暂存失败")?;
            state::sync_directory(&dir.path)?;
        }
        Ok(())
    }
    fn result(&self, status: &str) -> Value {
        json!({"status":status,"taskId":self.task_id,"requestId":self.request_id,"target":self.target,"folder":self.target.folder(),"installed":if status=="installed" {self.proof.as_ref()}else{None},"alreadyInstalled":self.already_installed,"restartRequired":status=="installed"})
    }
    fn verify(&self, dir: &Directory) -> Result<()> {
        let proof = self.proof.as_ref().context("缺少发布文件凭据")?;
        dir.verify()?;
        ensure!(
            self.folder.as_ref() == Some(&dir.scope)
                && proof.matches(&dir.path.join(&proof.name))?,
            "成品身份或读回摘要不符"
        );
        dir.verify()
    }
}

pub(super) fn recover(store: &Store, old: &Original) -> Result<Value> {
    let Some(bytes) = state::read_small(&path(store, old.task_id)).map_err(failure)? else {
        return Ok(
            json!({"taskId":old.task_id,"requestId":old.request_id,"status":"needsReview","reason":"未找到原发布记录，不能根据文件名推断结果"}),
        );
    };
    let mut j: Journal = serde_json::from_slice(&bytes).context("原发布记录损坏")?;
    ensure!(
        j.task_id == old.task_id && j.request_id == old.request_id,
        "原任务身份不符"
    );
    let _lock = store.lock(&j.target.directory).map_err(failure)?;
    // 回执丢失时原 Worker 可能刚刚释放锁；不能拿加锁前的快照清理新状态。
    ensure!(
        state::read_small(&path(store, old.task_id))
            .map_err(failure)?
            .as_ref()
            == Some(&bytes),
        "查证期间原记录已更新，请重新查询原编号"
    );
    #[cfg(any(target_os = "linux", test))]
    writer::settle(store, &mut j)?;
    let result = (|| -> Result<Value> {
        #[cfg(any(target_os = "linux", test))]
        ensure!(
            j.writer.is_none(),
            "原容器可能已提交，缺少完整发布凭据，不要重发"
        );
        let root = Directory::open(&j.target.directory)?;
        ensure!(root.scope == j.root, "部署目录身份变化");
        if let Some(folder) = &j.folder {
            let dir = loader_dir(&root, &j.target, false, store.data_root())?
                .context("原安装目录缺失")?;
            ensure!(&dir.scope == folder, "安装目录已替换");
            let installed = j.proof.is_some() && j.verify(&dir).is_ok();
            if !installed && let Some(proof) = &j.proof {
                // 只有尚持有原暂存且目的文件不存在，才能确认没有留下本次成品。
                ensure!(
                    !j.already_installed
                        && metadata(&dir.path.join(&proof.name))?.is_none()
                        && metadata(&j.temp(&dir))?.is_some()
                        && j.temp_id.as_ref() == Some(&object_id(&j.temp(&dir))?),
                    "原成品缺失或被替换"
                );
                j.proof = None;
                j.save(store)?;
            }
            j.clean(&dir)?;
            if installed {
                j.proof.as_ref().unwrap().save(store, &j.target)?;
                return Ok(j.result("installed"));
            }
        }
        Ok(j.result("notPublished"))
    })();
    // 原任务已终止且拿到部署锁，已无写入者；证据不充分也不让残留占用永久阻止开服。
    j.release(store)?;
    Ok(result.unwrap_or_else(|e|json!({"status":"needsReview","taskId":old.task_id,"requestId":old.request_id,"reason":format!("{e:#}")})))
}

pub(super) async fn run(
    store: &Store,
    task: Uuid,
    p: Prepare,
    ctx: &TaskContext,
) -> Result<Value, CallError> {
    let t = &p.target;
    deploy::phase(ctx, "checking").await;
    let _lock = store.lock(&t.directory)?;
    let root = Directory::open(&t.directory).map_err(unavailable)?;
    // 打开后按真实路径复核：词法校验放行的目录不能落在私有状态目录里。
    private_state(&root, store.data_root()).map_err(unavailable)?;
    let mut journal = Journal {
        task_id: task,
        request_id: p.request_id.clone(),
        target: t.clone(),
        root: root.scope.clone(),
        folder: None,
        temp_id: None,
        proof: None,
        already_installed: false,
        #[cfg(any(target_os = "linux", test))]
        writer: None,
    };
    if metadata(&path(store, task)).map_err(unknown)?.is_some() {
        return Err(unknown(anyhow::anyhow!("已有原任务记录，未重新执行")));
    }
    journal.save(store).map_err(unavailable)?;
    let lease = Lease {
        task,
        instance: Some(t.instance_id),
        scope: root.scope.clone(),
    };
    if let Err(e) = Leases::new(store.node_state())
        .lock()
        .and_then(|mut g| g.claim(lease))
    {
        // 占用表替换后目录同步也可能失败，不能假设写入从未发生。
        journal.release(store).map_err(unknown)?;
        return Err(unavailable(e));
    }
    let mut folder = None;
    let result = execute(store, &p, ctx, &root, &mut folder, &mut journal).await;
    #[cfg(target_os = "linux")]
    if journal.writer.is_some() {
        // 只有原调用不再持有认领文件且容器已清理，才能解除目录占用。
        writer::settle(store, &mut journal).map_err(unknown)?;
        let verified = journal
            .proof
            .as_ref()
            .map(|proof| {
                let dir = folder.as_ref().context("原安装目录缺失")?;
                journal.verify(dir)?;
                proof.save(store, t)
            })
            .transpose();
        journal.release(store).map_err(unknown)?;
        if journal.writer.is_some() {
            return Err(unknown(anyhow::anyhow!("原容器提交结果无法核实")));
        }
        if verified.map_err(unknown)?.is_some() {
            return Ok(journal.result("installed"));
        }
        if ctx.is_cancellation_requested() {
            return Err(ctx.complete_cancelled());
        }
        return Err(unavailable(result.err().unwrap_or_else(|| {
            anyhow::anyhow!("容器未发布文件，请核对原任务")
        })));
    }
    let cleanup = folder.as_ref().map(|dir| journal.clean(dir)).transpose();
    journal.release(store).map_err(unknown)?;
    cleanup.map_err(unknown)?;
    match result {
        Ok(()) => Ok(journal.result("installed")),
        Err(e) if journal.proof.is_some() => Err(unknown(e)),
        Err(_) if ctx.is_cancellation_requested() => Err(ctx.complete_cancelled()),
        Err(e) => Err(unavailable(e)),
    }
}

async fn execute(
    store: &Store,
    p: &Prepare,
    ctx: &TaskContext,
    root: &Directory,
    folder: &mut Option<Directory>,
    j: &mut Journal,
) -> Result<()> {
    let t = &p.target;
    let r = &p.file;
    let check = deployment(store, t, ctx).await?;
    let _writer_available = stopped(ctx, j.task_id, t, check.as_ref()).await?;
    let existing = loader_dir(root, t, false, store.data_root())?;
    let list = files::inventory(store, t, existing.as_ref())?;
    ensure!(
        snapshot(t, root, existing.as_ref(), &list)? == p.snapshot,
        "目录或清单已变化，请重新核对依赖"
    );
    r.dependencies(&list)?;
    ensure!(!ctx.is_cancellation_requested(), "已请求取消");
    let _preexisting = existing.is_some();
    *folder = match existing {
        Some(dir) => Some(dir),
        None => loader_dir(root, t, true, store.data_root())?,
    };
    let dir = folder.as_ref().context("未找到安装目录")?;
    j.folder = Some(dir.scope.clone());
    j.save(store)?;
    let destination = dir.path.join(&r.name);
    if let Some(meta) = metadata(&destination)? {
        ensure!(
            meta.is_file() && !paths::redirected(&meta),
            "已有同名链接或非文件，不覆盖"
        );
        let id = object_id(&destination)?;
        let mut file = open_file(&destination, false)?;
        let sha = digest(&mut file, Some(r)).context("同名文件内容不同，未覆盖")?;
        files::jar(&mut file, t)?;
        let prior = list
            .iter()
            .find(|e| e.name == r.name)
            .context("目标名称与现有文件大小写或别名冲突")?;
        ensure!(prior.sha256.as_ref() == Some(&sha), "原文件在核对期间改变");
        let proof = prior
            .installed
            .clone()
            .unwrap_or_else(|| Proof::new(j.task_id, r, sha, id));
        ensure!(
            proof.source == r.source
                && proof.project_id == r.project_id
                && proof.version_id == r.version_id
                && proof.file_id == r.file_id,
            "已有同名文件所属项目或版本不同，未覆盖"
        );
        ensure!(!ctx.is_cancellation_requested(), "已请求取消");
        j.already_installed = true;
        j.proof = Some(proof);
        j.save(store)?;
        j.verify(dir)?;
        j.proof.as_ref().unwrap().save(store, t)?;
        return Ok(());
    }
    let before = snapshot(t, root, Some(dir), &list)?;
    let temp = j.temp(dir);
    let mut file = match open_file(&temp, true) {
        Ok(file) => {
            j.temp_id = Some(files::opened_id(&file, &temp)?);
            file
        }
        #[cfg(target_os = "linux")]
        Err(e) if writer::denied(&e) && _preexisting && t.mode == "docker" => {
            ensure!(
                _writer_available,
                "[MC_MOD_DOCKER_WRITER_UNAVAILABLE] 目录不可写，当前 Docker 插件不支持受管发布；更新配套插件后再试"
            );
            writer::stage(store, j)?
        }
        #[cfg(target_os = "linux")]
        Err(e) if t.mode == "docker" && writer::denied(&e) => {
            bail!(
                "[MC_MOD_DIR_DENIED] 创建同目录暂存文件失败：{e}；未发布，请核对实例目录和运行身份后再试"
            )
        }
        Err(e) => return Err(e).context("创建同目录暂存文件失败"),
    };
    j.save(store)?;
    deploy::phase(ctx, "downloading").await;
    tokio::select! {
        _=ctx.cancelled()=>bail!("下载已取消"),
        result=download(ctx,&p.url,r.size,&mut file)=>result?,
    }
    file.sync_all().context("同步 JAR 暂存文件失败")?;
    deploy::phase(ctx, "verifying").await;
    let sha = digest(&mut file, Some(r))?;
    files::jar(&mut file, t)?;
    let current = deployment(store, t, ctx).await?;
    stopped(ctx, j.task_id, t, current.as_ref()).await?;
    let list = files::inventory(store, t, Some(dir))?;
    ensure!(
        snapshot(t, root, Some(dir), &list)? == before,
        "下载期间清单发生变化，请重新核对依赖"
    );
    ensure!(
        !list.iter().any(|e| e.sha256.as_ref() == Some(&sha)),
        "已有不同文件名的相同 JAR，不重复加载"
    );
    deploy::phase(ctx, "publishing").await;
    #[cfg(target_os = "linux")]
    if j.writer.is_some() {
        dir.verify()?;
        return writer::publish(store, j, r, sha, file, ctx).await;
    }
    commit(store, j, dir, r, &file, sha, || {
        ctx.is_cancellation_requested()
    })?;
    drop(file);
    j.verify(dir)
}

fn commit(
    store: &Store,
    j: &mut Journal,
    dir: &Directory,
    r: &Release,
    file: &File,
    sha: String,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    dir.verify()?;
    let temp = j.temp(dir);
    let id = files::opened_id(file, &temp)?;
    ensure!(j.temp_id.as_ref() == Some(&id), "暂存文件已替换，未发布");
    let proof = Proof::new(j.task_id, r, sha, id);
    proof.save(store, &j.target)?;
    j.proof = Some(proof);
    j.save(store)?;
    dir.verify()?;
    if cancelled() {
        j.proof = None;
        j.save(store)?;
        bail!("发布前已取消")
    }
    files::publish(file, &temp, &dir.path.join(&r.name))
        .context("原子发布或目录同步失败，未覆盖已有文件")
}

fn network(e: NetworkError) -> anyhow::Error {
    match e {
        NetworkError::Status(status) => anyhow::anyhow!("下载失败：上游返回 HTTP {status}"),
        NetworkError::Bridge { code, .. } if code == "remoteRejected" => {
            anyhow::anyhow!("下载地址或重定向不是安全的公网 HTTPS 目标")
        }
        NetworkError::Bridge { code, .. } if code == "deadlineExceeded" => {
            anyhow::anyhow!("下载超时")
        }
        _ => anyhow::anyhow!("下载中断、长度异常或 TLS 连接失败，请检查出站插件及上游"),
    }
}
fn chunk(writer: &mut impl Write, bytes: &[u8], left: &mut u64) -> Result<()> {
    *left = left
        .checked_sub(bytes.len() as u64)
        .context("下载超过上游声明大小")?;
    writer.write_all(bytes).context("写入安装暂存失败")
}
async fn download(ctx: &TaskContext, url: &str, size: u64, file: &mut File) -> Result<()> {
    let mut options = RequestOptions::new(
        url,
        format!("GSManager/{} (Minecraft Java)", env!("CARGO_PKG_VERSION")),
    );
    options.protocol = Protocol::PublicHttps;
    options.timeout_ms = NonZeroU64::new(180_000);
    let mut stream = NetworkClient::new(ctx)
        .open_download(options, None, None)
        .await
        .map_err(network)?;
    ensure!(
        stream.response.status == 200 && stream.response.content_length.is_none_or(|n| n == size),
        "上游未返回完整发行文件或大小不符"
    );
    let mut left = size;
    while let Some(event) = stream.next().await.map_err(network)? {
        match event {
            DownloadEvent::Data(bytes) => chunk(file, &bytes, &mut left)?,
            DownloadEvent::Progress(mut progress) => {
                progress.phase = "downloading".into();
                let _ = ctx
                    .tasks
                    .report_progress(ctx.task_id.clone().unwrap(), progress)
                    .await;
            }
        }
    }
    ensure!(
        stream.finish().map_err(network)?.bytes_transferred == size && left == 0,
        "下载未完整结束"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;
    use std::io;
    #[test]
    fn publish_reconcile_cancel_and_no_overwrite() -> Result<()> {
        for core in [
            ModLoader::Paper,
            ModLoader::Forge,
            ModLoader::Fabric,
            ModLoader::Neoforge,
        ] {
            let (_base, store, t, mut r, bytes) = fixture(core);
            let root = Directory::open(&t.directory)?;
            let dir = root.child(t.folder(), true)?.unwrap();
            let id = Uuid::new_v4();
            let old = Original {
                task_id: id,
                request_id: "request".into(),
            };
            let mut j = Journal {
                task_id: id,
                request_id: old.request_id.clone(),
                target: t.clone(),
                root: root.scope.clone(),
                folder: Some(dir.scope.clone()),
                temp_id: None,
                proof: None,
                already_installed: false,
                writer: None,
            };
            let dest = dir.path.join(&r.name);
            let temp = j.temp(&dir);
            let mut file = open_file(&temp, true)?;
            j.temp_id = Some(object_id(&temp)?);
            file.write_all(&bytes[..12])?;
            assert!(digest(&mut file, Some(&r)).is_err());
            file.write_all(&bytes[12..])?;
            file.sync_all()?;
            let sha = digest(&mut file, Some(&r))?;
            files::jar(&mut file, &t)?;
            r.algorithm = "sha1".into();
            r.digest = "0".repeat(40);
            assert!(digest(&mut file, Some(&r)).is_err());
            r.digest = hex::encode(sha1::Sha1::digest(&bytes));
            assert_eq!(digest(&mut file, Some(&r))?, sha);
            assert!(commit(&store, &mut j, &dir, &r, &file, sha.clone(), || true).is_err());
            assert!(!dest.exists() && j.proof.is_none());
            fs::write(&dest, b"original")?;
            assert!(files::publish(&file, &temp, &dest).is_err());
            assert_eq!(fs::read(&dest)?, b"original");
            fs::remove_file(&dest)?;
            Leases::new(store.node_state()).lock()?.claim(Lease {
                task: id,
                instance: Some(t.instance_id),
                scope: root.scope.clone(),
            })?;
            commit(&store, &mut j, &dir, &r, &file, sha, || false)?;
            drop(file);
            let other = tempfile::tempdir()?;
            let other_store = Store::open(other.path())?;
            assert_eq!(recover(&other_store, &old)?["status"], "needsReview");
            assert!(
                recover(
                    &store,
                    &Original {
                        task_id: id,
                        request_id: "other".into()
                    }
                )
                .is_err()
            );
            // 模拟落盘后 Worker 退出，未同步任务终态也未清理占用。
            let result = recover(&store, &old)?;
            assert_eq!(result["status"], "installed", "{result}");
            assert_eq!(result, recover(&store, &old)?);
            assert!(Leases::new(store.node_state()).lock()?.is_empty());
            assert!(!temp.exists());
            let entries = files::inventory(&store, &t, Some(&dir))?;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].installed, j.proof);
            fs::rename(&dest, dir.path.join("preserved"))?;
            fs::write(&dest, bytes)?;
            assert_eq!(recover(&store, &old)?["status"], "needsReview");
            assert!(
                files::inventory(&store, &t, Some(&dir))?[0]
                    .installed
                    .is_none()
            );
        }
        Ok(())
    }
    #[test]
    fn interrupted_or_full_disk_cannot_complete() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut left = 3;
        let mut target = Vec::new();
        assert!(chunk(&mut target, b"four", &mut left).is_err());
        assert!(target.is_empty());
        assert!(chunk(&mut Full, b"one", &mut left).is_err());
    }
}
