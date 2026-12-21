#![windows_subsystem = "windows"]

use std::{
    ffi::c_void,
    io::{self, Write},
    ptr::null_mut,
};

type Handle = *mut c_void;

// INPUT_RECORD 的 KEY_EVENT 分支；忽略其它类型的事件。
#[repr(C)]
#[derive(Default)]
struct Record {
    kind: u16,
    down: i32,
    repeat: u16,
    vk: u16,
    scan: u16,
    unit: u16,
    state: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FreeConsole() -> i32;
    fn AllocConsole() -> i32;
    fn GetStdHandle(index: u32) -> Handle;
    fn GetNumberOfConsoleInputEvents(input: Handle, count: *mut u32) -> i32;
    fn ReadConsoleW(
        input: Handle,
        data: *mut u16,
        len: u32,
        read: *mut u32,
        control: Handle,
    ) -> i32;
    fn ReadConsoleInputW(input: Handle, record: *mut Record, len: u32, read: *mut u32) -> i32;
    fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    fn ExitProcess(code: u32) -> !;
    fn GetConsoleCP() -> u32;
}

extern "system" fn ctrl(event: u32) -> i32 {
    if event == 0 {
        unsafe { ExitProcess(42) };
    }
    0
}

fn read_keys(input: Handle) -> String {
    let mut text = Vec::new();
    let mut pressed = None;
    loop {
        let mut record = Record::default();
        let mut count = 0;
        assert_ne!(
            unsafe { ReadConsoleInputW(input, &mut record, 1, &mut count) },
            0
        );
        if record.kind != 1 {
            continue;
        }
        if record.down != 0 {
            assert!(pressed.replace(record.unit).is_none());
            assert_eq!(record.repeat, 1);
            if record.unit == 13 {
                assert_eq!(record.vk, 13);
            }
            text.push(record.unit);
        } else {
            assert_eq!(pressed.take(), Some(record.unit));
            if record.unit == 13 {
                return String::from_utf16(&text).unwrap();
            }
        }
    }
}

fn main() {
    let flag = |name| std::env::args().any(|arg| arg == name);
    if flag("--pipe") {
        std::fs::write("ready", []).unwrap();
        let mut line = String::new();
        while io::stdin().read_line(&mut line).unwrap() != 0 {
            print!("{line}");
            if !flag("--eof") {
                break;
            }
            line.clear();
        }
        return;
    }
    unsafe {
        eprintln!("启动时控制台代码页：{}", GetConsoleCP());
        FreeConsole();
        if flag("--detached") {
            std::fs::write("ready", []).unwrap();
            std::thread::park();
        }
        assert_ne!(AllocConsole(), 0);
        let input = GetStdHandle(-10i32 as u32);
        let mut count = 0;
        if GetNumberOfConsoleInputEvents(input, &mut count) == 0 {
            eprintln!(
                "控制台输入不可用：{input:?}，{}",
                io::Error::last_os_error()
            );
            std::process::exit(100);
        }
        assert_ne!(SetConsoleCtrlHandler(ctrl, 1), 0);
        eprintln!("控制台输入已就绪");
        std::fs::write("ready", []).unwrap();
        if flag("--line") {
            let mut data = [0; 256];
            assert_ne!(
                ReadConsoleW(
                    input,
                    data.as_mut_ptr(),
                    data.len() as u32,
                    &mut count,
                    null_mut()
                ),
                0
            );
            print!("{}", String::from_utf16(&data[..count as usize]).unwrap());
        } else {
            print!("{}", read_keys(input));
        }
        io::stdout().flush().unwrap();
        if flag("--ctrl") {
            std::fs::write("received", []).unwrap();
            std::thread::park();
        }
    }
}
