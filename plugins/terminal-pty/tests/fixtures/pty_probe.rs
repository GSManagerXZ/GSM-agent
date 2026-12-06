use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    io::{self, BufRead, Write},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, SystemTime},
};

static COUNT: AtomicU64 = AtomicU64::new(0);

fn emit(text: &str) -> io::Result<()> {
    let mut writer = io::stdout().lock();
    writeln!(writer, "{text}")?;
    writer.flush()
}

fn main() -> io::Result<()> {
    let mut hash = RandomState::new().build_hasher();
    hash.write_u128(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    );
    let nonce = format!("{:016x}", hash.finish());
    let args = std::env::args()
        .skip(1)
        .map(|value| format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(",");
    emit(&format!("READY:{nonce}"))?;
    emit(&format!("ARGS:[{args}]"))?;
    let periodic_nonce = nonce.clone();
    thread::spawn(move || {
        loop {
            let count = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
            if emit(&format!("STATE:{periodic_nonce}:{count}")).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
    });
    for line in io::stdin().lock().lines() {
        let line = line?;
        match line.trim() {
            "fixture-info" => {
                emit(&format!("READY:{nonce}"))?;
                emit(&format!("ARGS:[{args}]"))?;
            }
            "state" => emit(&format!("STATE:{nonce}:{}", COUNT.load(Ordering::Relaxed)))?,
            "size" => {
                let (cols, rows) = size()?;
                emit(&format!("SIZE:{cols}x{rows}"))?;
            }
            "flood" => {
                let mut out = io::stdout().lock();
                let text = "Z".repeat(72);
                for index in 0..28_000 {
                    writeln!(out, "{index:05}:{text}")?;
                }
                writeln!(out, "FLOOD:DONE")?;
                out.flush()?;
            }
            "ansi" => emit("\x1b[32m\u{7ec8}\u{7aef}\x1b[0m")?,
            value if value == "quit" || value.starts_with("quit ") => {
                let code = value
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
                emit(&format!("EXIT:{code}"))?;
                std::process::exit(code);
            }
            value => emit(&format!("INPUT:{value}"))?,
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn size() -> io::Result<(u16, u16)> {
    #[repr(C)]
    struct WinSize {
        rows: u16,
        cols: u16,
        x: u16,
        y: u16,
    }
    unsafe extern "C" {
        fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
    }
    let mut window = WinSize {
        rows: 0,
        cols: 0,
        x: 0,
        y: 0,
    };
    // Linux x86_64 TIOCGWINSZ；探针只供本轮支持平台使用。
    let ok = unsafe { ioctl(0, 0x5413, &mut window as *mut WinSize) };
    if ok == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok((window.cols, window.rows))
}

#[cfg(windows)]
fn size() -> io::Result<(u16, u16)> {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct Coord {
        x: i16,
        y: i16,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        buffer: Coord,
        cursor: Coord,
        attrs: u16,
        window: Rect,
        largest: Coord,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleScreenBufferInfo(handle: *mut c_void, target: *mut Info) -> i32;
    }
    let mut info = Info::default();
    let ok = unsafe { GetConsoleScreenBufferInfo(GetStdHandle(-11_i32 as u32), &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        (info.window.right - info.window.left + 1) as u16,
        (info.window.bottom - info.window.top + 1) as u16,
    ))
}
