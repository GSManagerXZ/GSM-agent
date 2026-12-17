use super::{Inner, Service, find};
use crate::{
    model::Config,
    wire::{Answer, Fault},
};
use gsm_steam_maintenance::{Guard, Scope, Store, protocol::CheckRequest};
use serde_json::json;
use std::path::{Path, PathBuf};
use uuid::Uuid;

fn work_dir(config: &Config) -> Result<PathBuf, Fault> {
    match config.cwd.as_deref() {
        Some(value) => std::path::absolute(Path::new(value)).map_err(Fault::internal),
        None => std::env::current_dir().map_err(Fault::internal),
    }
}

impl Service {
    pub(super) fn steam_allowed<'a>(
        &self,
        id: Option<Uuid>,
        configs: impl IntoIterator<Item = &'a Config>,
    ) -> Result<Guard, Fault> {
        let guard = Store::new(&self.path)
            .lock()
            .map_err(|error| Fault::unavailable(format!("{error:#}")))?;
        if guard.is_empty() {
            return Ok(guard);
        }
        for config in configs {
            let current = work_dir(config)?;
            guard
                .check(id, [current.as_path()])
                .map_err(|error| Fault::unavailable(format!("{error:#}")))?;
        }
        guard
            .check(id, [])
            .map_err(|error| Fault::unavailable(format!("{error:#}")))?;
        Ok(guard)
    }

    pub(super) fn steam_check(&self, request: CheckRequest) -> Answer {
        let inner = self.inner.lock().unwrap();
        let maintenance = Store::new(&self.path);
        let guard = maintenance
            .lock()
            .map_err(|error| Fault::unavailable(format!("{error:#}")))?;
        let lease = guard
            .get(request.task_id)
            .ok_or_else(|| Fault::unavailable("缺少原 Steam 目录占用"))?;
        if let Some(id) = request.instance_id {
            let instance = find(&inner.data, id)?;
            if let Some(mc) = &request.minecraft {
                let config = &instance.config;
                // 没有部署记录的实例只核对运行方式；启动定义完整时才与实例配置逐项比较。
                let mismatch = match mc.launch() {
                    Some((program, args)) => {
                        config.program != program
                            || config.args != args
                            || config.environment_id.flatten() != mc.environment_id
                            || mc.engine_id.is_some()
                    }
                    None => mc.partial() || mc.engine_id.is_some() || mc.environment_id.is_some(),
                };
                if mismatch || json!(config.mode) != mc.mode {
                    return Err(Fault::unavailable(
                        "原生启动定义或 JDK 与 Minecraft 部署回执不符；请核对原实例",
                    ));
                }
            }
            if lease.instance != Some(id)
                || request.revision.as_deref() != Some(&instance.revision.to_string())
                || inner.busy.contains(&id)
                || inner.active.contains_key(&id)
                || instance.state.busy()
                || instance.run.as_ref().is_some_and(|run| run.state.busy())
            {
                return Err(Fault::unavailable(
                    "原生实例配置版本或停止状态未确认；未运行 SteamCMD",
                ));
            }
            let Some(path) = instance.config.cwd.as_deref() else {
                return Err(Fault::unavailable("原生实例没有已记录的绝对工作目录"));
            };
            let target = Scope::capture(Path::new(path)).map_err(Fault::internal)?;
            if !lease.scope.matches_directory(&target) {
                return Err(Fault::unavailable(
                    "原生实例工作目录与本次维护目标身份不一致",
                ));
            }
        }
        reject_shared(&inner, request.instance_id, &lease.scope)?;
        Ok(json!({"safe":true,"minecraftChecked":request.minecraft.is_some()}))
    }
}

pub(super) fn remember_running_directory(inner: &mut Inner, id: Uuid, config: &Config) {
    inner.running_directories.remove(&id);
    if let Ok(actual) =
        work_dir(config).and_then(|path| Scope::capture(&path).map_err(Fault::internal))
    {
        inner.running_directories.insert(id, actual);
    }
}

fn reject_shared(inner: &Inner, target: Option<Uuid>, scope: &Scope) -> Result<(), Fault> {
    for instance in inner
        .data
        .instances
        .values()
        .filter(|item| Some(item.instance_id) != target)
    {
        let location = work_dir(&instance.config)?;
        let other = Scope::capture(&location).map_err(Fault::internal)?;
        if scope.overlaps(&other) {
            return Err(Fault::unavailable("Steam 目标与另一个原生实例工作目录重叠"));
        }
        if instance.state.busy()
            || inner.active.contains_key(&instance.instance_id)
            || inner.busy.contains(&instance.instance_id)
        {
            let running = inner
                .running_directories
                .get(&instance.instance_id)
                .ok_or_else(|| {
                    Fault::unavailable(
                        "无法核实另一原生实例当前运行的工作目录，不能排除与 Steam 目标共享",
                    )
                })?;
            if scope.overlaps(running) {
                return Err(Fault::unavailable("Steam 目标仍被另一个原生运行代次使用"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Instance, Mode, State};

    #[test]
    fn minecraft_lease_blocks_direct_and_scheduled_start_edit_and_delete() {
        use crate::model::{Lifecycle, LifecycleInput, Save};
        use gsm_steam_maintenance::{Lease, protocol::MinecraftCheck};
        use std::sync::{Arc, Barrier};
        for mode in [Mode::Native, Mode::Pty] {
            let root = tempfile::tempdir().unwrap();
            let cwd = root.path().join("game folder");
            std::fs::create_dir(&cwd).unwrap();
            let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
            let id = Uuid::new_v4();
            let task = Uuid::new_v4();
            let config: Config = serde_json::from_value(
                json!({"mode":mode,"program":"fixture","args":["-jar","server.jar"],"cwd":cwd}),
            )
            .unwrap();
            service.inner.lock().unwrap().data.instances.insert(
                id,
                Instance {
                    instance_id: id,
                    name: "fixture".into(),
                    config: config.clone(),
                    revision: 1,
                    state: State::Stopped,
                    run: None,
                    events: Default::default(),
                    event_state: Default::default(),
                    manual_stop_run_id: None,
                },
            );
            let scope = Scope::capture(&cwd).unwrap();
            let barrier = Barrier::new(2);
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    Store::new(root.path())
                        .lock()
                        .unwrap()
                        .claim(Lease {
                            task,
                            instance: Some(id),
                            scope: scope.clone(),
                        })
                        .unwrap();
                    let mut request = CheckRequest {
                        task_id: task,
                        instance_id: Some(id),
                        revision: Some("1".into()),
                        minecraft: Some(MinecraftCheck {
                            mode: json!(mode).as_str().unwrap().into(),
                            program: Some("fixture".into()),
                            args: Some(config.args.clone()),
                            environment_id: None,
                            engine_id: None,
                            folder: None,
                        }),
                    };
                    assert_eq!(
                        service.steam_check(request.clone()).unwrap()["minecraftChecked"],
                        true
                    );
                    request
                        .minecraft
                        .as_mut()
                        .unwrap()
                        .args
                        .as_mut()
                        .unwrap()
                        .clear();
                    assert!(service.steam_check(request).is_err());
                    barrier.wait();
                    barrier.wait();
                    Store::new(root.path())
                        .lock()
                        .unwrap()
                        .release(task, &scope)
                        .unwrap();
                });
                barrier.wait();
                let start = service.lifecycle(
                    Uuid::new_v4().to_string(),
                    Lifecycle::Start,
                    LifecycleInput {
                        instance_id: id,
                        run_id: None,
                        stop_input: None,
                    },
                );
                let scheduled = service.start(id, config.clone());
                let edit = service.save(
                    Save {
                        instance_id: Some(id),
                        create_id: None,
                        name: "edit".into(),
                        config: config.clone(),
                    },
                    true,
                );
                let delete = service.delete(id);
                barrier.wait();
                for result in [start, scheduled.map(|_| json!({})), edit, delete] {
                    assert!(result.unwrap_err().message.contains(&task.to_string()));
                }
            });
            assert!(service.steam_allowed(Some(id), [&config]).is_ok());
        }
    }

    #[test]
    fn standalone_minecraft_check_matches_mode_and_directory_without_launch_definition() {
        use gsm_steam_maintenance::{Lease, protocol::MinecraftCheck};
        use std::sync::Arc;
        for (mode, requested, matches) in [
            (Mode::Native, "native", true),
            (Mode::Pty, "pty", true),
            (Mode::Native, "pty", false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let cwd = root.path().join("game folder");
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&cwd).unwrap();
            std::fs::create_dir(&elsewhere).unwrap();
            let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
            let id = Uuid::new_v4();
            let task = Uuid::new_v4();
            // 实例的程序与参数由使用者自行定义，没有部署记录时不据此拒绝。
            let config: Config = serde_json::from_value(
                json!({"mode":mode,"program":"custom-launcher","args":["--profile","x"],"cwd":cwd}),
            )
            .unwrap();
            let mut inner = service.inner.lock().unwrap();
            inner.data.instances.insert(
                id,
                Instance {
                    instance_id: id,
                    name: "standalone".into(),
                    config,
                    revision: 1,
                    state: State::Stopped,
                    run: None,
                    events: Default::default(),
                    event_state: Default::default(),
                    manual_stop_run_id: None,
                },
            );
            drop(inner);
            let scope = Scope::capture(&cwd).unwrap();
            Store::new(root.path())
                .lock()
                .unwrap()
                .claim(Lease {
                    task,
                    instance: Some(id),
                    scope: scope.clone(),
                })
                .unwrap();
            let mut request = CheckRequest {
                task_id: task,
                instance_id: Some(id),
                revision: Some("1".into()),
                minecraft: Some(MinecraftCheck::mode_only(requested, "mods")),
            };
            assert_eq!(service.steam_check(request.clone()).is_ok(), matches);
            if matches {
                assert_eq!(
                    service.steam_check(request.clone()).unwrap()["minecraftChecked"],
                    true
                );
            }
            // 不完整的启动定义、Engine 或 JDK 标识不能借“无部署记录”跳过核对。
            let mut partial = request.clone();
            partial.minecraft.as_mut().unwrap().program = Some("custom-launcher".into());
            assert!(service.steam_check(partial).is_err());
            let mut with_engine = request.clone();
            with_engine.minecraft.as_mut().unwrap().engine_id = Some("engine".into());
            assert!(service.steam_check(with_engine).is_err());
            // 修订号、停止状态和工作目录照常核对。
            request.revision = Some("2".into());
            assert!(service.steam_check(request.clone()).is_err());
            request.revision = Some("1".into());
            service
                .inner
                .lock()
                .unwrap()
                .data
                .instances
                .get_mut(&id)
                .unwrap()
                .state = State::Running;
            assert!(service.steam_check(request.clone()).is_err());
            {
                let mut inner = service.inner.lock().unwrap();
                let instance = inner.data.instances.get_mut(&id).unwrap();
                instance.state = State::Stopped;
                instance.config.cwd = Some(elsewhere.to_string_lossy().into_owned());
            }
            assert!(service.steam_check(request).is_err());
            Store::new(root.path())
                .lock()
                .unwrap()
                .release(task, &scope)
                .unwrap();
        }
    }

    #[test]
    fn editing_a_live_definition_cannot_hide_its_original_working_directory() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        let draft = root.path().join("draft");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&draft).unwrap();
        let service = Service::open(root.path(), Uuid::new_v4(), false).unwrap();
        let scope = Scope::capture(&original).unwrap();
        let mut inner = service.inner.lock().unwrap();
        let id = Uuid::new_v4();
        let mut config = Config {
            mode: Mode::Native,
            program: "fixture.exe".into(),
            args: vec![],
            cwd: Some(original.to_string_lossy().into_owned()),
            record_logs: false,
            limits: Default::default(),
            cpu_cores: None,
            environment_id: None,
            cols: None,
            rows: None,
            stop_on_stdin_eof: false,
            managed_stdin: None,
        };
        remember_running_directory(&mut inner, id, &config);
        config.cwd = Some(draft.to_string_lossy().into_owned());
        inner.data.instances.insert(
            id,
            Instance {
                instance_id: id,
                name: "fixture".into(),
                config,
                revision: 2,
                state: State::Running,
                run: None,
                events: Default::default(),
                event_state: Default::default(),
                manual_stop_run_id: None,
            },
        );
        assert!(reject_shared(&inner, None, &scope).is_err());
        inner.data.instances.get_mut(&id).unwrap().state = State::Stopped;
        assert!(reject_shared(&inner, None, &scope).is_ok());
    }
}
