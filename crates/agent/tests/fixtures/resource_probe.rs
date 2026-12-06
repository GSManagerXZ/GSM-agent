//! 有上限的 Windows 资源验收负载；父进程和子进程留在同一受管进程树。
use std::{
    env,
    hint::black_box,
    io::{self, Write},
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

fn run() -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    if env::args().nth(1).as_deref() == Some("child") {
        let mut payload = vec![0u8; 8 * 1024 * 1024];
        while Instant::now() < deadline {
            for item in payload.iter_mut().step_by(4096) {
                *item = black_box(item.wrapping_add(1));
            }
            black_box(&payload);
        }
        return Ok(());
    }
    // 不执行 Shell，不创建独立 Job，不请求离开 Runner 的 Job。
    let mut child = Command::new(env::current_exe()?)
        .arg("child")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = io::stdout().lock();
    while Instant::now() < deadline && child.try_wait()?.is_none() {
        writeln!(output, "GSM_R5_HEARTBEAT")?;
        output.flush()?;
        thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    child.wait()?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("资源验收负载失败：{error}");
            ExitCode::FAILURE
        }
    }
}
