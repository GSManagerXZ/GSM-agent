use super::*;
use crate::events::{
    AutoStartPolicy, CrashCondition, CrashRestartPolicy, EventPolicy, EventRuntimeState,
};
use crate::model::Mode;
use gsm_plugin_sdk::CallCode;

/// 策略允许的最短重启延迟；所有断言窗口都相对它推算。
#[cfg(target_os = "linux")]
const DELAY: Duration = Duration::from_secs(1);
/// 被测对象是延迟本身：窗口完整覆盖延迟之后仍无变化，才说明没有调度发生。
#[cfg(target_os = "linux")]
const WINDOW: Duration = Duration::from_millis(1500);

fn command(mode: Mode, program: &str, args: &[&str]) -> model::Config {
    model::Config {
        mode,
        program: program.into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
        record_logs: false,
        limits: Default::default(),
        cpu_cores: None,
        environment_id: None,
        cols: None,
        rows: None,
        stop_on_stdin_eof: false,
        managed_stdin: None,
    }
}

fn shell(mode: Mode, script: &str) -> model::Config {
    command(mode, "/bin/sh", &["-c", script])
}

fn crash_policy(condition: CrashCondition, max_retries: u32) -> EventPolicy {
    EventPolicy {
        crash_restart: CrashRestartPolicy {
            enabled: true,
            condition,
            delay_seconds: 1,
            max_retries,
            stable_window_seconds: 60,
        },
        auto_start: AutoStartPolicy::default(),
    }
}

fn create(service: &Service, config: model::Config, events: EventPolicy) -> Uuid {
    let saved = service
        .save(
            Save {
                instance_id: None,
                create_id: None,
                name: "events".into(),
                config,
            },
            true,
        )
        .unwrap();
    let id = Uuid::parse_str(saved["instanceId"].as_str().unwrap()).unwrap();
    service
        .save_events(EventsSaveInput {
            instance_id: id,
            events,
            reset_circuit: false,
        })
        .unwrap();
    id
}

fn current(service: &Service, id: Uuid) -> Instance {
    service.inner.lock().unwrap().data.instances[&id].clone()
}

#[test]
fn quota_blocks_native_and_pty_launch_boot_and_crash_without_changing_events() {
    for mode in [Mode::Native, Mode::Pty] {
        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let mut policy = crash_policy(CrashCondition::Always, 3);
        policy.auto_start.enabled = true;
        let config = command(mode, "missing-quota-fixture", &[]);
        let id = create(&service, config.clone(), policy.clone());
        let _db = crate::storage_gate::fixture(root.path(), id);
        assert!(
            service
                .start(id, config.clone())
                .unwrap_err()
                .message
                .contains("磁盘用量超限")
        );
        let epoch = service.inner.lock().unwrap().schedule_epochs[&id];
        service.auto_start(id, epoch, Duration::ZERO);
        let before = current(&service, id);
        assert!(before.run.is_none());
        assert!(
            before
                .event_state
                .last_event
                .unwrap()
                .message
                .contains("磁盘用量超限")
        );
        let mut run = Run::starting(&config);
        run.state = State::Exited;
        service
            .inner
            .lock()
            .unwrap()
            .data
            .update_run(id, run.clone());
        service.crash_restart(id, run.clone(), epoch, 1, Duration::ZERO);
        let after = current(&service, id);
        assert_eq!(after.run.unwrap().run_id, run.run_id);
        assert!(
            after
                .event_state
                .last_event
                .unwrap()
                .message
                .contains("磁盘用量超限")
        );
        assert_eq!(after.events, policy);
    }
}

fn invoke(service: &Arc<Service>, action: &str, input: Value) -> Answer {
    service.dispatch(
        Command::Invoke {
            action: action.into(),
            input,
            task_id: None,
        },
        true,
    )
}

#[cfg(target_os = "linux")]
fn forever(mode: Mode) -> model::Config {
    shell(mode, "while :; do sleep 1; done")
}

#[cfg(target_os = "linux")]
fn sleeper(mode: Mode) -> model::Config {
    command(mode, "/bin/sleep", &["30"])
}

#[cfg(target_os = "linux")]
fn auto_start(delay_seconds: u32) -> EventPolicy {
    EventPolicy {
        crash_restart: CrashRestartPolicy::default(),
        auto_start: AutoStartPolicy {
            enabled: true,
            delay_seconds,
        },
    }
}

#[cfg(target_os = "linux")]
fn open() -> (tempfile::TempDir, Arc<Service>) {
    let root = tempfile::tempdir().unwrap();
    let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
    (root, service)
}

#[cfg(target_os = "linux")]
fn control(
    service: &Arc<Service>,
    key: &str,
    kind: Lifecycle,
    id: Uuid,
    run_id: Option<Uuid>,
    stop_input: Option<&str>,
) -> Value {
    service
        .lifecycle(
            key.into(),
            kind,
            LifecycleInput {
                instance_id: id,
                run_id,
                stop_input: stop_input.map(str::to_owned),
            },
        )
        .unwrap()
}

#[cfg(target_os = "linux")]
fn start(service: &Arc<Service>, key: &str, id: Uuid) -> Value {
    control(service, key, Lifecycle::Start, id, None, None)
}

#[cfg(target_os = "linux")]
fn stop(
    service: &Arc<Service>,
    key: &str,
    kind: Lifecycle,
    id: Uuid,
    run_id: Uuid,
    stop_input: Option<&str>,
) -> Value {
    control(service, key, kind, id, Some(run_id), stop_input)
}

#[cfg(target_os = "linux")]
fn runs(service: &Service, id: Uuid) -> Vec<Run> {
    service
        .inner
        .lock()
        .unwrap()
        .data
        .runs
        .get(&id)
        .cloned()
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn run_of(reply: &Value) -> Uuid {
    Uuid::parse_str(reply["run"]["runId"].as_str().unwrap()).unwrap()
}

/// 轮询到条件成立；超出时限立即失败，不用固定睡眠等待并发线程。
#[cfg(target_os = "linux")]
fn eventually(limit: Duration, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !condition() {
        assert!(Instant::now() < deadline, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn boot(service: &Arc<Service>, boot_id: &str) -> Answer {
    service.dispatch(
        Command::AgentBoot {
            boot_id: boot_id.into(),
        },
        true,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn container_game_identity_cannot_read_runner_state() -> Result<()> {
    use std::fs::{self, File};
    use std::os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    };
    if unsafe { libc::geteuid() } == 0 {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770))?;
        std::os::unix::fs::chown(dir.path(), Some(30124), Some(30123))?;
        let binary = File::open(std::env::current_exe()?)?;
        let mut child = std::process::Command::new(format!("/proc/self/fd/{}", binary.as_raw_fd()));
        child
            .current_dir(dir.path())
            .env("GSM_GAME_UID", "30125")
            .env("GSM_CONTAINER_BOOT", "test")
            .env_remove("GSM_CONTAINER_JDK_ROOT")
            .env("GSM_IDENTITY_TEST", "1")
            .args([
                "--exact",
                "service::event_tests::container_game_identity_cannot_read_runner_state",
            ]);
        unsafe {
            child.pre_exec(|| {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setgid(30123) != 0
                    || libc::setresuid(30125, 30124, 30124) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        assert!(child.status()?.success());
        for name in ["native", "pty"] {
            assert_eq!(fs::read_to_string(dir.path().join(name))?.trim(), "30125");
        }
    } else if std::env::var_os("GSM_IDENTITY_TEST").is_some() {
        gsm_pty_runtime::container::verify_runner()?;
        fs::create_dir("state")?;
        fs::set_permissions("state", fs::Permissions::from_mode(0o700))?;
        fs::write("state/identity", "private")?;
        let state = Path::new("/proc/self/cwd/state");
        let service = Arc::new(Service::open(state, Uuid::new_v4(), false)?);
        let mut stopped = sleeper(Mode::Native);
        stopped.cwd = Some("/proc/self/cwd".into());
        let stopped = create(&service, stopped, auto_start(0));
        let run = run_of(&start(&service, "start-before-stop", stopped));
        stop(
            &service,
            "manual-stop",
            Lifecycle::StopGracefully,
            stopped,
            run,
            None,
        );
        let mut running = sleeper(Mode::Native);
        running.cwd = Some("/proc/self/cwd".into());
        let running = create(&service, running, auto_start(0));
        let first = run_of(&start(&service, "start-before-rebuild", running));
        service.container_stop()?;
        drop(service);
        let service = Arc::new(Service::open(state, Uuid::new_v4(), false)?);
        assert_eq!(boot(&service, "new-container").unwrap()["scheduled"], 1);
        assert_eq!(boot(&service, "new-container").unwrap()["triggered"], false);
        eventually(
            Duration::from_secs(4),
            "重建只恢复此前运行的自启实例",
            || current(&service, running).state == State::Running,
        );
        let second = current(&service, running).run.unwrap().run_id;
        assert_ne!(first, second);
        stop(
            &service,
            "stop-after-rebuild",
            Lifecycle::StopGracefully,
            running,
            second,
            None,
        );
        assert_eq!(current(&service, stopped).run.unwrap().run_id, run);
        let locks = gsm_java_home::root(state);
        fs::create_dir(&locks)?;
        let (unused, home) = jdk::tests::fixture(state);
        service.jdk_guard(Some(unused)).unwrap();
        assert!(!home.exists());
        assert!(locks.join(".azul-21-ga.lock").is_file());
        let (jdk, home) = jdk::tests::fixture(state);
        assert_eq!(home.parent().unwrap(), Path::new("/proc/self/cwd/java-v1"));
        for (mode, name) in [(Mode::Native, "native"), (Mode::Pty, "pty")] {
            let mut config = shell(
                mode,
                &format!(
                    "test ! -r state/identity && test ! -w state && test ! -w java-v1 && test ! -w \"$JAVA_HOME/bin/java\" && test \"$(command -v java)\" = \"$JAVA_HOME/bin/java\" && java > {name}"
                ),
            );
            config.environment_id = Some(Some(jdk));
            config.cwd = Some("/proc/self/cwd".into());
            let id = create(&service, config, EventPolicy::default());
            assert!(
                service
                    .jdk_guard(Some(jdk))
                    .unwrap_err()
                    .message
                    .starts_with("[JDK_BOUND]")
            );
            start(&service, name, id);
            eventually(
                Duration::from_secs(4),
                "核实实际游戏进程退出",
                || !current(&service, id).state.busy(),
            );
            assert_eq!(current(&service, id).run.unwrap().exit_code, Some(0));
        }
        assert_eq!(unsafe { libc::geteuid() }, 30124);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn container_stop_never_claims_a_timeout_as_success() {
    let (root, service) = open();
    let id = create(
        &service,
        shell(
            Mode::Native,
            "trap '' INT; echo ready > ready; exec sleep 30",
        ),
        EventPolicy::default(),
    );
    let run = run_of(&start(&service, "ignore-interrupt", id));
    eventually(
        Duration::from_secs(3),
        "安装忽略信号的夹具",
        || root.path().join("ready").exists(),
    );
    let result = service.container_stop();
    let instance = current(&service, id);
    // 只在断言前清理测试夹具；生产停机路径不能偷偷改为强停。
    if let Some(process) = service.inner.lock().unwrap().active.get(&id) {
        process.lock().unwrap().force_stop();
    }
    eventually(Duration::from_secs(3), "清理超时夹具", || {
        !current(&service, id).state.busy()
    });
    assert!(result.unwrap_err().to_string().contains(&run.to_string()));
    assert_eq!(instance.state, State::Unknown);
    assert_eq!(instance.run.unwrap().run_id, run);
}

#[cfg(target_os = "linux")]
#[test]
fn container_stop_drains_native_and_pty_and_blocks_delayed_launch() {
    let (root, service) = open();
    let delayed = create(&service, sleeper(Mode::Native), auto_start(1));
    boot(&service, "container-one").unwrap();
    let mut targets = vec![];
    for (mode, name) in [(Mode::Native, "native"), (Mode::Pty, "pty")] {
        let script = format!(
            "trap 'echo saved > {name}.save; exit 0' INT; echo ready > {name}.ready; while :; do sleep 0.05; done"
        );
        let id = create(&service, shell(mode, &script), EventPolicy::default());
        let run = run_of(&start(&service, name, id));
        targets.push((id, run, name));
    }
    eventually(
        Duration::from_secs(3),
        "游戏已安装退出处理器",
        || {
            targets
                .iter()
                .all(|(_, _, name)| root.path().join(format!("{name}.ready")).exists())
        },
    );
    service.container_stop().unwrap();
    let data = store::read_data(root.path()).unwrap();
    for (id, run, name) in targets {
        assert_eq!(
            std::fs::read_to_string(root.path().join(format!("{name}.save"))).unwrap(),
            "saved\n"
        );
        let item = &data.instances[&id];
        assert_eq!(item.run.as_ref().unwrap().run_id, run);
        assert_eq!(item.state, State::Stopped);
        assert!(item.manual_stop_run_id.is_none());
    }
    std::thread::sleep(WINDOW);
    assert!(runs(&service, delayed).is_empty());
    assert!(boot(&service, "container-two").is_err());
}

#[cfg(target_os = "linux")]
fn pending_restart(service: &Service, id: Uuid) -> bool {
    current(service, id)
        .event_state
        .pending_restart_at_ms
        .is_some()
}

#[cfg(target_os = "linux")]
fn assert_circuit_open(service: &Service, id: Uuid, retries: u32, exit_code: i64) {
    let instance = current(service, id);
    assert_eq!(instance.state, State::Exited);
    assert_eq!(instance.event_state.crash_retries, retries);
    assert!(instance.event_state.circuit_open);
    assert_eq!(instance.event_state.pending_restart_at_ms, None);
    let reason = instance.event_state.circuit_reason.clone().unwrap();
    assert!(reason.contains(&retries.to_string()), "{reason}");
    let last = instance.event_state.last_event.clone().unwrap();
    assert_eq!(
        (
            last.kind.as_str(),
            last.outcome.as_str(),
            last.attempt,
            last.exit_code,
            last.message.as_str(),
        ),
        (
            "crash_restart",
            "circuit_open",
            Some(retries),
            Some(exit_code),
            reason.as_str(),
        )
    );
    let history = runs(service, id);
    assert_eq!(history.len(), retries as usize + 1);
    assert!(history.iter().all(|run| run.exit_code == Some(exit_code)));
    assert!(
        history
            .windows(2)
            .all(|pair| pair[0].run_id != pair[1].run_id),
        "每次重启都是新的运行代次"
    );
    let stored = store::read_data(&service.path).unwrap();
    assert_eq!(stored.instances[&id].event_state, instance.event_state);
    assert_eq!(stored.runs[&id].len(), history.len());
}

#[test]
fn event_actions_validate_persist_and_reset_the_circuit() {
    let root = tempfile::tempdir().unwrap();
    let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
    let policy = crash_policy(CrashCondition::Always, 3);
    let id = create(&service, shell(Mode::Native, "exit 0"), policy.clone());
    let read = invoke(&service, "instance.events.get", json!({"instanceId": id})).unwrap();
    assert_eq!(
        read,
        json!({
            "instanceId": id,
            "events": serde_json::to_value(&policy).unwrap(),
            "eventState": EventRuntimeState::default(),
        })
    );
    let limited = EventRuntimeState {
        crash_retries: 3,
        circuit_open: true,
        circuit_reason: Some("limit".into()),
        pending_restart_at_ms: Some(5),
        last_event: None,
    };
    service
        .inner
        .lock()
        .unwrap()
        .data
        .instances
        .get_mut(&id)
        .unwrap()
        .event_state = limited.clone();
    // 越界策略或未知字段被拒绝，已保存的策略与运行状态不变。
    let mut invalid = crash_policy(CrashCondition::Always, 21);
    invalid.crash_restart.stable_window_seconds = 9;
    for bad in [
        json!({"instanceId": id, "events": invalid}),
        json!({"instanceId": id, "events": {"crashRestart": {"typo": true}}}),
        json!({"instanceId": id, "events": policy, "resetCircuit": true, "extra": 1}),
    ] {
        assert!(matches!(
            invoke(&service, "instance.events.save", bad)
                .unwrap_err()
                .code,
            CallCode::InvalidArgument
        ));
    }
    let unchanged = invoke(&service, "instance.events.get", json!({"instanceId": id})).unwrap();
    assert_eq!(unchanged["events"], serde_json::to_value(&policy).unwrap());
    assert_eq!(
        unchanged["eventState"],
        serde_json::to_value(&limited).unwrap()
    );
    // 不复位：保留累计次数与熔断，只作废待执行调度。
    let fresh = crash_policy(CrashCondition::OnFailure, 1);
    let kept = invoke(
        &service,
        "instance.events.save",
        json!({"instanceId": id, "events": fresh}),
    )
    .unwrap();
    let mut expected = limited.clone();
    expected.pending_restart_at_ms = None;
    assert_eq!(kept["eventState"], serde_json::to_value(&expected).unwrap());
    // 复位：累计次数与熔断清零。
    let reset = invoke(
        &service,
        "instance.events.save",
        json!({"instanceId": id, "events": fresh, "resetCircuit": true}),
    )
    .unwrap();
    assert_eq!(
        reset,
        json!({
            "instanceId": id,
            "events": serde_json::to_value(&fresh).unwrap(),
            "eventState": EventRuntimeState::default(),
        })
    );
    let stored = store::read_data(root.path()).unwrap();
    assert_eq!(stored.instances[&id].events, fresh);
    assert_eq!(
        stored.instances[&id].event_state,
        EventRuntimeState::default()
    );
    assert!(matches!(
        invoke(
            &service,
            "instance.events.get",
            json!({"instanceId": Uuid::new_v4()})
        )
        .unwrap_err()
        .code,
        CallCode::NotFound
    ));
    #[cfg(target_os = "linux")]
    assert_eq!(
        store::read_data(root.path()).unwrap().last_host_boot_id,
        crate::events::current_host_boot_id()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn native_abnormal_exit_restarts_until_the_circuit_opens_and_manual_start_resets_it() {
    let (_root, service) = open();
    let id = create(
        &service,
        shell(Mode::Native, "exit 3"),
        crash_policy(CrashCondition::OnFailure, 2),
    );
    let first = run_of(&start(&service, "events-start", id));
    eventually(
        Duration::from_secs(10),
        "两次自动重启后熔断",
        || current(&service, id).event_state.circuit_open,
    );
    assert_circuit_open(&service, id, 2, 3);
    assert_eq!(runs(&service, id)[0].run_id, first);
    // 熔断后不再自动拉起。
    std::thread::sleep(WINDOW);
    assert_circuit_open(&service, id, 2, 3);

    // 手动启动复位熔断与累计次数，并清除停止抑制。
    start(&service, "events-start-again", id);
    let reset = current(&service, id);
    assert!(!reset.event_state.circuit_open);
    assert_eq!(reset.event_state.crash_retries, 0);
    assert_eq!(reset.event_state.circuit_reason, None);
    assert_eq!(reset.manual_stop_run_id, None);
    eventually(
        Duration::from_secs(5),
        "复位后从第 1 次重新计数",
        || {
            current(&service, id)
                .event_state
                .last_event
                .as_ref()
                .is_some_and(|event| event.outcome == "restarted" && event.attempt == Some(1))
        },
    );
    let restarted = current(&service, id);
    assert_eq!(restarted.event_state.crash_retries, 1);
    let last = restarted.event_state.last_event.unwrap();
    assert_eq!((last.exit_code, last.signal), (Some(3), None));
    // 关闭策略会作废待执行的下一次重启，测试也不遗留后台重启。
    service
        .save_events(EventsSaveInput {
            instance_id: id,
            events: EventPolicy::default(),
            reset_circuit: false,
        })
        .unwrap();
    std::thread::sleep(WINDOW);
    assert_eq!(
        runs(&service, id).len(),
        5,
        "首次 3 代，复位后再启动并重启 1 代"
    );
    assert_eq!(current(&service, id).state, State::Exited);
}

#[cfg(target_os = "linux")]
#[test]
fn pty_abnormal_exit_restarts_until_the_circuit_opens() {
    let (_root, service) = open();
    let id = create(
        &service,
        shell(Mode::Pty, "exit 3"),
        crash_policy(CrashCondition::OnFailure, 1),
    );
    assert_eq!(
        start(&service, "pty-events-start", id)["run"]["mode"],
        "pty"
    );
    eventually(Duration::from_secs(10), "PTY 自动重启后熔断", || {
        current(&service, id).event_state.circuit_open
    });
    assert_circuit_open(&service, id, 1, 3);
    std::thread::sleep(WINDOW);
    assert_circuit_open(&service, id, 1, 3);
}

#[cfg(target_os = "linux")]
#[test]
fn clean_exit_is_ignored_on_failure_but_restarts_with_always_in_both_modes() {
    let (_root, service) = open();
    let quiet_native = create(
        &service,
        shell(Mode::Native, "exit 0"),
        crash_policy(CrashCondition::OnFailure, 3),
    );
    let quiet_pty = create(
        &service,
        shell(Mode::Pty, "exit 0"),
        crash_policy(CrashCondition::OnFailure, 3),
    );
    let loud_native = create(
        &service,
        shell(Mode::Native, "exit 0"),
        crash_policy(CrashCondition::Always, 1),
    );
    let loud_pty = create(
        &service,
        shell(Mode::Pty, "exit 0"),
        crash_policy(CrashCondition::Always, 1),
    );
    for (key, id) in [
        ("quiet-native", quiet_native),
        ("quiet-pty", quiet_pty),
        ("loud-native", loud_native),
        ("loud-pty", loud_pty),
    ] {
        start(&service, key, id);
    }
    eventually(
        Duration::from_secs(10),
        "always 策略对正常退出码也重启直至熔断",
        || {
            current(&service, loud_native).event_state.circuit_open
                && current(&service, loud_pty).event_state.circuit_open
        },
    );
    assert_circuit_open(&service, loud_native, 1, 0);
    assert_circuit_open(&service, loud_pty, 1, 0);
    for id in [quiet_native, quiet_pty] {
        eventually(Duration::from_secs(5), "正常退出", || {
            current(&service, id).state == State::Exited
        });
    }
    // 延迟窗口过去后仍未调度，才说明 on_failure 确实忽略了退出码 0。
    std::thread::sleep(WINDOW);
    for id in [quiet_native, quiet_pty] {
        assert_eq!(
            current(&service, id).event_state,
            EventRuntimeState::default()
        );
        assert_eq!(runs(&service, id).len(), 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn native_manual_stop_and_graceful_stop_never_trigger_a_crash_restart() {
    let (_root, service) = open();
    // 被信号终止在 always 策略下同样算异常退出，只有显式停止能阻止重启。
    let forced = create(
        &service,
        sleeper(Mode::Native),
        crash_policy(CrashCondition::Always, 3),
    );
    let graceful = create(
        &service,
        sleeper(Mode::Native),
        crash_policy(CrashCondition::Always, 3),
    );
    let forced_run = run_of(&start(&service, "start-forced", forced));
    let graceful_run = run_of(&start(&service, "start-graceful", graceful));
    let stopped = stop(
        &service,
        "stop-forced",
        Lifecycle::Stop,
        forced,
        forced_run,
        None,
    );
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["run"]["signal"], libc::SIGTERM);
    let exited = stop(
        &service,
        "stop-graceful",
        Lifecycle::StopGracefully,
        graceful,
        graceful_run,
        None,
    );
    assert_eq!(exited["state"], "stopped");
    assert_eq!(exited["stopMode"], "exited");
    assert_eq!(exited["run"]["signal"], libc::SIGINT);
    for (id, run_id) in [(forced, forced_run), (graceful, graceful_run)] {
        let instance = current(&service, id);
        assert_eq!(instance.manual_stop_run_id, Some(run_id));
        assert_eq!(instance.event_state.pending_restart_at_ms, None);
        assert_eq!(instance.event_state.last_event, None);
    }
    std::thread::sleep(WINDOW);
    for (id, run_id) in [(forced, forced_run), (graceful, graceful_run)] {
        let instance = current(&service, id);
        assert_eq!(instance.state, State::Stopped);
        assert_eq!(instance.run.unwrap().run_id, run_id);
        assert_eq!(runs(&service, id).len(), 1);
        assert_eq!(instance.event_state, EventRuntimeState::default());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn pty_manual_stop_and_stop_input_never_trigger_a_crash_restart() {
    let (_root, service) = open();
    let forced = create(
        &service,
        sleeper(Mode::Pty),
        crash_policy(CrashCondition::Always, 3),
    );
    // 终端里读到 exit 后以 0 退出：always 策略下最容易被误重启的情形。
    let typed = create(
        &service,
        command(Mode::Pty, "/bin/sh", &[]),
        crash_policy(CrashCondition::Always, 3),
    );
    let forced_run = run_of(&start(&service, "pty-start-forced", forced));
    let typed_run = run_of(&start(&service, "pty-start-typed", typed));
    let stopped = stop(
        &service,
        "pty-stop",
        Lifecycle::Stop,
        forced,
        forced_run,
        None,
    );
    assert_eq!(stopped["state"], "stopped");
    let exited = stop(
        &service,
        "pty-stop-gracefully",
        Lifecycle::StopGracefully,
        typed,
        typed_run,
        Some("exit\n"),
    );
    assert_eq!(exited["state"], "stopped");
    assert_eq!(exited["stopMode"], "exited");
    assert_eq!(exited["run"]["exitCode"], 0);
    for (id, run_id) in [(forced, forced_run), (typed, typed_run)] {
        let instance = current(&service, id);
        assert_eq!(instance.manual_stop_run_id, Some(run_id));
        assert_eq!(instance.event_state.pending_restart_at_ms, None);
        assert_eq!(instance.event_state.last_event, None);
    }
    std::thread::sleep(WINDOW);
    for (id, run_id) in [(forced, forced_run), (typed, typed_run)] {
        let instance = current(&service, id);
        assert_eq!(instance.state, State::Stopped);
        assert_eq!(instance.run.unwrap().run_id, run_id);
        assert_eq!(runs(&service, id).len(), 1);
        assert_eq!(instance.event_state, EventRuntimeState::default());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn force_stop_during_a_graceful_stop_suppresses_the_crash_restart() {
    let (root, service) = open();
    let mut config = shell(
        Mode::Native,
        "trap '' INT; touch ready; while :; do sleep 1; done",
    );
    config.cwd = Some(root.path().to_str().unwrap().into());
    let id = create(&service, config, crash_policy(CrashCondition::Always, 3));
    let run = run_of(&start(&service, "start", id));
    eventually(
        Duration::from_secs(3),
        "原进程忽略 SIGINT 后再通知",
        || root.path().join("ready").is_file(),
    );
    std::thread::scope(|scope| {
        let graceful = scope.spawn(|| {
            control(
                &service,
                "graceful",
                Lifecycle::StopGracefully,
                id,
                Some(run),
                None,
            )
        });
        eventually(Duration::from_secs(3), "进入正常停止等待", || {
            service.inner.lock().unwrap().graceful.contains(&run)
        });
        assert_eq!(
            service
                .force_stop(LifecycleInput {
                    instance_id: id,
                    run_id: Some(run),
                    stop_input: None,
                })
                .unwrap(),
            json!({"accepted": true})
        );
        assert_eq!(current(&service, id).manual_stop_run_id, Some(run));
        let receipt = graceful.join().unwrap();
        assert_eq!(receipt["stopMode"], "forced");
        assert_eq!(receipt["run"]["signal"], libc::SIGKILL);
    });
    std::thread::sleep(WINDOW);
    let instance = current(&service, id);
    assert_eq!(instance.state, State::Stopped);
    assert_eq!(instance.event_state, EventRuntimeState::default());
    assert_eq!(runs(&service, id).len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn manual_stop_or_policy_save_cancels_a_pending_crash_restart() {
    let (_root, service) = open();
    let stopped = create(
        &service,
        shell(Mode::Native, "exit 3"),
        crash_policy(CrashCondition::OnFailure, 3),
    );
    let resaved = create(
        &service,
        shell(Mode::Native, "exit 3"),
        crash_policy(CrashCondition::OnFailure, 3),
    );
    let stopped_run = run_of(&start(&service, "start-stopped", stopped));
    let resaved_run = run_of(&start(&service, "start-resaved", resaved));
    eventually(
        Duration::from_secs(5),
        "两次异常退出都进入待重启",
        || pending_restart(&service, stopped) && pending_restart(&service, resaved),
    );
    // 显式停止已退出的代次：受理、标记停止意图并取消待执行的重启。
    assert_eq!(
        stop(
            &service,
            "stop-pending",
            Lifecycle::Stop,
            stopped,
            stopped_run,
            None
        )["state"],
        "exited"
    );
    let instance = current(&service, stopped);
    assert_eq!(instance.manual_stop_run_id, Some(stopped_run));
    assert_eq!(instance.event_state.pending_restart_at_ms, None);
    // 保存策略同样作废待执行的重启。
    service
        .save_events(EventsSaveInput {
            instance_id: resaved,
            events: crash_policy(CrashCondition::OnFailure, 3),
            reset_circuit: false,
        })
        .unwrap();
    assert!(!pending_restart(&service, resaved));
    std::thread::sleep(WINDOW);
    for (id, run_id) in [(stopped, stopped_run), (resaved, resaved_run)] {
        let instance = current(&service, id);
        assert_eq!(runs(&service, id).len(), 1);
        assert_eq!(instance.run.unwrap().run_id, run_id);
        assert_eq!(instance.state, State::Exited);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_automatic_restart_is_recorded_and_not_retried() {
    let (_root, service) = open();
    let id = create(
        &service,
        shell(Mode::Native, "exit 3"),
        crash_policy(CrashCondition::OnFailure, 3),
    );
    start(&service, "start", id);
    eventually(Duration::from_secs(5), "待重启", || {
        pending_restart(&service, id)
    });
    // 待执行期间改掉配置：自动重启按最新配置进行，这次无法启动程序。
    let mut config = shell(Mode::Native, "exit 3");
    config.program = "/nonexistent/events-probe".into();
    service
        .save(
            Save {
                instance_id: Some(id),
                create_id: None,
                name: "events".into(),
                config,
            },
            true,
        )
        .unwrap();
    eventually(Duration::from_secs(5), "记录重启失败", || {
        current(&service, id)
            .event_state
            .last_event
            .as_ref()
            .is_some_and(|event| event.outcome == "failed")
    });
    let instance = current(&service, id);
    assert_eq!(instance.event_state.crash_retries, 1);
    assert_eq!(instance.event_state.pending_restart_at_ms, None);
    assert!(!instance.event_state.circuit_open);
    let last = instance.event_state.last_event.unwrap();
    assert_eq!(
        (last.kind.as_str(), last.attempt, last.exit_code),
        ("crash_restart", Some(1), Some(3))
    );
    assert_eq!(runs(&service, id).len(), 2);
    let detail = runs(&service, id)[1].error.clone().unwrap();
    assert!(last.message.contains(&detail), "{}", last.message);
    std::thread::sleep(WINDOW);
    assert_eq!(runs(&service, id).len(), 2, "启动失败不重试");
    assert_eq!(current(&service, id).state, State::Exited);
    assert_eq!(
        store::read_data(&service.path).unwrap().instances[&id]
            .event_state
            .crash_retries,
        1
    );
}

#[cfg(target_os = "linux")]
#[test]
fn agent_boot_autostarts_eligible_instances_once_per_boot_id() {
    let (root, service) = open();
    let native = create(&service, forever(Mode::Native), auto_start(0));
    let pty = create(&service, forever(Mode::Pty), auto_start(0));
    let off = create(&service, forever(Mode::Native), EventPolicy::default());
    // 首尾空白按同一标识处理。
    assert_eq!(
        boot(&service, " boot-1 ").unwrap(),
        json!({"triggered": true, "scheduled": 2})
    );
    assert_eq!(
        store::read_data(root.path())
            .unwrap()
            .last_autostart_boot_id
            .as_deref(),
        Some("boot-1")
    );
    eventually(Duration::from_secs(5), "两类实例自启动", || {
        [native, pty]
            .iter()
            .all(|id| current(&service, *id).event_state.last_event.is_some())
    });
    for id in [native, pty] {
        let instance = current(&service, id);
        assert_eq!(instance.state, State::Running);
        assert_eq!(runs(&service, id).len(), 1);
        assert_eq!(
            instance.event_state.last_event.unwrap().outcome,
            "started",
            "{id}"
        );
    }
    assert!(
        current(&service, off).run.is_none(),
        "未启用自启动的实例不动"
    );
    // 同一标识或空标识重复上报不再触发。
    assert_eq!(
        boot(&service, "boot-1").unwrap(),
        json!({"triggered": false})
    );
    assert_eq!(boot(&service, "   ").unwrap(), json!({"triggered": false}));
    // 新标识触发新一轮，已在运行的实例只记录跳过。
    assert_eq!(
        boot(&service, "boot-2").unwrap(),
        json!({"triggered": true, "scheduled": 0})
    );
    for id in [native, pty] {
        let instance = current(&service, id);
        assert_eq!(
            instance.event_state.last_event.unwrap().outcome,
            "skipped",
            "{id}"
        );
        assert_eq!(runs(&service, id).len(), 1);
    }
    assert_eq!(
        store::read_data(root.path())
            .unwrap()
            .last_autostart_boot_id
            .as_deref(),
        Some("boot-2")
    );
    assert!(current(&service, off).event_state.last_event.is_none());
    for id in [native, pty] {
        let run_id = current(&service, id).run.unwrap().run_id;
        stop(
            &service,
            &format!("cleanup-{id}"),
            Lifecycle::Stop,
            id,
            run_id,
            None,
        );
    }
    // 退役中的 Runner 拒绝新的自启动。
    service.inner.lock().unwrap().retiring = true;
    assert!(matches!(
        boot(&service, "boot-3").unwrap_err().code,
        CallCode::Unavailable
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn delayed_autostart_waits_for_its_delay_and_yields_to_a_manual_start() {
    let (_root, service) = open();
    let delayed = create(&service, forever(Mode::Native), auto_start(1));
    let manual = create(&service, forever(Mode::Native), auto_start(1));
    let began = Instant::now();
    assert_eq!(boot(&service, "boot-delayed").unwrap()["scheduled"], 2);
    // 延迟内的手动启动优先：自启动线程醒来后按调度代次作废。
    start(&service, "start-manual", manual);
    while Instant::now() < began + Duration::from_millis(700) {
        assert_ne!(
            current(&service, delayed).state,
            State::Running,
            "自启动早于其延迟"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    eventually(Duration::from_secs(5), "延迟自启动", || {
        let instance = current(&service, delayed);
        if instance.state != State::Running {
            return false;
        }
        // 运行状态先于事件提交；首次看到运行就检查延迟，不让等事件掩盖早启动。
        assert!(Instant::now() >= began + DELAY, "自启动早于其延迟");
        instance
            .event_state
            .last_event
            .is_some_and(|event| event.outcome == "started")
    });
    std::thread::sleep(WINDOW);
    assert_eq!(runs(&service, manual).len(), 1, "手动启动后不再自启动");
    assert_eq!(current(&service, manual).event_state.last_event, None);
    for id in [delayed, manual] {
        let run_id = current(&service, id).run.unwrap().run_id;
        stop(
            &service,
            &format!("cleanup-{id}"),
            Lifecycle::Stop,
            id,
            run_id,
            None,
        );
    }
}
