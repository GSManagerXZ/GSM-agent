//! 节点租约在外层持有；整个候选集合通过握手之前不改活动指针，也不开放调度。
use super::*;
use crate::store::{read_json, write_json};
use sha2::{Digest, Sha256};

const DOCKER: &str = "process.docker";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    transaction: String,
    image_id: String,
    archive_sha256: String,
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
    #[serde(default)]
    source: String,
    // 新镜像保留下来的登记不能在下次换代时误当成旧镜像默认项。
    #[serde(default)]
    keep_docker: bool,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    transaction: String,
    original: Snapshot,
    candidate: String,
    #[serde(default)]
    receipt: Option<Receipt>,
}

fn digest(snapshot: &Snapshot) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(snapshot)?)))
}

fn builds(snapshot: &Snapshot) -> BTreeMap<String, String> {
    snapshot
        .plugins
        .iter()
        .map(|(id, entry)| (id.clone(), entry.active.digest.clone()))
        .collect()
}

pub(crate) fn include_in_container_image(id: &str) -> bool {
    !id.starts_with("demo.") && id != DOCKER
}

// 旧镜像即使从没连接过 Engine，也会写默认配置和空的自启去重记录。
// 仅识别这版空记录；有自定义或使用痕迹时保留提供方，不能跳过其目录引用核对。
fn legacy_docker_unused(store: &Store, socket: &Path) -> Result<bool> {
    let state = store.state_directory();
    let config = store.plugin_config_path(DOCKER);
    if config_file::exists(socket)?
        || config_file::has_pending(&config)?
        || config_file::exists(&state.join("plugin-owners").join(DOCKER))?
        || config_file::exists(&state.join("steam-docker-helpers"))?
        || config_file::exists(&state.join("minecraft-docker-helpers"))?
    {
        return Ok(false);
    }
    if config_file::exists(&config)?
        && config_file::read(&config)?.text
            != serde_json::to_string_pretty(&serde_json::json!({"socketPath":socket}))?
    {
        return Ok(false);
    }
    let data = state.join("process-docker-data/state.json");
    if !config_file::exists(&data)? {
        return Ok(true);
    }
    if std::fs::symlink_metadata(&data)?.len() > 1024 {
        return Ok(false);
    }
    let mut saved: serde_json::Value = read_json(&data)?;
    if let Some(fields) = saved.as_object_mut()
        && let Some(boot) = fields.remove("last_autostart_boot_id")
        && !boot.is_string()
    {
        return Ok(false);
    }
    Ok(saved
        == serde_json::json!({"version":1,"engine":null,"retiring":false,"instances":{},"operations":{}}))
}

fn detach_legacy_docker(
    store: &Store,
    last: Option<&Receipt>,
    next: &mut Snapshot,
    socket: &Path,
) -> Result<()> {
    let Some(entry) = next.plugins.get(DOCKER) else {
        return Ok(());
    };
    if entry.enabled
        && !entry.uninstall_pending
        && last.is_some_and(|r| !r.keep_docker && r.after.get(DOCKER) == Some(&entry.active.digest))
        && dependencies::reject_reverse(&dependencies::graph(next), DOCKER, true).is_ok()
        && legacy_docker_unused(store, socket)?
    {
        // 只改候选快照；提交、断点恢复及旧版再登记沿用原镜像事务，不退役或清理载荷。
        store.verify(&entry.active)?;
        if let Some(previous) = &entry.previous {
            store.verify(previous)?;
        }
        next.plugins.remove(DOCKER);
    }
    Ok(())
}

fn apply_container_defaults(original: &Snapshot, candidate: &mut Snapshot) {
    // 容器已独立授权文件管理。其他插件沿用清单默认值，保留既有启停选择。
    let file = gsm_release_package::maintenance::FILE_BUNDLE[0];
    if !original.plugins.contains_key(file)
        && let Some(entry) = candidate.plugins.get_mut(file)
    {
        entry.enabled = true;
    }
}

fn needs_switch(previous: Option<&Receipt>, image: &str, archive: &str) -> Result<bool> {
    let Some(last) = previous.filter(|r| r.image_id == image) else {
        return Ok(true);
    };
    ensure!(
        last.archive_sha256 == archive,
        "同一镜像标识对应不同归档，拒绝覆盖手动更新"
    );
    Ok(false)
}

fn recover_with(store: &Store, committed: Option<&str>) -> Result<Option<Receipt>> {
    let path = store.state_directory().join("container-image.json");
    let mut receipt: Option<Receipt> = path.try_exists()?.then(|| read_json(&path)).transpose()?;
    ensure!(
        receipt.is_none()
            || store
                .state_directory()
                .join("active-plugins.json")
                .try_exists()?,
        "已有镜像回执但活动插件记录丢失，请恢复原节点卷，未按空节点启动"
    );
    let pending = store.state_directory().join("container-switch.json");
    if pending.try_exists()? {
        let tx: Pending = read_json(&pending)?;
        if committed == Some(&tx.transaction) {
            let saved = tx.receipt.context("已提交的文件组合缺少本地批次记录")?;
            ensure!(
                saved.transaction == tx.transaction && digest(&store.load()?)? == tx.candidate,
                "已提交的文件组合与当前活动集合不符，未覆盖后续操作"
            );
            write_json(&path, &saved)?;
            receipt = Some(saved);
        } else if receipt
            .as_ref()
            .is_none_or(|r| r.transaction != tx.transaction)
        {
            let current = store.load()?;
            if current != tx.original {
                ensure!(
                    digest(&current)? == tx.candidate,
                    "镜像事务 {} 的活动基线已改变，未覆盖后续操作",
                    tx.transaction
                );
                store.validate_restore(&tx.original, &current)?;
                store.save(&tx.original)?;
            }
        }
        std::fs::remove_file(pending)?;
    }
    Ok(receipt)
}

fn commit_with(
    store: &Store,
    original: &Snapshot,
    next: &Snapshot,
    image: &str,
    archive: &str,
    transaction: &str,
    manual: bool,
    confirm: impl FnOnce() -> Result<()>,
) -> Result<()> {
    ensure!(
        &store.load()? == original,
        "镜像预检后的活动集合变化，未覆盖其他更新"
    );
    let receipt = Receipt {
        transaction: transaction.into(),
        image_id: image.into(),
        archive_sha256: archive.into(),
        before: builds(original),
        after: builds(next),
        source: if manual { "fileBundle" } else { "image" }.into(),
        keep_docker: next.plugins.contains_key(DOCKER),
    };
    let pending = store.state_directory().join("container-switch.json");
    write_json(
        &pending,
        &Pending {
            transaction: receipt.transaction.clone(),
            original: original.clone(),
            candidate: digest(next)?,
            receipt: Some(receipt.clone()),
        },
    )?;
    if next != original {
        store.save(next)?;
    }
    ensure!(
        store.load()? == *next,
        "提交前读回活动构建不匹配，保留原事务"
    );
    confirm()?;
    // 入口可能已经提交但确认丢失。只能在下次启动用受保护事务号决定前滚或恢复。
    write_json(
        &store.state_directory().join("container-image.json"),
        &receipt,
    )?;
    std::fs::remove_file(pending)?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) async fn open(
    state: &Path,
    boot_id: String,
    log: Log,
    boot: &crate::container::Bootstrap,
) -> Result<Arc<Runtime>> {
    use gsm_release_package::maintenance::{FILE_BUNDLE, file_bundle};
    use gsm_release_package::{Package as Release, build_public_key};
    let image = boot.image.as_str();
    let expected = boot.fingerprint.as_str();
    let _lock = payload_write(state)?;
    let store = Store::new(state);
    let previous = recover_with(&store, boot.previous.as_deref())?;
    if let Some(id) = &boot.previous {
        ensure!(
            previous.as_ref().is_some_and(|r| r.transaction == *id),
            "节点活动集合与入口提交代次不一致，请恢复原卷"
        );
    }
    let original = store.load()?;
    let switch = needs_switch(previous.as_ref(), image, expected)?;
    let changed = boot.previous.as_ref() != Some(&boot.pair.transaction);
    let manual = boot.pair.request.as_ref().filter(|_| changed);
    let uploaded;
    let (archive, fingerprint) = if let Some(request) = manual {
        ensure!(!switch, "镜像已换代，未应用旧预览");
        let old = request
            .file_bundle
            .as_ref()
            .context("缺少受管文件组合基线")?;
        let entry = original
            .plugins
            .get(FILE_BUNDLE[0])
            .context("原文件插件未安装")?;
        ensure!(
            !entry.uninstall_pending
                && entry.active.digest == old.plugin_sha256
                && entry.enabled == old.plugin_enabled,
            "原文件插件在停机后发生变化，请重新预览"
        );
        store.verify(&entry.active)?;
        uploaded = state
            .join("package-uploads")
            .join(format!("{}.archive", request.upload_id));
        (&uploaded, request.archive_sha256.as_str())
    } else {
        (&boot.archive, expected)
    };
    let next = if switch || manual.is_some() {
        let (package, signature) =
            Release::open_classified_for(archive, "linux", "x86_64", &build_public_key()?)?;
        signature.require(false, false)?;
        ensure!(
            package.fingerprint() == fingerprint
                && (manual.is_none() || file_bundle(package.manifest())),
            "归档与入口已验签的批次不符"
        );
        let ids: Vec<_> = package
            .manifest()
            .components
            .iter()
            .filter(|c| c.kind == "plugin" && include_in_container_image(&c.id))
            .map(|c| c.id.clone())
            .collect();
        let staged = StagedPlugins::new(&package, signature, &ids, state, None)?;
        let packages = staged.sources();
        preflight(
            &store,
            original.clone(),
            &packages.keys().cloned().collect::<Vec<_>>(),
        )?;
        let mut candidate =
            plan::plan(&store, &original, Change::ApplyAuthorized { packages })?.next;
        if switch {
            detach_legacy_docker(
                &store,
                previous.as_ref(),
                &mut candidate,
                Path::new("/var/run/docker.sock"),
            )
            .context("核对旧镜像 Docker 登记失败，未切换，请恢复原卷或原镜像后核对")?;
        }
        apply_container_defaults(&original, &mut candidate);
        preflight(&store, candidate.clone(), &[])?;
        candidate
    } else {
        preflight(&store, original.clone(), &[])?;
        original.clone()
    };
    ensure!(
        next.plugins.get(FILE_BUNDLE[0]).is_some_and(
            |entry| !entry.uninstall_pending && entry.active.digest == boot.pair.plugin
        ),
        "活动文件插件与入口核验的成组构建不符，未开放节点"
    );
    for entry in next.plugins.values().filter(|p| !p.uninstall_pending) {
        store.verify(&entry.active)?;
    }
    // 接受 Worker 的激活标记前，先核实上一次中断遗留的请求仍属于本次已验证候选。
    for (id, dir) in [
        ("process.native", "process-native"),
        ("terminal.pty", "terminal-pty"),
    ] {
        let trigger = state.join(dir).join("activate");
        if trigger.try_exists()? {
            let digest = crate::store::sha256_file(&trigger)?;
            ensure!(
                next.plugins
                    .get(id)
                    .is_some_and(|entry| entry.enabled && entry.active.binary_sha256 == digest),
                "{id} 存在不属于本次活动构建的激活请求；未重发，请恢复原镜像核对"
            );
        }
    }
    crate::container::notify(b'A')?;
    let runtime = Runtime::open_snapshot(state, boot_id, log.clone(), next.clone(), true).await?;
    let checked = (|| -> Result<()> {
        for plugin in runtime.status().plugins {
            ensure!(
                !plugin.enabled || plugin.ready,
                "插件 {} 未就绪：{}",
                plugin.plugin_id,
                plugin
                    .problem
                    .as_deref()
                    .unwrap_or("未收到有效 Worker 握手")
            );
        }
        if changed {
            commit_with(
                &store,
                &original,
                &next,
                image,
                expected,
                &boot.pair.transaction,
                manual.is_some(),
                || boot.confirm(),
            )?;
            log.info(format!(
                "容器插件批次已协调 image={image} archive={fingerprint} transaction={}",
                boot.pair.transaction
            ));
        } else {
            ensure!(!switch, "镜像协调事务缺少新代次");
            boot.confirm()?;
        }
        Ok(())
    })();
    if let Err(error) = checked {
        runtime
            .shutdown()
            .await
            .with_context(|| format!("候选回收未确认，原错误：{error:#}"))?;
        return Err(error);
    }
    Ok(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::tests::{manifest, package};

    #[test]
    fn container_image_excludes_examples_but_keeps_normal_plugins() {
        assert!(!include_in_container_image("demo.echo"));
        assert!(!include_in_container_image("demo.identity"));
        assert!(!include_in_container_image(DOCKER));
        assert!(include_in_container_image("process.native"));
        assert!(include_in_container_image("steam.deployment"));
    }

    #[test]
    fn container_image_preserves_explicit_choices() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let mut file = manifest("file.manager", "1.0.0", &[]);
        file.default_enabled = Some(false);
        let file = package(&file)?;
        let docker = package(&manifest("process.docker", "1.0.0", &[]))?;
        let apply = |original: &Snapshot| -> Result<Snapshot> {
            let packages = vec![file.path().into(), docker.path().into()];
            let mut next = plan::plan(&store, original, Change::Apply { packages })?.next;
            apply_container_defaults(original, &mut next);
            Ok(next)
        };
        let mut first = apply(&Snapshot::default())?;
        for id in ["file.manager", "process.docker"] {
            assert!(first.plugins[id].enabled);
            first.plugins.get_mut(id).unwrap().enabled = false;
        }
        assert_eq!(apply(&first)?, first);
        Ok(())
    }

    #[test]
    fn docker_default_detaches_transactionally_but_custom_inventory_stays() -> Result<()> {
        use std::fs;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path();
        let store = Store::new(path);
        let socket = path.join("docker.sock");
        let config = store.plugin_config_path(DOCKER);
        fs::create_dir(config.parent().unwrap())?;
        fs::write(
            &config,
            serde_json::to_vec_pretty(&serde_json::json!({"socketPath":socket}))?,
        )?;
        let data = path.join("process-docker-data/state.json");
        fs::create_dir(data.parent().unwrap())?;
        let empty = serde_json::json!({"version":1,"engine":null,"retiring":false,"instances":{},"operations":{},"last_autostart_boot_id":"old"});
        fs::write(&data, empty.to_string())?;
        let docker = package(&manifest(DOCKER, "1.0.0", &[]))?;
        let apply_old = |snapshot: &Snapshot| -> Result<Snapshot> {
            Ok(plan::plan(
                &store,
                snapshot,
                Change::Apply {
                    packages: vec![docker.path().into()],
                },
            )?
            .next)
        };
        let old = apply_old(&Snapshot::default())?;
        commit(&store, &Snapshot::default(), &old, "old", "archive")?;
        let mut receipt = recover(&store)?.unwrap();
        let mut next = old.clone();
        detach_legacy_docker(&store, Some(&receipt), &mut next, &socket)?;
        assert_eq!(next, old);
        receipt.keep_docker = false;
        detach_legacy_docker(&store, Some(&receipt), &mut next, &socket)?;
        assert!(!next.plugins.contains_key(DOCKER));
        assert!(
            commit_with(
                &store,
                &old,
                &next,
                "new",
                "archive",
                "interrupted",
                false,
                || anyhow::bail!("中断")
            )
            .is_err()
        );
        recover(&store)?;
        assert_eq!(store.load()?, old);
        commit(&store, &old, &next, "new", "archive")?;
        assert_eq!(apply_old(&store.load()?)?, old);
        assert_eq!(fs::read_to_string(&data)?, empty.to_string());
        let mut kept = old.clone();
        for (key, value) in [
            ("instances", serde_json::json!({"saved":{}})),
            ("operations", serde_json::json!({"pending":{}})),
            ("engine", serde_json::json!({})),
            ("retiring", serde_json::json!(true)),
        ] {
            let mut used = empty.clone();
            used[key] = value;
            fs::write(&data, used.to_string())?;
            detach_legacy_docker(&store, Some(&receipt), &mut kept, &socket)?;
            assert_eq!(kept, old);
        }
        fs::write(&data, empty.to_string())?;
        fs::write(&config, r#"{"socketPath":"/custom.sock"}"#)?;
        detach_legacy_docker(&store, Some(&receipt), &mut kept, &socket)?;
        assert_eq!(kept, old);
        Ok(())
    }

    fn commit(
        store: &Store,
        original: &Snapshot,
        next: &Snapshot,
        image: &str,
        archive: &str,
    ) -> Result<()> {
        commit_with(
            store,
            original,
            next,
            image,
            archive,
            &uuid::Uuid::new_v4().to_string(),
            false,
            || Ok(()),
        )
    }

    fn recover(store: &Store) -> Result<Option<Receipt>> {
        recover_with(store, None)
    }

    fn candidate(store: &Store, original: &Snapshot, bytes: &[u8]) -> Result<Snapshot> {
        let item = manifest("fixture", "1.0.0", &[]);
        let dir = package(&item)?;
        std::fs::write(dir.path().join(&item.entry), bytes)?;
        Ok(plan::plan(
            store,
            original,
            Change::Apply {
                packages: vec![dir.path().into()],
            },
        )?
        .next)
    }

    #[test]
    fn container_image_keeps_manual_build_until_image_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let first = candidate(&store, &Snapshot::default(), b"official")?;
        commit(&store, &Snapshot::default(), &first, "A", "batch")?;
        let mut manual = candidate(&store, &first, b"manual")?;
        manual.plugins.get_mut("fixture").unwrap().enabled = false;
        store.save(&manual)?;
        let receipt = recover(&store)?;
        assert!(!needs_switch(receipt.as_ref(), "A", "batch")?);
        assert!(needs_switch(receipt.as_ref(), "A", "changed").is_err());
        assert_eq!(store.load()?, manual);
        assert!(needs_switch(receipt.as_ref(), "B", "batch")?);
        let next = candidate(&store, &manual, b"official")?;
        assert!(!next.plugins["fixture"].enabled);
        assert_eq!(builds(&first), builds(&next));
        assert_eq!(candidate(&store, &next, b"official")?, next);
        commit(&store, &manual, &next, "B", "batch")?;
        assert_eq!(recover(&store)?.unwrap().before, builds(&manual));
        std::fs::remove_file(dir.path().join("active-plugins.json"))?;
        assert!(recover(&store).is_err());
        Ok(())
    }

    #[test]
    fn container_image_recovers_only_its_own_uncommitted_switch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let original = candidate(&store, &Snapshot::default(), b"original")?;
        let next = candidate(&store, &original, b"candidate")?;
        let path = dir.path().join("container-switch.json");
        let pending = Pending {
            transaction: "interrupted".into(),
            original: original.clone(),
            candidate: digest(&next)?,
            receipt: None,
        };
        store.save(&original)?;
        write_json(&path, &pending)?;
        store.save(&next)?;
        recover(&store)?;
        assert_eq!(store.load()?, original);
        write_json(&path, &pending)?;
        let manual = candidate(&store, &original, b"manual")?;
        store.save(&manual)?;
        assert!(recover(&store).is_err());
        assert_eq!(store.load()?, manual);
        assert!(path.is_file());
        Ok(())
    }

    #[test]
    fn container_pair_commit_requires_protected_ack_even_if_both_files_exist() -> Result<()> {
        for committed in [false, true] {
            let dir = tempfile::tempdir()?;
            let store = Store::new(dir.path());
            let original = candidate(&store, &Snapshot::default(), b"original")?;
            let next = candidate(&store, &original, b"candidate")?;
            commit(&store, &Snapshot::default(), &original, "image", "batch")?;
            let previous = recover(&store)?.unwrap().transaction;
            let task = uuid::Uuid::new_v4().to_string();
            let result = commit_with(
                &store,
                &original,
                &next,
                "image",
                "batch",
                &task,
                true,
                || {
                    assert_eq!(store.load()?, next);
                    anyhow::bail!("模拟入口与 Agent 在确认前断开")
                },
            );
            assert!(result.is_err());
            let expected = if committed { &task } else { &previous };
            let receipt = recover_with(&store, Some(expected))?.unwrap();
            assert_eq!(&receipt.transaction, expected);
            assert_eq!(
                receipt.source,
                if committed { "fileBundle" } else { "image" }
            );
            assert_eq!(store.load()?, if committed { next } else { original });
            assert!(!dir.path().join("container-switch.json").exists());
        }
        Ok(())
    }

    #[test]
    fn container_image_and_manual_apply_contend_and_recheck_baseline() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let initial = store.load()?;
        let image = candidate(&store, &initial, b"image")?;
        let manual = candidate(&store, &initial, b"manual")?;
        std::thread::scope(|scope| -> Result<()> {
            let lock = payload_write(dir.path())?;
            let (send, recv) = std::sync::mpsc::channel();
            let (resume, wait) = std::sync::mpsc::channel();
            let shared = &store;
            let worker = scope.spawn(move || -> Result<()> {
                send.send(payload_write(shared.state_directory()).is_err())?;
                wait.recv()?;
                let _lock = payload_write(shared.state_directory())?;
                assert!(commit(shared, &initial, &image, "B", "batch").is_err());
                Ok(())
            });
            assert!(recv.recv()?);
            store.save(&manual)?;
            drop(lock);
            resume.send(())?;
            worker.join().unwrap()
        })?;
        assert_eq!(store.load()?, manual);
        assert!(recover(&store)?.is_none());
        Ok(())
    }
}
