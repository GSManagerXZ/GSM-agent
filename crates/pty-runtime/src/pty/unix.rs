use super::{PlatformControl, PlatformSession};
use crate::model::{CreateSpec, ExitInfo};
use anyhow::{Context, Result};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::fs::{self, File};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct Control {
    master: Mutex<Box<dyn MasterPty + Send>>,
    #[cfg(not(target_os = "linux"))]
    process_group: libc::pid_t,
    session_id: libc::pid_t,
    #[cfg(target_os = "linux")]
    leader_pidfd: File,
    leader_reaped: Mutex<bool>,
}

impl PlatformControl for Control {
    fn resize(&self, cols: u16, rows: u16) -> Result<(u16, u16)> {
        let master = self
            .master
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let size = master.get_size()?;
        Ok((size.cols, size.rows))
    }

    fn kill(&self) -> Result<()> {
        let reaped = self
            .leader_reaped
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *reaped {
            return Ok(());
        }
        self.clean_session()
    }

    fn notify_stop(&self) -> Result<()> {
        let reaped = self
            .leader_reaped
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !*reaped {
            self.signal_session(libc::SIGHUP)?;
        }
        Ok(())
    }

    fn kill_now(&self) -> Result<()> {
        let reaped = self
            .leader_reaped
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !*reaped {
            self.signal_session(libc::SIGKILL)?;
        }
        Ok(())
    }
}

impl Control {
    fn clean_session(&self) -> Result<()> {
        let mut failures = Vec::new();
        if let Err(error) = self.signal_session(libc::SIGHUP) {
            record_cleanup_failure(&mut failures, error);
        }
        let grace_deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < grace_deadline {
            match self.session_has_live_members() {
                Ok(false) => return report_cleanup_failures(failures),
                Ok(true) => thread::sleep(Duration::from_millis(10)),
                Err(error) => {
                    record_cleanup_failure(&mut failures, error);
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let kill_deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Err(error) = self.signal_session(libc::SIGKILL) {
                record_cleanup_failure(&mut failures, error);
            }
            match self.session_has_live_members() {
                Ok(false) => return report_cleanup_failures(failures),
                Ok(true) => {}
                Err(error) => record_cleanup_failure(&mut failures, error),
            }
            anyhow::ensure!(
                Instant::now() < kill_deadline,
                "无法在时限内结束原 PTY 会话的所有成员：{}",
                failures.join("；")
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn signal_session(&self, signal: libc::c_int) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            let mut failures = Vec::new();
            for pid in self.session_process_ids()? {
                let pidfd = match open_pidfd(pid) {
                    Ok(pidfd) => pidfd,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
                    Err(error) => {
                        failures.push(format!("pidfd_open({pid}): {error}"));
                        continue;
                    }
                };
                if unsafe { libc::getsid(pid) } != self.session_id || pidfd_exited(&pidfd)? {
                    continue;
                }
                if let Err(error) = send_pidfd_signal(&pidfd, signal)
                    && error.raw_os_error() != Some(libc::ESRCH)
                {
                    failures.push(format!("pidfd_send_signal({pid}): {error}"));
                }
            }
            report_cleanup_failures(failures)
        }
        #[cfg(not(target_os = "linux"))]
        {
            if unsafe { libc::getsid(self.process_group) } != self.session_id {
                anyhow::bail!(
                    "PTY session identity no longer matches; refusing to signal a reused process group"
                );
            }
            if unsafe { libc::kill(-self.process_group, signal) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error.into());
                }
            }
            Ok(())
        }
    }

    fn session_has_live_members(&self) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            for pid in self.session_process_ids()? {
                let pidfd = match open_pidfd(pid) {
                    Ok(pidfd) => pidfd,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
                    Err(error) => {
                        return Err(error).context("pidfd_open failed while checking PTY session");
                    }
                };
                if unsafe { libc::getsid(pid) } == self.session_id && !pidfd_exited(&pidfd)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(
                unsafe { libc::getsid(self.process_group) } == self.session_id
                    && unsafe { libc::kill(-self.process_group, 0) } == 0,
            )
        }
    }

    #[cfg(target_os = "linux")]
    fn session_process_ids(&self) -> Result<Vec<libc::pid_t>> {
        let mut processes = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.raw_os_error() == Some(libc::ENOENT) => continue,
                Err(error) => return Err(error).context("enumerating PTY session members failed"),
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(pid) = name.parse::<libc::pid_t>() else {
                continue;
            };
            if pid > 0 && unsafe { libc::getsid(pid) } == self.session_id {
                processes.push(pid);
            }
        }
        Ok(processes)
    }

    #[cfg(target_os = "linux")]
    fn wait_leader_and_cleanup(
        &self,
        mut child: Box<dyn portable_pty::Child + Send + Sync>,
    ) -> Result<ExitInfo> {
        let mut pollfd = libc::pollfd {
            fd: self.leader_pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let result = unsafe { libc::poll(&mut pollfd, 1, -1) };
            if result > 0 {
                break;
            }
            if result < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error).context("waiting for PTY leader pidfd failed");
            }
        }
        // 清理和回收串行，防止并发停止向已被复用的会话编号发送信号。
        let mut reaped = self
            .leader_reaped
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let cleanup = self.clean_session();
        let status = child.wait();
        *reaped = true;
        cleanup?;
        let status = status.context("waiting for PTY child failed")?;
        Ok(ExitInfo {
            code: Some(status.exit_code() as i32),
            signal: status.signal().map(str::to_owned),
            stopped: false,
        })
    }
}

#[cfg(target_os = "linux")]
fn record_cleanup_failure(failures: &mut Vec<String>, error: impl std::fmt::Display) {
    let message = error.to_string();
    if !failures.contains(&message) {
        failures.push(message);
    }
}

fn report_cleanup_failures(failures: Vec<String>) -> Result<()> {
    anyhow::ensure!(
        failures.is_empty(),
        "PTY 会话部分成员清理失败：{}",
        failures.join("；")
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_pidfd(pid: libc::pid_t) -> std::io::Result<File> {
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as libc::c_int };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(raw) })
}

#[cfg(target_os = "linux")]
fn send_pidfd_signal(pidfd: &File, signal: libc::c_int) -> std::io::Result<()> {
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
fn pidfd_exited(pidfd: &File) -> Result<bool> {
    let mut descriptor = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let result = unsafe { libc::poll(&mut descriptor, 1, 0) };
    if result < 0 {
        return Err(std::io::Error::last_os_error()).context("polling PTY pidfd failed");
    }
    Ok(result > 0 && descriptor.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
}

pub(super) fn spawn(
    spec: &CreateSpec,
    overrides: &[(&str, &std::ffi::OsStr)],
) -> Result<PlatformSession> {
    spawn_with_environment(spec, overrides, true)
}

#[cfg(target_os = "linux")]
pub(super) fn spawn_private(
    spec: &CreateSpec,
    environment: &std::collections::BTreeMap<String, std::ffi::OsString>,
) -> Result<PlatformSession> {
    spec.validate()?;
    let vars: Vec<_> = environment
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_os_str()))
        .collect();
    spawn_with_environment(spec, &vars, false)
}

fn spawn_with_environment(
    spec: &CreateSpec,
    overrides: &[(&str, &std::ffi::OsStr)],
    inherit: bool,
) -> Result<PlatformSession> {
    let pty = native_pty_system();
    let pair = pty.openpty(PtySize {
        rows: spec.rows,
        cols: spec.cols,
        pixel_width: 0,
        pixel_height: 0,
    })?;
    let cwd = match spec.cwd.as_deref() {
        Some(cwd) => {
            let path = Path::new(cwd)
                .canonicalize()
                .with_context(|| format!("无法访问 PTY 工作目录 {cwd:?}"))?;
            if !path.is_dir() {
                anyhow::bail!("PTY 工作目录不是目录: {cwd:?}");
            }
            path
        }
        None => std::env::current_dir().context("无法读取 Runner 工作目录")?,
    };
    let requested_program = Path::new(&spec.program);
    let program = if requested_program.is_absolute() {
        requested_program.to_path_buf()
    } else if requested_program.components().count() > 1 {
        cwd.join(requested_program)
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| {
                if directory.is_absolute() {
                    directory.join(requested_program)
                } else {
                    cwd.join(directory).join(requested_program)
                }
            })
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| cwd.join(requested_program))
    };
    let program = program
        .canonicalize()
        .with_context(|| format!("无法解析 PTY 程序路径 {:?}", spec.program))?;
    if !program.is_file() {
        anyhow::bail!("PTY 程序不是普通文件: {:?}", spec.program);
    }
    let mut command = CommandBuilder::new(program);
    if !inherit {
        command.env_clear();
    }
    for &(name, value) in overrides {
        command.env(name, value);
    }
    command.args(spec.args.iter());
    command.cwd(cwd);
    let reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    #[cfg(target_os = "linux")]
    {
        let probe = open_pidfd(std::process::id() as libc::pid_t)
            .context("Linux 无法使用 pidfd 管理 PTY 会话")?;
        send_pidfd_signal(&probe, 0).context("Linux 无法通过 pidfd 向 PTY 进程发送信号")?;
    }
    let slave = pair.slave;
    #[cfg(target_os = "linux")]
    let mut child = crate::container::spawn_as_game(move || slave.spawn_command(command))
        .with_context(|| format!("以运行身份启动 PTY 程序 {:?} 失败", spec.program))?;
    #[cfg(not(target_os = "linux"))]
    let mut child = slave
        .spawn_command(command)
        .with_context(|| format!("启动 PTY 程序 {:?} 失败", spec.program))?;
    #[cfg(not(target_os = "linux"))]
    drop(slave);
    let pid = child
        .process_id()
        .context("PTY child has no process identity")?;
    let session_id = pid as libc::pid_t;
    // portable-pty 在 exec 前建立新会话；不能用可变化的前台进程组作身份锚点。
    if unsafe { libc::getsid(session_id) } != session_id {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("PTY child is not the leader of its controlling session");
    }
    #[cfg(target_os = "linux")]
    let leader_pidfd = match open_pidfd(session_id) {
        Ok(pidfd) => pidfd,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("无法取得 PTY 会话首进程的 pidfd");
        }
    };
    let concrete_control = Arc::new(Control {
        master: Mutex::new(pair.master),
        #[cfg(not(target_os = "linux"))]
        process_group: session_id,
        session_id,
        #[cfg(target_os = "linux")]
        leader_pidfd,
        leader_reaped: Mutex::new(false),
    });
    let control: Arc<dyn PlatformControl> = concrete_control.clone();
    let wait: Box<dyn FnOnce() -> Result<ExitInfo> + Send> = Box::new(move || {
        #[cfg(target_os = "linux")]
        {
            concrete_control.wait_leader_and_cleanup(child)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let status = child.wait().context("waiting for PTY child failed")?;
            *concrete_control
                .leader_reaped
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = true;
            Ok(ExitInfo {
                code: Some(status.exit_code() as i32),
                signal: status.signal().map(str::to_owned),
                stopped: false,
            })
        }
    });
    Ok(PlatformSession {
        pid,
        reader,
        writer,
        control,
        wait,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{RunRef, RunState, Session};
    use std::process::{Command, Stdio};
    use uuid::Uuid;

    fn shell(script: &str, cwd: &Path) -> Arc<Session> {
        Session::spawn(&shell_spec(script, cwd)).expect("spawn Bash in a real PTY session")
    }

    fn shell_spec(script: &str, cwd: &Path) -> CreateSpec {
        CreateSpec {
            operation_key: Uuid::new_v4(),
            program: "bash".into(),
            args: vec!["-c".into(), script.into()],
            cwd: Some(cwd.to_string_lossy().into_owned()),
            cols: 80,
            rows: 24,
        }
    }

    fn wait_for_output(session: &Session, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, _, _, chunks) = session.output_after(0, crate::model::OUTPUT_CAPACITY_BYTES);
            let text = String::from_utf8_lossy(
                &chunks
                    .into_iter()
                    .flat_map(|chunk| chunk.bytes)
                    .collect::<Vec<_>>(),
            )
            .into_owned();
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PTY output {needle:?}; got {text:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_finish(session: &Session) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while session.info().state == RunState::Running || !session.output_drained() {
            assert!(
                Instant::now() < deadline,
                "PTY session did not finish and drain: {:?}",
                session.info()
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !session.output_drain_unavailable(),
            "PTY output drain failed"
        );
    }

    fn pidfd_for(pid: libc::pid_t) -> File {
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as libc::c_int };
        assert!(
            raw >= 0,
            "pidfd_open({pid}) failed: {}",
            std::io::Error::last_os_error()
        );
        unsafe { File::from_raw_fd(raw) }
    }

    fn exited(pidfd: &File) -> bool {
        pidfd_exited(pidfd).expect("poll pidfd")
    }

    fn parse_background_pid(output: &str) -> libc::pid_t {
        output
            .lines()
            .find_map(|line| {
                line.split_once("BG:")
                    .and_then(|(_, value)| value.split_whitespace().next()?.parse().ok())
            })
            .expect("Bash printed its background child PID")
    }

    #[test]
    fn stop_kills_only_original_pty_session_and_preserves_unrelated_process() {
        let cwd = tempfile::tempdir().unwrap();
        let session = shell(
            "set -m; sleep 60 & echo BG:$! PG:$(ps -o pgid= -p $! | tr -d ' ') SID:$(ps -o sid= -p $$ | tr -d ' '); wait",
            cwd.path(),
        );
        let output = wait_for_output(&session, "BG:");
        let background_pid = parse_background_pid(&output);
        let value = |key: &str| {
            output
                .lines()
                .find_map(|line| {
                    line.split_once(key).and_then(|(_, value)| {
                        value.split_whitespace().next()?.parse::<libc::pid_t>().ok()
                    })
                })
                .expect("Bash printed the process-group and session identities")
        };
        let background_pgid = value("PG:");
        let session_id = value("SID:");
        assert_eq!(session.pid(), Some(session_id as u32));
        assert_eq!(unsafe { libc::getsid(background_pid) }, session_id);
        assert_ne!(
            background_pgid, session_id,
            "background job should use a separate process group"
        );
        let background_pidfd = pidfd_for(background_pid);
        let mut unrelated = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn unrelated control process");
        let unrelated_pidfd = pidfd_for(unrelated.id() as libc::pid_t);

        session.stop().expect("send stop to the PTY session");
        wait_for_finish(&session);
        assert!(
            exited(&background_pidfd),
            "Bash background child survived session Stop"
        );
        assert!(
            !exited(&unrelated_pidfd),
            "Stop signaled a process outside the original PTY session"
        );

        unrelated.kill().ok();
        unrelated.wait().ok();
    }

    #[test]
    fn natural_leader_exit_kills_background_session_member_and_keeps_exit_code() {
        let cwd = tempfile::tempdir().unwrap();
        let session = shell("sleep 60 & echo BG:$!; sleep 1; exit 37", cwd.path());
        let output = wait_for_output(&session, "BG:");
        let background_pid = parse_background_pid(&output);
        let background_pidfd = pidfd_for(background_pid);
        wait_for_finish(&session);

        let info = session.info();
        assert_eq!(info.state, RunState::Exited);
        assert_eq!(info.exit.as_ref().and_then(|exit| exit.code), Some(37));
        assert!(
            exited(&background_pidfd),
            "background PTY holder survived leader natural exit"
        );
        let output = wait_for_output(&session, "BG:");
        assert!(
            output.contains("BG:"),
            "tail output was lost before exit became observable"
        );
    }

    #[test]
    fn session_cleanup_uses_the_controlling_tty_session_identity() {
        let cwd = tempfile::tempdir().unwrap();
        let run = RunRef {
            instance_id: "process.native:test-instance".into(),
            run_id: Uuid::new_v4(),
        };
        let spec = shell_spec(
            "printf 'SID:%s PGID:%s TTY:%s\\n' \"$(ps -o sid= -p $$ | tr -d ' ')\" \"$(ps -o pgid= -p $$ | tr -d ' ')\" \"$(tty)\"; sleep 60",
            cwd.path(),
        );
        let session = Session::spawn_bound(&spec, run.clone()).unwrap();
        assert_eq!(session.info().run, run);
        let output = wait_for_output(&session, "SID:");
        assert!(
            output.contains("/dev/pts/"),
            "child did not receive a real controlling PTY: {output}"
        );
        session.stop().unwrap();
        wait_for_finish(&session);
        let mut session_ids = output
            .lines()
            .find_map(|line| {
                let values = line.split_whitespace().collect::<Vec<_>>();
                (values.len() >= 3 && values[0].starts_with("SID:"))
                    .then(|| (values[0].to_owned(), values[1].to_owned()))
            })
            .expect("Bash emitted SID and PGID");
        session_ids.0 = session_ids.0.trim_start_matches("SID:").to_owned();
        session_ids.1 = session_ids.1.trim_start_matches("PGID:").to_owned();
        assert_eq!(
            session_ids.0, session_ids.1,
            "PTY shell is not session/process-group leader: {session_ids:?}"
        );
    }
}
