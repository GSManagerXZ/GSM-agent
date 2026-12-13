use super::*;
use crate::model::Mode;
use std::{
    io::Read,
    time::{Duration, Instant},
};

#[test]
#[ignore = "仅由隔离测试的通知进程运行"]
fn sender() {
    interrupt_helper(std::env::args_os().skip(4))
}

unsafe extern "system" fn on_ctrl(event: u32) -> i32 {
    if event == CTRL_C_EVENT {
        unsafe { ExitProcess(42) };
    }
    0
}

#[test]
#[ignore = "仅作为隔离的目标或外部控制台成员运行"]
fn listener() {
    if let Some(pid) = std::env::args().nth(4) {
        assert_ne!(unsafe { FreeConsole() }, 0);
        assert_ne!(unsafe { AttachConsole(pid.parse().unwrap()) }, 0);
    }
    assert_ne!(unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) }, 0);
    fs::write("ready", []).unwrap();
    let count = std::io::stdin().read(&mut [0]).unwrap();
    std::process::exit(if count == 0 { 43 } else { 44 });
}

fn fixture(dir: &Path, eof: bool, attach: Option<u32>) -> Spawned {
    fs::create_dir(dir).unwrap();
    let mut args = vec![
        "--ignored".into(),
        "--exact".into(),
        "platform::windows::interrupt::tests::listener".into(),
    ];
    if let Some(pid) = attach {
        args.push(pid.to_string());
    }
    let config = Config {
        mode: Mode::Native,
        program: std::env::current_exe().unwrap().to_str().unwrap().into(),
        args,
        cwd: None,
        record_logs: false,
        cols: None,
        rows: None,
        stop_on_stdin_eof: eof,
        managed_stdin: Some(!eof),
        cpu_cores: None,
        environment_id: None,
        limits: Default::default(),
    };
    // 测试宿主可能已处于外层 Job；直接验证实际创建子 Job、控制台和句柄的路径。
    let mut child =
        spawn_isolated(&config, dir, &Resources::new(dir, false), Uuid::new_v4()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !dir.join("ready").exists() {
        assert!(child.process.poll().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    child
}

fn exit_code(run: &mut Spawned) -> i64 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(exit) = run.process.poll().unwrap() {
            return exit.code.unwrap();
        }
        assert!(Instant::now() < deadline, "未确认子进程退出");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn ctrl_c_rejects_foreign_console_member_and_only_targets_the_original_job() {
    let root = tempfile::tempdir().unwrap();
    let mut target = fixture(&root.path().join("target"), false, None);
    let mut other = fixture(&root.path().join("other"), false, None);
    let mut foreign = fixture(&root.path().join("foreign"), false, Some(target.pid));
    match target.process.begin_graceful_stop().unwrap() {
        Notification::Unavailable(reason) => assert!(reason.contains("原 Job 以外"), "{reason}"),
        Notification::Sent => panic!("控制台已由非目标进程共享，不得广播"),
    }
    assert!(!target.process.stopping());
    assert!(foreign.process.force_stop());
    assert_eq!(exit_code(&mut foreign), 1);
    if let Notification::Unavailable(reason) = target.process.begin_graceful_stop().unwrap() {
        panic!("{reason}");
    }
    assert_eq!(exit_code(&mut target), 42);
    assert!(other.process.poll().unwrap().is_none());
    other.process.request_stop();
    assert_eq!(exit_code(&mut other), 1);
}

#[test]
fn concurrent_senders_do_not_share_console_or_handles() {
    let root = tempfile::tempdir().unwrap();
    let runs = ["first", "second"].map(|name| fixture(&root.path().join(name), false, None));
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for mut target in runs {
            let ready = &ready;
            scope.spawn(move || {
                ready.wait();
                if let Notification::Unavailable(reason) =
                    target.process.begin_graceful_stop().unwrap()
                {
                    panic!("{reason}");
                }
                assert_eq!(exit_code(&mut target), 42);
            });
        }
    });
}

#[test]
fn explicit_eof_closes_stdin_without_ctrl_c() {
    let root = tempfile::tempdir().unwrap();
    let mut run = fixture(&root.path().join("eof"), true, None);
    assert!(matches!(
        run.process.begin_graceful_stop().unwrap(),
        Notification::Sent
    ));
    assert_eq!(exit_code(&mut run), 43);
}
