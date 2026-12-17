//! 已有目录拒绝创建时才走此路径；任务认领文件同时用于阻止断线后的迟到执行。
use super::*;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Pending {
    nonce: Uuid,
    candidate: Option<Proof>,
    size: u64,
    review: bool,
}

#[cfg(target_os = "linux")]
pub(super) fn denied(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.raw_os_error() == Some(libc::EACCES))
}

#[cfg(target_os = "linux")]
pub(super) fn stage(store: &Store, j: &mut Journal) -> Result<File> {
    let dir = store.staging(j.task_id).map_err(failure)?;
    ensure!(
        fs::read_dir(&dir)?.next().is_none(),
        "原任务已有暂存，不重新发布"
    );
    j.writer = Some(Pending {
        nonce: Uuid::new_v4(),
        candidate: None,
        size: 0,
        review: false,
    });
    j.save(store)?;
    open_file(&dir.join("mod.jar"), true).context("创建模组私有暂存失败")
}

#[cfg(target_os = "linux")]
pub(super) async fn publish(
    store: &Store,
    j: &mut Journal,
    r: &Release,
    sha: String,
    file: File,
    ctx: &TaskContext,
) -> Result<()> {
    let directory = &j.target.directory;
    let (engine_id, expected_image_id, java_major) = match j.target.deployment_task_id {
        // 原部署绑定：镜像与 Java 主版本来自已核对的部署记录。
        Some(task) => {
            let record = store
                .record(directory)
                .map_err(failure)?
                .context("原部署记录缺失")?;
            j.target.check(task, &record)?;
            let Some(RuntimeSelection::Image {
                engine_id,
                expected_image_id,
            }) = record.runtime
            else {
                bail!("原容器运行方式已改变")
            };
            (engine_id, expected_image_id, Some(record.java_major))
        }
        // 没有本节点部署记录：先向 Docker 插件查询实例当前容器的镜像与 Engine，
        // 发布助手再核对它与原容器一致；不固定 Java 主版本。
        None => {
            let image =
                crate::docker::instance_image(ctx, j.target.instance_id, &j.target.revision)
                    .await
                    .map_err(failure)?;
            (image.engine_id, image.image_id, None)
        }
    };
    let staging = store.staging(j.task_id).map_err(failure)?;
    let id = files::opened_id(&file, &staging.join("mod.jar"))?;
    // 仅本任务私有目录中的这个文件供另一 UID 通过只读单文件挂载读取。
    file.set_permissions(fs::Permissions::from_mode(0o444))?;
    file.sync_all()?;
    drop(file);
    let writer = j.writer.as_mut().context("缺少本次暂存记录")?;
    let timeout = Duration::from_secs(120);
    let input = json!({"taskId":j.task_id,"nonce":writer.nonce,"engineId":engine_id,
        "expectedImageId":expected_image_id,"directory":directory,"javaMajor":java_major,
        "stage":{"kind":"publishMod"},"timeoutSeconds":timeout.as_secs()});
    let claim = staging.join("mc-helper-publish");
    state::persist(&claim, &serde_json::to_vec(&input)?)?;
    writer.candidate = Some(Proof::new(j.task_id, r, sha, id));
    writer.size = r.size;
    j.save(store)?;
    ensure!(!ctx.is_cancellation_requested(), "发布前已取消");
    let reply = crate::docker::invoke(ctx, &input, &claim, timeout).await.map_err(|e| {
        anyhow::anyhow!("[MC_MOD_DOCKER_WRITER_UNAVAILABLE] 受管发布不可用（{}）；请核对配套插件、原容器及目录后再试",e.code)
    })?;
    match reply.get("exit").and_then(Value::as_i64) {
        Some(0) => Ok(()),
        Some(71) => bail!(
            "[MC_MOD_DIR_DENIED] 容器所属身份不能创建匿名暂存，请核对目录权限和文件系统支持后再试"
        ),
        Some(73) => bail!("目标同名文件已存在或文件系统拒绝原子链接，未覆盖"),
        Some(76 | 126 | 127) => bail!(
            "[MC_MOD_DOCKER_WRITER_UNAVAILABLE] 镜像内 Perl 或摘要工具不可用，未发布；请核对原项目镜像后再试"
        ),
        other => bail!(
            "[MC_MOD_DOCKER_WRITER_UNAVAILABLE] 容器未完成发布（退出码 {other:?}），请检查镜像工具、身份映射与挂载支持后再试"
        ),
    }
}

fn read(path: &std::path::Path) -> Result<Option<Value>> {
    state::read_small(path)
        .map_err(failure)?
        .map(|b| serde_json::from_slice(&b).map_err(Into::into))
        .transpose()
}

#[cfg(target_os = "linux")]
pub(in crate::mods) async fn recover_helper(
    store: &Store,
    old: &Original,
    ctx: &TaskContext,
) -> Result<()> {
    let Some(bytes) = state::read_small(&path(store, old.task_id)).map_err(failure)? else {
        return Ok(());
    };
    let j: Journal = serde_json::from_slice(&bytes)?;
    ensure!(
        j.task_id == old.task_id && j.request_id == old.request_id,
        "原安装任务身份不一致"
    );
    let Some(pending) = j.writer.filter(|p| !p.review && p.candidate.is_some()) else {
        return Ok(());
    };
    let helper = store
        .node_state()
        .join("minecraft-docker-helpers")
        .join(format!("{}.json", pending.nonce));
    if read(&helper)?.is_some_and(|h| {
        h["phase"] == "starting"
            && h["taskId"] == json!(old.task_id)
            && h["nonce"] == json!(pending.nonce)
    }) {
        // 只请求原 ID 查证；与 Docker 自恢复相遇时仍以同一份持久清理回执为准。
        let _ = crate::docker::recover_publication(ctx, old.task_id, pending.nonce).await;
        ensure!(
            read(&helper)?.is_some_and(|h| h["phase"] == "cleaned"),
            "未确认原容器已清理，请核对 Docker 插件、Engine 和原台账，不要重发安装"
        );
    }
    Ok(())
}

pub(super) fn settle(store: &Store, j: &mut Journal) -> Result<()> {
    let Some(pending) = &j.writer else {
        return Ok(());
    };
    if pending.review {
        return Ok(());
    }
    let dir = store
        .data_root()
        .join("staging")
        .join(j.task_id.to_string());
    let mut review = false;
    let _guard = if pending.candidate.is_some() && dir.join("mc-helper-publish").try_exists()? {
        let claim = open_file(&dir.join("mc-helper-publish"), false)?;
        claim
            .try_lock()
            .context("原 Docker 发布仍持有任务，未释放目录")?;
        let journal = store
            .node_state()
            .join("minecraft-docker-helpers")
            .join(format!("{}.json", pending.nonce));
        let helper = read(&journal)?;
        if let Some(h) = &helper {
            ensure!(
                h["taskId"] == json!(j.task_id)
                    && h["nonce"] == json!(pending.nonce)
                    && h["minecraft"] == true
                    && h["phase"] == "cleaned",
                "原容器尚未确认清理，保留目录占用"
            );
        }
        if let Some(receipt) = read(&dir.join("publication.json"))? {
            ensure!(
                (helper.is_some() || receipt["status"] == "prepared")
                    && receipt["taskId"] == json!(j.task_id)
                    && receipt["nonce"] == json!(pending.nonce),
                "原发布凭据归属不符"
            );
            match receipt["status"].as_str() {
                Some("published") => {
                    let mut proof = pending.candidate.clone().unwrap();
                    proof.identity = receipt["identity"]
                        .as_str()
                        .context("缺少原成品身份")?
                        .into();
                    j.proof = Some(proof);
                }
                Some("rejected" | "prepared") => (),
                _ => review = true,
            }
        } else if helper.is_some() {
            // 创建容器之前必定已有准备记录；不能用凭据消失来证明未提交。
            review = true;
        }
        Some(claim)
    } else {
        ensure!(
            pending.candidate.is_none(),
            "原发布认领文件缺失，保留目录占用"
        );
        None
    };
    if review {
        j.writer.as_mut().unwrap().review = true;
    } else {
        j.writer = None;
    }
    j.save(store)?;
    drop(_guard);
    store.clear_staging(j.task_id).map_err(failure)
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::fixture;
    use super::*;

    #[test]
    fn busy_or_uncertain_writer_cannot_be_replayed() -> Result<()> {
        for (phase, expected) in [
            ("published", "installed"),
            ("committing", "needsReview"),
            ("rejected", "notPublished"),
            ("prepared", "notPublished"),
            ("missing", "needsReview"),
        ] {
            let (_node, store, mut t, r, bytes) = fixture(ModLoader::Fabric);
            t.mode = "docker".into();
            let root = Directory::open(&t.directory)?;
            let dir = root.child(t.folder(), true)?.unwrap();
            let id = Uuid::new_v4();
            let nonce = Uuid::new_v4();
            let old = Original {
                task_id: id,
                request_id: "fixture".into(),
            };
            let proof = Proof::new(id, &r, hex::encode(Sha256::digest(&bytes)), "input".into());
            let j = Journal {
                task_id: id,
                request_id: old.request_id.clone(),
                target: t.clone(),
                root: root.scope.clone(),
                folder: Some(dir.scope.clone()),
                temp_id: None,
                proof: None,
                already_installed: false,
                writer: Some(Pending {
                    nonce,
                    candidate: Some(proof),
                    size: r.size,
                    review: false,
                }),
            };
            j.save(&store)?;
            let leases = Leases::new(store.node_state());
            leases.lock()?.claim(Lease {
                task: id,
                instance: Some(t.instance_id),
                scope: root.scope.clone(),
            })?;
            let staging = store.staging(id).map_err(failure)?;
            let claim = staging.join("mc-helper-publish");
            assert!(recover(&store, &old).is_err());
            assert!(leases.lock()?.get(id).is_some());
            fs::write(&claim, b"{}")?;
            let helpers = store.node_state().join("minecraft-docker-helpers");
            fs::create_dir(&helpers)?;
            let helper = helpers.join(format!("{nonce}.json"));
            let mark = |state: &str| {
                fs::write(
                    &helper,
                    json!({"taskId":id,"nonce":nonce,"minecraft":true,"phase":state}).to_string(),
                )
            };
            mark("started")?;
            let (ready, wait) = std::sync::mpsc::channel();
            let (release, stop) = std::sync::mpsc::channel();
            let active = std::thread::spawn(move || {
                let lock = File::open(claim).unwrap();
                lock.try_lock().unwrap();
                ready.send(()).unwrap();
                stop.recv().unwrap();
            });
            wait.recv()?;
            assert!(recover(&store, &old).is_err());
            assert!(leases.lock()?.get(id).is_some());
            release.send(())?;
            active.join().unwrap();
            assert!(recover(&store, &old).is_err());
            assert!(leases.lock()?.get(id).is_some());
            let dest = dir.path.join(&r.name);
            if phase != "missing" {
                // 同名同摘要也不能代替原提交回执。
                fs::write(&dest, &bytes)?;
                fs::write(
                    staging.join("publication.json"),
                    json!({"taskId":id,"nonce":nonce,"status":phase,"identity":object_id(&dest)?})
                        .to_string(),
                )?;
            }
            mark("cleaned")?;
            for _ in 0..2 {
                assert_eq!(recover(&store, &old)?["status"], expected);
            }
            assert!(leases.lock()?.is_empty());
            assert!(!staging.exists());
            if phase == "published" {
                fs::write(&dest, b"changed")?;
                assert_eq!(recover(&store, &old)?["status"], "needsReview");
            }
        }
        Ok(())
    }
}
