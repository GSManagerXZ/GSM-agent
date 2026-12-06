use super::*;
use std::{
    fs,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0},
    Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType},
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Threading::{GetExitCodeProcess, TerminateProcess, WaitForSingleObject},
    },
};

#[test]
fn argument_quoting_preserves_empty_quotes_and_trailing_backslashes() {
    let executable = OsStr::new(r"C:\path with spaces\pty.exe");
    let args = [
        OsStr::new(""),
        OsStr::new(r#"a\"b"#),
        OsStr::new(r"C:\state with spaces\"),
    ];
    let line = command_line(executable, &args).unwrap();
    let text = String::from_utf16(&line[..line.len() - 1]).unwrap();
    assert_eq!(
        text,
        r#""C:\path with spaces\pty.exe" "" "a\\\"b" "C:\state with spaces\\""#
    );
}

#[test]
fn detached_launch_does_not_keep_inheritable_parent_handles() {
    let root = tempfile::tempdir().unwrap();
    let node = root.path().join("state with spaces");
    fs::create_dir(&node).unwrap();
    let held_path = node.join("worker-private-handle");
    let held = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(0)
        .open(&held_path)
        .unwrap();
    assert_ne!(
        unsafe {
            SetHandleInformation(
                held.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        },
        0
    );
    let executable = std::env::current_exe().unwrap();
    let helper = concat!(module_path!(), "::detached_handle_fixture_child")
        .split_once("::")
        .unwrap()
        .1;
    let args = [
        OsStr::new("--ignored"),
        OsStr::new("--exact"),
        OsStr::new(helper),
    ];
    // 只测句柄继承；测试执行器可位于禁止脱离的 Job，不能把它作为生产回退。
    let (process, thread) = start(&executable, &args, Some(&node), false).unwrap();
    drop(thread);
    struct Reap(OwnedHandle);
    impl Drop for Reap {
        fn drop(&mut self) {
            unsafe {
                TerminateProcess(self.0.as_raw_handle(), 1);
                WaitForSingleObject(self.0.as_raw_handle(), 2_000);
            }
        }
    }
    let child = Reap(process);
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !node.join("fixture.ready").is_file() {
        let exited = unsafe { WaitForSingleObject(child.0.as_raw_handle(), 0) } == WAIT_OBJECT_0;
        assert!(
            !exited && Instant::now() < deadline,
            "夹具未确认三个标准句柄为空"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(held_path)
            .is_ok(),
        "子进程仍持有父进程独占文件句柄"
    );
    let observed = fs::read_to_string(node.join("fixture.ready")).unwrap();
    fs::write(node.join("fixture.quit"), b"").unwrap();
    assert_eq!(
        unsafe { WaitForSingleObject(child.0.as_raw_handle(), 5_000) },
        WAIT_OBJECT_0
    );
    let mut status = 1;
    assert_ne!(
        unsafe { GetExitCodeProcess(child.0.as_raw_handle(), &mut status) },
        0
    );
    assert_eq!(status, 0, "子进程报告的标准句柄：{observed}");
}

#[test]
#[ignore = "仅由独立启动句柄测试驱动"]
fn detached_handle_fixture_child() {
    let handles = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .map(|stream| unsafe { GetStdHandle(stream) });
    let types = handles.map(|handle| unsafe { GetFileType(handle) });
    fs::write("fixture.ready", format!("{handles:?}, 文件类型 {types:?}")).unwrap();
    // Rust 启动代码会把空标准句柄补成 NUL 字符设备；不允许继承父进程的管道或磁盘文件。
    assert!(
        handles
            .into_iter()
            .zip(types)
            .all(|(handle, kind)| handle.is_null()
                || handle == INVALID_HANDLE_VALUE
                || kind == FILE_TYPE_CHAR)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !Path::new("fixture.quit").is_file() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
}
