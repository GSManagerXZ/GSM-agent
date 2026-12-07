use super::*;
use crate::store::{Installed, Package, write_json};
use gsm_plugin_manifest::Dependency;

async fn offline_change(store: &Store, change: Change) -> Result<Status> {
    let lease = crate::admin::OfflineLease::acquire(store.state_directory())?
        .context("test node lease unavailable")?;
    super::offline_change(&lease, change).await
}

#[tokio::test]
async fn force_stop_preempts_pending_uninstall_without_touching_unrelated_worker() -> Result<()> {
    let state = tempfile::tempdir()?;
    let logs = tempfile::tempdir()?;
    let store = Store::new(state.path());
    #[cfg(target_os = "linux")]
    let node_id = uuid::Uuid::new_v4();
    #[cfg(target_os = "linux")]
    write_json(
        &state.path().join("node-identity.json"),
        &serde_json::json!({"nodeId": node_id.simple().to_string()}),
    )?;
    let log = Log::open(logs.path(), "agent", gsm_runtime_log::Level::Error, 1)?;
    let mut target = manifest("target", "1.0.0", &[]);
    target.default_enabled = Some(false);
    let mut unrelated = manifest("unrelated", "1.0.0", &[]);
    let entry = if cfg!(windows) {
        "worker.exe"
    } else {
        "worker"
    };
    target.entry = entry.into();
    unrelated.entry = entry.into();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lifecycle/fixtures/worker.rs");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let target_dir = package(&target)?;
    let unrelated_dir = package(&unrelated)?;
    for (dir, hanging) in [(&target_dir, true), (&unrelated_dir, false)] {
        let mut build = std::process::Command::new(&rustc);
        build.arg(&fixture).arg("-o").arg(dir.path().join(entry));
        if hanging {
            build.args(["--cfg", "hang_stop"]);
        }
        ensure!(build.status()?.success(), "compile internal Worker fixture");
    }
    offline_change(
        &store,
        Change::Apply {
            packages: vec![
                target_dir.path().to_owned(),
                unrelated_dir.path().to_owned(),
            ],
        },
    )
    .await?;
    let runtime = Runtime::open(state.path(), log.clone()).await?;
    let original_unrelated = runtime
        .status()
        .plugins
        .into_iter()
        .find(|item| item.plugin_id == "unrelated")
        .unwrap()
        .generation
        .unwrap();
    let original_target = runtime
        .status()
        .plugins
        .into_iter()
        .find(|item| item.plugin_id == "target")
        .unwrap();
    assert!(!original_target.enabled && !original_target.ready);
    runtime
        .change(Change::SetEnabled {
            id: "target".into(),
            enabled: true,
        })
        .await?;
    let target_number = runtime
        .status()
        .plugins
        .into_iter()
        .find(|item| item.plugin_id == "target")
        .unwrap()
        .generation
        .unwrap();
    assert!(
        runtime
            .change(Change::ForceStop {
                id: "target".into(),
                generation: original_unrelated
            })
            .await
            .is_err()
    );
    assert_eq!(
        runtime
            .status()
            .plugins
            .iter()
            .find(|item| item.plugin_id == "target")
            .unwrap()
            .generation,
        Some(target_number)
    );

    let target_package = store.load()?.plugins["target"].active.clone();
    #[cfg(target_os = "linux")]
    {
        let worker = store.verify(&target_package)?;
        let marker = worker
            .parent()
            .and_then(Path::parent)
            .context("Worker 守卫目录缺失")?
            .join(format!("worker-{target_number}.running"));
        let identity: serde_json::Value = crate::store::read_json(&marker)?;
        assert_eq!(identity["nodeId"], node_id.to_string());
        assert_eq!(identity["pluginId"], "target");
        assert_eq!(identity["generation"], target_number);
        assert_eq!(identity["packageDigest"], target_package.digest);
        assert_eq!(identity["binarySha256"], target_package.binary_sha256);
        assert!(identity["startTick"].as_u64().is_some_and(|tick| tick > 0));
    }
    let reload = runtime.change(Change::Reload {
        id: "target".into(),
    });
    assert!(
        format!(
            "{:#}",
            reload
                .await
                .err()
                .context("reload overlapped a live Worker")?
        )
        .contains("timed out")
    );
    assert!(store.load()?.plugins["target"].enabled);
    assert!(
        runtime
            .change(Change::SetEnabled {
                id: "target".into(),
                enabled: true
            })
            .await
            .is_err()
    );
    let failed_disable = runtime
        .change(Change::SetEnabled {
            id: "target".into(),
            enabled: false,
        })
        .await;
    assert!(
        format!(
            "{:#}",
            failed_disable
                .err()
                .context("ordinary disabling unexpectedly succeeded")?
        )
        .contains("timed out")
    );
    assert!(!store.load()?.plugins["target"].enabled);
    let blocked = runtime
        .status()
        .plugins
        .into_iter()
        .find(|item| item.plugin_id == "target")
        .unwrap();
    assert_eq!(blocked.stopping_generations, [target_number]);
    assert!(blocked.problem.is_some() && !blocked.ready);
    assert!(
        runtime
            .change(Change::SetEnabled {
                id: "target".into(),
                enabled: true
            })
            .await
            .is_err()
    );
    runtime
        .change(Change::ForceStop {
            id: "target".into(),
            generation: target_number,
        })
        .await?;
    assert!(store.verify(&target_package)?.is_file());
    runtime
        .change(Change::SetEnabled {
            id: "target".into(),
            enabled: true,
        })
        .await?;
    let target_number = runtime
        .status()
        .plugins
        .into_iter()
        .find(|item| item.plugin_id == "target")
        .unwrap()
        .generation
        .unwrap();
    let another_caller = runtime.clone();
    let uninstall = tokio::spawn(async move {
        another_caller
            .change(Change::Uninstall {
                id: "target".into(),
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let item = runtime
                .status()
                .plugins
                .into_iter()
                .find(|item| item.plugin_id == "target")
                .unwrap();
            if item.uninstall_pending {
                assert!(!item.ready && !item.enabled && item.generation.is_none());
                assert_eq!(item.stopping_generations, [target_number]);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(store.verify(&target_package)?.is_file());
    tokio::time::timeout(
        Duration::from_secs(2),
        runtime.change(Change::ForceStop {
            id: "target".into(),
            generation: target_number,
        }),
    )
    .await??;
    assert!(
        uninstall
            .await??
            .plugins
            .iter()
            .all(|item| item.plugin_id != "target")
    );
    assert!(store.verify(&target_package).is_err());
    assert_eq!(
        runtime.status().plugins[0].generation,
        Some(original_unrelated)
    );
    runtime.shutdown().await?;

    let reopened = Runtime::open(state.path(), log).await?;
    assert_eq!(reopened.status().plugins.len(), 1);
    assert!(reopened.status().plugins[0].generation.unwrap() > target_number);
    assert!(
        reopened
            .change(Change::ForceStop {
                id: "unrelated".into(),
                generation: original_unrelated
            })
            .await
            .is_err()
    );
    assert!(reopened.status().plugins[0].ready);
    reopened.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn default_reload_waits_for_exit_and_can_recover_after_invalid_config() -> Result<()> {
    let home = tempfile::tempdir()?;
    let store = Store::new(home.path());
    let mut fixture_manifest = manifest("configured", "1.0.0", &[]);
    if cfg!(windows) {
        fixture_manifest.entry = "worker.exe".into();
    }
    let fixture = package(&fixture_manifest)?;
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    ensure!(
        std::process::Command::new(rustc)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lifecycle/fixtures/worker.rs"))
            .args(["--cfg", "reload_config", "-o"])
            .arg(fixture.path().join(&fixture_manifest.entry))
            .status()?
            .success(),
        "compile configuration Worker fixture"
    );
    let config = store.plugin_config_path("configured");
    std::fs::create_dir(config.parent().unwrap())?;
    std::fs::write(&config, "true")?;
    offline_change(
        &store,
        Change::Apply {
            packages: vec![fixture.path().to_owned()],
        },
    )
    .await?;
    let log = Log::open(home.path(), "agent", gsm_runtime_log::Level::Error, 1)?;
    let runtime = Runtime::open(home.path(), log).await?;
    let snapshot = runtime.snapshot();
    let first = runtime.status().plugins.remove(0);
    assert!(first.ready && !first.custom_reload);
    assert_eq!(first.config_path.as_ref(), Some(&config));
    let reload = || {
        runtime.change(Change::Reload {
            id: "configured".into(),
        })
    };

    // 新 Worker 会以独占创建确认前一代已完成退出前的清理。
    let next = reload().await?.plugins.remove(0);
    assert!(next.ready && next.generation > first.generation);
    assert_eq!(runtime.snapshot(), snapshot);
    std::fs::write(&config, "false")?;
    assert!(runtime.status().plugins[0].ready);
    let error = reload().await.err().context("invalid config activated")?;
    assert!(format!("{error:#}").contains("test config rejected"));
    let failed = runtime.status().plugins.remove(0);
    assert!(failed.enabled && !failed.ready && failed.stopping_generations.is_empty());
    assert_eq!(runtime.snapshot(), snapshot);

    std::fs::write(&config, "true")?;
    assert!(reload().await?.plugins[0].generation > next.generation);
    use super::plugin_config::{ConfigMode, ConfigOutcome};
    let read = || runtime.read_plugin_config("boot", "configured");
    let save = |revision: String, text: &str| {
        runtime.save_plugin_config("boot".into(), "configured".into(), revision, text.into())
    };
    let before = read().await?;
    let running = runtime.status().plugins[0].generation;
    assert_eq!(before.mode, ConfigMode::RestartWorker);
    let rejected = save(before.revision.clone(), "false").await?;
    assert_eq!(rejected.outcome, ConfigOutcome::Restored);
    assert_eq!(read().await?.json_text, "true");
    assert!(runtime.status().plugins[0].generation > running);
    assert!(save(before.revision, "true").await.is_err());
    runtime
        .change(Change::SetEnabled {
            id: "configured".into(),
            enabled: false,
        })
        .await?;
    assert!(reload().await.is_err());
    assert!(!runtime.status().plugins[0].enabled);
    let disabled = read().await?;
    assert_eq!(disabled.mode, ConfigMode::SaveOnly);
    std::fs::write(&config, " false ")?;
    assert!(save(disabled.revision, "null").await.is_err());
    let disabled = read().await?;
    assert!(save(disabled.revision.clone(), "{").await.is_err());
    assert_eq!(
        save(disabled.revision, "true").await?.outcome,
        ConfigOutcome::Saved
    );
    assert_eq!(read().await?.json_text, "true");
    assert!(!runtime.status().plugins[0].enabled);
    runtime
        .change(Change::Uninstall {
            id: "configured".into(),
        })
        .await?;
    assert!(read().await.is_err());
    assert_eq!(std::fs::read_to_string(config)?, "true");
    runtime.shutdown().await?;
    Ok(())
}

fn manifest(id: &str, version: &str, dependencies: &[(&str, Option<&str>)]) -> Manifest {
    Manifest {
        plugin_id: id.into(),
        version: version.into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        entry: "worker".into(),
        ipc_major: gsm_plugin_sdk::IPC_MAJOR,
        dependencies: dependencies
            .iter()
            .map(|(id, requirement)| Dependency {
                id: (*id).into(),
                version_requirement: requirement.map(str::to_owned),
            })
            .collect(),
        ..Manifest::default()
    }
}

fn graph_item(manifest: &Manifest, enabled: bool) -> (&str, dependencies::Item<'_>) {
    (
        &manifest.plugin_id,
        dependencies::Item {
            manifest,
            enabled,
            uninstall_pending: false,
        },
    )
}

#[test]
fn topology_enforces_missing_disabled_versions_and_transitive_readiness() -> Result<()> {
    let a = manifest("a", "1.0.0", &[("b", None)]);
    let b = manifest("b", "1.0.0", &[("c", Some(">=1.0.0, <2.0.0"))]);
    let c = manifest("c", "1.1.0", &[]);
    let mut graph = BTreeMap::from([graph_item(&a, true), graph_item(&b, true)]);
    let dependency_error = |graph: &dependencies::Graph<'_>, kind, dep: &str| {
        let error = dependencies::validate(graph).unwrap_err();
        let error = error.downcast_ref::<DependencyError>().unwrap();
        assert_eq!(error.kind, kind);
        assert_eq!(error.dependency_id, dep);
    };
    graph.insert("c", graph_item(&c, false).1);
    dependency_error(&graph, DependencyErrorKind::Disabled, "c");
    graph.remove("c");
    dependency_error(&graph, DependencyErrorKind::Missing, "c");
    let incompatible = manifest("c", "2.0.0", &[]);
    graph.insert("c", graph_item(&incompatible, true).1);
    dependency_error(&graph, DependencyErrorKind::VersionMismatch, "c");
    graph.insert("c", graph_item(&c, true).1);
    dependencies::validate(&graph)?;
    let (order, unresolved) = dependencies::topology(&graph);
    assert!(unresolved.is_empty());
    assert_eq!(order, ["c", "b", "a"]);
    assert!(ready_ids(&graph, &order, |id| id != "c").is_empty());
    assert_eq!(
        ready_ids(&graph, &order, |_| true),
        BTreeSet::from(["a", "b", "c"])
    );
    let blocked = dependencies::reject_reverse(&graph, "c", false).unwrap_err();
    assert_eq!(
        blocked.downcast_ref::<DependencyError>().unwrap().blockers,
        ["a", "b"]
    );
    graph.get_mut("a").unwrap().enabled = false;
    graph.get_mut("b").unwrap().enabled = false;
    dependencies::reject_reverse(&graph, "c", false)?;
    let blocked = dependencies::reject_reverse(&graph, "c", true).unwrap_err();
    assert_eq!(
        blocked.downcast_ref::<DependencyError>().unwrap().blockers,
        ["a", "b"]
    );
    Ok(())
}

#[test]
fn cycle_reports_actual_member_and_leaves_independent_recovery_order() {
    let a = manifest("a", "1.0.0", &[("b", None)]);
    let b = manifest("b", "1.0.0", &[("c", None)]);
    let c = manifest("c", "1.0.0", &[("b", None)]);
    let d = manifest("d", "1.0.0", &[]);
    let graph = BTreeMap::from([
        graph_item(&a, true),
        graph_item(&b, true),
        graph_item(&c, true),
        graph_item(&d, true),
    ]);
    assert_eq!(
        dependencies::topology(&graph),
        (vec!["d"], BTreeSet::from(["a", "b", "c"]))
    );
    let err = dependencies::validate(&graph).unwrap_err();
    let err = err.downcast_ref::<DependencyError>().unwrap();
    assert_eq!(err.kind, DependencyErrorKind::Cycle);
    assert!(matches!(err.plugin_id.as_str(), "b" | "c"));
}

fn package(manifest: &Manifest) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    write_json(&dir.path().join("plugin.json"), manifest)?;
    std::fs::write(
        dir.path().join(&manifest.entry),
        b"unit fixture; replaced before launch",
    )?;
    Ok(dir)
}

#[tokio::test]
async fn offline_upgrade_rollback_and_retry_preserve_disabled_intent() -> Result<()> {
    let state = tempfile::tempdir()?;
    let store = Store::new(state.path());
    let mut m = manifest("a", "1.0.0", &[]);
    m.default_enabled = Some(false);
    let first = package(&m)?;
    let apply = |pkg: &tempfile::TempDir| {
        offline_change(
            &store,
            Change::Apply {
                packages: vec![pkg.path().to_owned()],
            },
        )
    };
    assert!(!apply(&first).await?.plugins[0].enabled);
    m.default_enabled = Some(true);
    m.version = "1.1.0".into();
    let second = package(&m)?;
    assert!(!apply(&second).await?.plugins[0].enabled);
    let rolled = offline_change(&store, Change::Rollback { id: "a".into() }).await?;
    assert_eq!(rolled.plugins[0].plugin_version, "1.0.0");
    assert!(!rolled.plugins[0].enabled);
    let first_number = store.next_generation()?;
    let guard = store.guard_worker("a", first_number)?;
    let active = store.load()?.plugins["a"].active.clone();
    let uninstall = || offline_change(&store, Change::Uninstall { id: "a".into() });
    assert!(uninstall().await.is_err());
    let pending = store.load()?;
    assert!(pending.plugins["a"].uninstall_pending);
    assert!(!pending.plugins["a"].enabled);
    assert!(store.verify(&active)?.is_file());
    assert!(apply(&second).await.is_err());
    assert!(Store::new(state.path()).next_generation()? > first_number);
    guard.confirm_exit()?;
    assert!(uninstall().await?.plugins.is_empty());
    assert!(store.verify(&active).is_err());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn offline_pending_uninstall_checks_live_historical_image_and_preserves_other_plugins()
-> Result<()> {
    use std::{fs, process::Stdio};
    use tokio::process::Command;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let state = tempfile::tempdir()?;
    let store = Store::new(state.path());
    let root = std::env::var_os("SystemRoot").context("SystemRoot missing")?;
    let cmd = Path::new(&root).join("System32/cmd.exe");
    let mut m = manifest("target", "1.0.0", &[]);
    m.default_enabled = Some(false);
    m.entry = "worker.exe".into();
    let mut versions = Vec::new();
    for version in ["1.0.0", "1.1.0", "1.2.0"] {
        m.version = version.into();
        let source = package(&m)?;
        fs::copy(&cmd, source.path().join(&m.entry))?;
        offline_change(
            &store,
            Change::Apply {
                packages: vec![source.path().to_owned()],
            },
        )
        .await?;
        versions.push(store.load()?.plugins["target"].active.clone());
    }
    m.plugin_id = "unrelated".into();
    let unrelated = package(&m)?;
    offline_change(
        &store,
        Change::Apply {
            packages: vec![unrelated.path().to_owned()],
        },
    )
    .await?;
    let historical = store.verify(&versions[0])?;
    let number = store.next_generation()?;
    let _legacy_guard = store.guard_worker("target", number)?;
    let marker = historical
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("worker-{number}.running"));
    let mut child = Command::new(&historical)
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/d", "/q", "/k"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let uninstall = || {
        offline_change(
            &store,
            Change::Uninstall {
                id: "target".into(),
            },
        )
    };
    assert!(uninstall().await.is_err());
    let before = store.load()?;
    assert!(before.plugins["target"].uninstall_pending);
    let error = uninstall()
        .await
        .err()
        .context("live historical Worker was not protected")?;
    assert!(format!("{error:#}").contains("保留映像已退出"));
    assert!(child.try_wait()?.is_none());
    assert!(marker.is_file());
    assert_eq!(store.load()?, before);
    for version in &versions {
        store.verify(version)?;
    }
    child.kill().await?;

    // 历史目录还在但缺少载荷时，不能把没有检查到文件当成退出证明。
    fs::remove_file(&historical)?;
    assert!(uninstall().await.is_err());
    assert!(marker.is_file());
    assert_eq!(store.load()?, before);
    fs::copy(&cmd, &historical)?;
    assert_eq!(uninstall().await?.plugins.len(), 1);
    assert_eq!(
        store.load()?.plugins["unrelated"],
        before.plugins["unrelated"]
    );
    assert!(!marker.exists());
    for version in &versions {
        assert!(store.verify(version).is_err());
    }
    Ok(())
}

#[test]
fn prospective_framework_preflight_combines_packages_without_mutating_state() -> Result<()> {
    let state = tempfile::tempdir()?;
    let store = Store::new(state.path());
    let mut a = manifest("a", "1.0.0", &[("b", Some("^2"))]);
    a.agent_version_requirement = Some(">=0".into());
    let b = manifest("b", "2.0.0", &[]);
    let a_dir = package(&a)?;
    let b_dir = package(&b)?;
    let paths = [a_dir.path().to_owned(), b_dir.path().to_owned()];
    preflight(&store, Snapshot::default(), &paths)?;
    assert!(
        preflight(&store, Snapshot::default(), &paths[..1])
            .unwrap_err()
            .downcast_ref::<DependencyError>()
            .is_some()
    );
    assert_eq!(state.path().read_dir()?.count(), 0);
    let incompatible = Manifest {
        agent_version_requirement: Some(">=99".into()),
        ..b
    };
    let sha = "0".repeat(64);
    let digest = crate::store::package_digest(&incompatible, &sha)?;
    let snapshot = Snapshot {
        plugins: BTreeMap::from([(
            "b".into(),
            Installed {
                active: Package {
                    manifest: incompatible,
                    digest,
                    binary_sha256: sha,
                },
                previous: None,
                enabled: true,
                uninstall_pending: false,
            },
        )]),
    };
    assert!(
        preflight(&store, snapshot.clone(), &[])
            .unwrap_err()
            .downcast_ref::<gsm_plugin_manifest::CompatibilityError>()
            .is_some()
    );
    preflight(&store, snapshot, &paths[1..])?;
    Ok(())
}
