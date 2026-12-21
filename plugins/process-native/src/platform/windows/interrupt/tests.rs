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
    let mut args = vec![
        "--ignored".into(),
        "--exact".into(),
        "platform::windows::interrupt::tests::listener".into(),
    ];
    if let Some(pid) = attach {
        args.push(pid.to_string());
    }
    let mut config = native(&std::env::current_exe().unwrap(), &[]);
    config.args = args;
    config.stop_on_stdin_eof = eof;
    config.managed_stdin = Some(!eof);
    spawn_ready(dir, &config)
}

fn native(exe: &Path, args: &[&str]) -> Config {
    Config {
        mode: Mode::Native,
        program: exe.to_str().unwrap().into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        record_logs: true,
        cols: None,
        rows: None,
        stop_on_stdin_eof: false,
        managed_stdin: Some(true),
        cpu_cores: None,
        environment_id: None,
        limits: Default::default(),
    }
}

fn spawn_ready(dir: &Path, config: &Config) -> Spawned {
    fs::create_dir_all(dir).unwrap();
    // 测试宿主可能已处于外层 Job；直接验证实际创建子 Job、控制台和句柄的路径。
    let mut child =
        spawn_isolated(config, dir, &Resources::new(dir, false), Uuid::new_v4()).unwrap();
    wait_for(&mut child, &dir.join("ready"));
    child
}

fn wait_for(child: &mut Spawned, marker: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() {
        if let Some(exit) = child.process.poll().unwrap() {
            panic!("退出码 {:?}：{}", exit.code, read_text(&mut child.stderr));
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_text(reader: &mut impl Read) -> String {
    let mut out = String::new();
    reader.read_to_string(&mut out).unwrap();
    out
}

fn write(run: &mut Spawned, line: &str) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    match run.process.write_stdin(line.as_bytes(), deadline)? {
        StdinWrite::Bytes(n) => assert_eq!(n, line.len()),
        other => panic!("输入结果不完整：{other:?}"),
    }
    Ok(())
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

fn gui(root: &Path) -> PathBuf {
    let exe = root.join("gui.exe");
    assert!(
        std::process::Command::new("rustc")
            .args(["--edition=2024", "tests/fixtures/gui_console.rs", "-o"])
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    exe
}

#[test]
fn gui_console_preserves_logs_and_delivers_one_line_to_each_job() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let exe = gui(dir);
    let implicit = dir.join("SrCdS.exe");
    fs::copy(&exe, &implicit).unwrap();
    let first = spawn_ready(&dir.join("first"), &native(&implicit, &[]));
    let second = spawn_ready(&dir.join("second"), &native(&exe, &["-Console", "--line"]));
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (mut run, line, expected) in [
            (first, "echo 测试🙂\n", "echo 测试🙂\r"),
            (second, "echo 123\n", "echo 123\r\n"),
        ] {
            let ready = &ready;
            scope.spawn(move || {
                ready.wait();
                write(&mut run, line).unwrap();
                assert_eq!(exit_code(&mut run), 0);
                assert_eq!(read_text(&mut run.stdout), expected);
                let errors = read_text(&mut run.stderr);
                assert!(errors.contains("启动时控制台代码页：0"));
                assert!(errors.contains("控制台输入已就绪"));
            });
        }
    });
    let mut max = spawn_ready(&dir.join("maximum"), &native(&implicit, &[]));
    let text = "x".repeat(4095);
    write(&mut max, &format!("{text}\n")).unwrap();
    assert_eq!(exit_code(&mut max), 0);
    assert_eq!(read_text(&mut max.stdout), format!("{text}\r"));
}

#[test]
fn gui_console_rejects_foreign_or_detached_target_and_preserves_ctrl_c() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let exe = gui(dir);
    let target_dir = dir.join("target");
    let mut target = spawn_ready(&target_dir, &native(&exe, &["-console", "--ctrl"]));
    let mut foreign = fixture(&dir.join("foreign"), false, Some(target.pid));
    let refusal = write(&mut target, "wrong\n").unwrap_err();
    assert!(refusal.to_string().contains("原 Job 以外"), "{refusal}");
    assert!(foreign.process.force_stop());
    assert_eq!(exit_code(&mut foreign), 1);
    write(&mut target, "right\n").unwrap();
    wait_for(&mut target, &target_dir.join("received"));
    assert!(matches!(
        target.process.begin_graceful_stop().unwrap(),
        Notification::Sent
    ));
    assert_eq!(exit_code(&mut target), 42);
    assert_eq!(read_text(&mut target.stdout), "right\r");

    let mut config = native(&exe, &["-console"]);
    config.managed_stdin = None;
    let mut disabled = spawn_ready(&dir.join("disabled"), &config);
    assert_eq!(
        write(&mut disabled, "off\n").unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert!(matches!(
        disabled.process.begin_graceful_stop().unwrap(),
        Notification::Sent
    ));
    assert_eq!(exit_code(&mut disabled), 42);

    let mut detached = spawn_ready(
        &dir.join("detached"),
        &native(&exe, &["-console", "--detached"]),
    );
    let refusal = write(&mut detached, "wrong\n").unwrap_err();
    assert!(refusal.to_string().contains("无法附加"), "{refusal}");
    assert!(detached.process.force_stop());
    assert_eq!(exit_code(&mut detached), 1);
}

#[test]
fn ordinary_gui_cui_and_explicit_eof_keep_stdin_pipes() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let exe = gui(dir);
    for eof in [false, true] {
        let mut config = native(&exe, &["--pipe"]);
        if eof {
            config.args.extend(["-console".into(), "--eof".into()]);
            config.stop_on_stdin_eof = true;
        }
        let mut run = spawn_ready(&dir.join(eof.to_string()), &config);
        write(&mut run, "文本\n").unwrap();
        if eof {
            assert!(matches!(
                run.process.begin_graceful_stop().unwrap(),
                Notification::Sent
            ));
        }
        assert_eq!(exit_code(&mut run), 0);
        assert_eq!(read_text(&mut run.stdout), "文本\n");
    }
    assert!(!uses_console_input(&std::env::current_exe().unwrap(), &["-console".into()]).unwrap());
    let mut cui = fixture(&dir.join("cui"), false, None);
    write(&mut cui, "pipe\n").unwrap();
    assert_eq!(exit_code(&mut cui), 44);
}
