//! 独立夹具：`process_probe run <lifetime-ms> <flood-bytes-per-stream> [literal-arg ...]`。
//! 在独占工作目录生成 heartbeat.log 和 flood.done；到期回收子进程并返回 23。

use std::{
    env,
    error::Error,
    fs::{self, OpenOptions},
    io::{self, Write},
    process::{self, Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const MAX_LIFETIME_MS: u64 = 30 * 60 * 1000;
const MAX_FLOOD_BYTES: usize = 64 * 1024 * 1024;

struct ManagedChild(Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn child(lifetime: Duration) -> Result<i32> {
    let deadline = Instant::now() + lifetime;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open("heartbeat.log")?;
    let pid = process::id();
    let mut count = 0_u64;
    while Instant::now() < deadline {
        count += 1;
        let line = format!("{pid} {count}\n");
        file.write_all(line.as_bytes())?;
        thread::sleep(Duration::from_millis(50));
    }
    Ok(0)
}

fn parent(lifetime: Duration, flood: usize, literals: &[String]) -> Result<i32> {
    let deadline = Instant::now() + lifetime;
    // 不创建独立会话或 Job，不用 shell；子进程必须继承受管树。
    let _child = ManagedChild(
        Command::new(env::current_exe()?)
            .arg("child")
            .arg(lifetime.as_millis().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut out = io::stdout().lock();
    let mut err = io::stderr().lock();
    writeln!(out, "STDOUT:START:{}", process::id())?;
    writeln!(err, "STDERR:START:{}", process::id())?;
    let cwd = env::current_dir()?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| invalid("fixture cwd must be UTF-8"))?;
    writeln!(out, "CWD:{}", hex(cwd.as_bytes()))?;
    for (index, arg) in literals.iter().enumerate() {
        writeln!(out, "ARG:{index}:{}", hex(arg.as_bytes()))?;
    }
    out.flush()?;
    err.flush()?;

    let stdout_block = [b'O'; 4096];
    let stderr_block = [b'E'; 4096];
    let mut remaining = flood;
    while remaining > 0 {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "flood exceeded lifetime").into());
        }
        let size = remaining.min(stdout_block.len());
        out.write_all(&stdout_block[..size])?;
        err.write_all(&stderr_block[..size])?;
        out.flush()?;
        err.flush()?;
        remaining -= size;
        // 给日志队列正常落盘留出时间；总体字节数仍足以越过管道容量。
        thread::sleep(Duration::from_millis(12));
    }
    writeln!(out, "\nSTDOUT:FLOOD:DONE:{flood}")?;
    writeln!(err, "\nSTDERR:FLOOD:DONE:{flood}")?;
    out.flush()?;
    err.flush()?;
    fs::write("flood.done", format!("{flood}\n"))?;

    let mut count = 0_u64;
    while Instant::now() < deadline {
        count += 1;
        writeln!(out, "STDOUT:TICK:{count}")?;
        writeln!(err, "STDERR:TICK:{count}")?;
        out.flush()?;
        err.flush()?;
        thread::sleep(Duration::from_millis(250));
    }
    writeln!(out, "STDOUT:EXIT:23")?;
    writeln!(err, "STDERR:EXIT:23")?;
    out.flush()?;
    err.flush()?;
    Ok(23)
}

fn run() -> Result<i32> {
    let mut args = env::args().skip(1);
    let mode = args.next().ok_or_else(|| invalid("missing mode"))?;
    let lifetime = args
        .next()
        .ok_or_else(|| invalid("missing lifetime-ms"))?
        .parse::<u64>()?;
    if !(1..=MAX_LIFETIME_MS).contains(&lifetime) {
        return Err(invalid("lifetime-ms outside 1..=1800000").into());
    }
    let lifetime = Duration::from_millis(lifetime);
    match mode.as_str() {
        "child" if args.next().is_none() => child(lifetime),
        "run" => {
            let flood = args
                .next()
                .ok_or_else(|| invalid("missing flood-bytes-per-stream"))?
                .parse::<usize>()?;
            if flood > MAX_FLOOD_BYTES {
                return Err(invalid("flood exceeds 64 MiB per stream").into());
            }
            parent(lifetime, flood, &args.collect::<Vec<_>>())
        }
        _ => Err(invalid("invalid mode or extra child arguments").into()),
    }
}

fn main() {
    match run() {
        Ok(code) => process::exit(code),
        Err(error) => {
            eprintln!("PROCESS_PROBE_ERROR: {error}");
            process::exit(2);
        }
    }
}
