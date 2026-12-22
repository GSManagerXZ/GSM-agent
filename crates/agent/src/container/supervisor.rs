use super::update::Updates;
use super::*;
use gsm_release_package::maintenance::FileBundleOutcome;
use std::{
    io::Write,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    time::Instant,
};
use tokio::signal::unix::{SignalKind, signal};

fn command(binary: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_clear().stdin(Stdio::null()).current_dir("/");
    for key in ["PATH", "LANG", "LC_ALL", "TZ"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd
}

pub(super) fn unprivileged(binary: &Path, real: u32, effective: u32, gid: u32) -> Command {
    let mut cmd = command(binary);
    // 双身份 exec 前设置 NNP 会被内核还原为真实 UID。Runner 只执行下方已钉住的
    // 无特权映像，在进入运行时前设置 NNP；其余进程在 exec 前设置。
    unsafe {
        cmd.pre_exec(move || {
            if (real == effective && libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0)
                || libc::syscall(libc::SYS_setgroups, 0, std::ptr::null::<libc::gid_t>()) != 0
                || libc::syscall(libc::SYS_setresgid, gid, gid, gid) != 0
                || libc::syscall(libc::SYS_setresuid, real, effective, effective) != 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::umask(0o007);
            Ok(())
        });
    }
    cmd
}

struct Agent {
    child: Child,
    notice: UnixStream,
    activating: bool,
    confirmed: bool,
    ready: bool,
}

fn start_agent(options: &Options, state: &Path, boot: &Bootstrap) -> Result<Agent> {
    let (mut parent, child) = UnixStream::pair()?;
    let message = serde_json::to_vec(boot)?;
    parent.write_all(&(message.len() as u32).to_be_bytes())?;
    parent.write_all(&message)?;
    parent.set_nonblocking(true)?;
    let mut cmd = unprivileged(
        &std::env::current_exe()?,
        options.agent_uid,
        options.agent_uid,
        options.data_gid,
    );
    for key in ["GSM_CONTAINER_JDK_ROOT", "GSM_CONTAINER_STEAMCMD_DIRECTORY"] {
        if let Some(dir) = std::env::var_os(key) {
            cmd.env(key, dir);
        }
    }
    cmd.arg("--state")
        .arg(state)
        .arg("serve")
        .arg("--listen")
        .arg(options.listen.to_string())
        .env("GSM_TERMINAL_ACTIVATION", "container")
        .stdin(Stdio::from(OwnedFd::from(child.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(child)));
    if let Some(address) = &options.advertise {
        cmd.arg("--advertise").arg(address);
    }
    Ok(Agent {
        child: cmd.spawn().context("启动容器 Agent 失败")?,
        notice: parent,
        activating: false,
        confirmed: false,
        ready: false,
    })
}

struct Runner {
    child: Child,
    control: UnixStream,
    announced: bool,
}

fn activate(options: &Options, state: &Path, name: &str, boot: &str) -> Result<Option<Runner>> {
    let path = state.join(name).join("activate");
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(file) => file,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == options.agent_uid && meta.mode() & 0o6077 == 0,
        "{name} 激活对象不是管理身份私有的普通程序"
    );
    let caps = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            c"security.capability".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    ensure!(
        caps < 0
            && matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENODATA | libc::EOPNOTSUPP)
            ),
        "{name} 激活程序携带文件能力或无法核实，拒绝启动"
    );
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let (control, input) = UnixStream::pair()?;
    let mut runner = unprivileged(
        &pinned,
        options.game_uid,
        options.agent_uid,
        options.data_gid,
    );
    if let Some(dir) = std::env::var_os("GSM_CONTAINER_JDK_ROOT") {
        runner.env("GSM_CONTAINER_JDK_ROOT", dir);
    }
    let child = runner
        .arg("container-runner")
        .arg("--activate")
        .arg("--state")
        .arg(state)
        .current_dir("/data")
        .env("HOME", "/data")
        .env("GSM_GAME_UID", options.game_uid.to_string())
        .env("GSM_CONTAINER_BOOT", boot)
        .stdin(Stdio::from(OwnedFd::from(input)))
        .spawn()
        .with_context(|| format!("启动独立 {name} Runner 失败，原请求未重复派发"))?;
    Ok(Some(Runner {
        child,
        control,
        announced: false,
    }))
}

// 只向当前持有且尚未收割的直属子进程发送信号，不从卷上的 PID 恢复句柄。
fn terminate(child: &mut Child) -> Result<()> {
    if child.try_wait()?.is_none() && unsafe { libc::kill(child.id() as i32, libc::SIGTERM) } != 0 {
        return Err(io::Error::last_os_error()).context("通知直属子进程退出失败");
    }
    Ok(())
}

// 作为 PID 1 时还会接收孤儿进程。先窥视再按号收割，不能抢走直属 Child 的退出回执。
fn reap_orphans(owned: &[u32]) -> Result<()> {
    if std::process::id() != 1 {
        return Ok(());
    }
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } != 0
        {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ECHILD) {
                return Ok(());
            }
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("核对容器孤儿进程失败");
        }
        let pid = unsafe { info.si_pid() };
        if pid <= 0 || owned.contains(&(pid as u32)) {
            return Ok(());
        }
        if unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } < 0 {
            return Err(io::Error::last_os_error()).context("回收容器孤儿进程失败");
        }
    }
}

async fn wait(child: &mut Child, name: &str, seconds: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(
                status.success(),
                "{name} 未正常退出：{status}，请核对运行与存档"
            );
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "等待 {name} 退出超时，未确认正常停机，请核对原运行与存档"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn monitor(
    options: &Options,
    state: &Path,
    boot: &mut Bootstrap,
    updates: &Updates,
    root: &fs::Metadata,
    executor: &mut Child,
    agent: &mut Option<Agent>,
    runners: &mut [Option<Runner>; 2],
) -> Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut reload = signal(SignalKind::hangup())?;
    let cycle = Uuid::new_v4().to_string();
    let mut started = false;
    let mut rollback = None;
    let mut check_at = Instant::now();
    let mut last_failure = None;
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    *agent = Some(start_agent(options, state, boot)?);
    loop {
        tokio::select! {
            _ = term.recv() => return Ok(()),
            _ = interrupt.recv() => return Ok(()),
            _ = reload.recv(), if rollback.is_none() => {
                if let Some(active) = agent { terminate(&mut active.child)?; }
                else {
                    boot.boot_id = Uuid::new_v4().to_string();
                    *agent = Some(start_agent(options, state, boot)?);
                }
            }
            _ = tick.tick() => (),
        }
        let failed = if rollback.is_none() {
            None
        } else if let Some(status) = executor.try_wait()? {
            Some(format!("候选文件执行器退出：{status}"))
        } else if let Some(active) = agent {
            if let Some(status) = active.child.try_wait()? {
                Some(format!("候选 Agent 退出：{status}"))
            } else if Instant::now() >= check_at {
                Some("候选未在时限内通过提交检查".into())
            } else {
                None
            }
        } else {
            Some("候选进程未能启动".into())
        };
        if let Some(reason) = failed {
            last_failure = Some(format!(
                "{reason}，已恢复原文件组合；请核对节点日志后重新预览"
            ));
            if let Some(active) = agent.take() {
                let mut child = active.child;
                terminate(&mut child)?;
                if let Err(error) = wait(&mut child, "候选 Agent", 25).await {
                    ensure!(child.try_wait()?.is_some(), "{error:#}");
                    eprintln!("{error:#}");
                }
            }
            terminate(executor)?;
            if let Err(error) = wait(executor, "候选文件执行器", 5).await {
                ensure!(executor.try_wait()?.is_some(), "{error:#}");
                eprintln!("{error:#}");
            }
            boot.pair = rollback.take().unwrap();
            boot.boot_id = Uuid::new_v4().to_string();
            *executor = start_executor(options, state, boot, updates, root)?;
            *agent = Some(start_agent(options, state, boot)?);
            check_at = Instant::now();
        }
        if let Some(status) = executor.try_wait()? {
            anyhow::bail!("文件执行器意外退出：{status}，节点不再就绪");
        }
        if let Some(active) = agent {
            if let Some(status) = active.child.try_wait()? {
                if !started {
                    anyhow::bail!("Agent 未通过启动确认：{status}，请核对镜像、授权及节点日志");
                }
                if active.ready {
                    eprintln!("Agent 已退出：{status}，仅重启管理进程，保留原 Runner");
                    boot.boot_id = Uuid::new_v4().to_string();
                    *agent = match start_agent(options, state, boot) {
                        Ok(new) => Some(new),
                        Err(error) => {
                            eprintln!(
                                "Agent 重启失败：{error:#}；保留原运行，排查后发送 SIGHUP 重试"
                            );
                            None
                        }
                    };
                } else {
                    eprintln!("Agent 重启未就绪：{status}；保留运行，排查后向入口发送 SIGHUP 重试");
                    *agent = None;
                }
            } else if !active.ready {
                let mut notice = [0];
                match active.notice.read(&mut notice) {
                    Ok(1) if notice == [b'A'] && !active.activating => active.activating = true,
                    Ok(1) if notice == [b'C'] && active.activating && !active.confirmed => {
                        if let Err(error) = updates.commit(boot) {
                            if rollback.is_none() {
                                return Err(error);
                            }
                            eprintln!("文件组合提交失败：{error:#}，恢复原组合");
                            check_at = Instant::now();
                            continue;
                        }
                        // 此后即使确认丢失也不能覆盖已提交事务；下次按原号前滚。
                        rollback = None;
                        boot.previous = Some(boot.pair.transaction.clone());
                        active.confirmed = true;
                        active.notice.write_all(b"C")?;
                        check_at = Instant::now();
                    }
                    Ok(1) if notice == [b'R'] && active.confirmed => {
                        active.ready = true;
                        started = true;
                        eprintln!(
                            "容器 Agent 启动完成 nodeId={} pid={}，请通过 health 核对在线代次",
                            boot.node,
                            active.child.id()
                        );
                    }
                    Ok(0) => (),
                    Ok(_) => anyhow::bail!("Agent 启动回执无效"),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if agent.as_ref().is_some_and(|a| a.ready) && Instant::now() >= check_at {
            check_at = Instant::now() + Duration::from_secs(1);
            if let Some(request) = updates.request(state)? {
                if boot.pair.request.as_ref() == Some(&request) {
                    updates.report(&request, FileBundleOutcome::Applied, None)?;
                } else if request.expected_boot_id != boot.boot_id {
                    updates.report(
                        &request,
                        FileBundleOutcome::RolledBack,
                        Some(last_failure.take().unwrap_or_else(|| {
                            "文件组合交接中断且未提交，启动已核对原组合；请重新预览".into()
                        })),
                    )?;
                } else {
                    let next = match updates.prepare(state, boot, &request) {
                        Ok(pair) => pair,
                        Err(e) => {
                            updates.report(
                                &request,
                                FileBundleOutcome::NoChange,
                                Some(format!("文件组合预检失败，未切换：{e:#}；核对后重新预览")),
                            )?;
                            continue;
                        }
                    };
                    let mut old = agent.take().unwrap();
                    terminate(&mut old.child)?;
                    wait(&mut old.child, "原 Agent", 25).await?;
                    terminate(executor)?;
                    wait(executor, "原文件执行器", 5).await?;
                    rollback = Some(std::mem::replace(&mut boot.pair, next));
                    boot.boot_id = Uuid::new_v4().to_string();
                    check_at = Instant::now() + Duration::from_secs(90);
                    match start_executor(options, state, boot, updates, root) {
                        Ok(new) => {
                            *executor = new;
                            match start_agent(options, state, boot) {
                                Ok(new) => *agent = Some(new),
                                Err(error) => {
                                    eprintln!("启动组合候选 Agent 失败，准备恢复：{error:#}")
                                }
                            }
                        }
                        Err(error) => eprintln!("启动候选执行器失败，准备恢复：{error:#}"),
                    }
                    continue;
                }
            }
        }
        for (slot, name) in runners.iter_mut().zip(["process-native", "terminal-pty"]) {
            if let Some(runner) = slot
                && let Some(status) = runner.child.try_wait()?
            {
                ensure!(
                    status.success(),
                    "{name} Runner 异常退出：{status}，未重发原启动请求"
                );
                *slot = None;
            }
            if slot.is_none() && agent.as_ref().is_some_and(|a| a.activating) {
                *slot = activate(options, state, name, &cycle)?;
            }
            if let Some(runner) = slot
                && name == "process-native"
                && !runner.announced
                && agent.as_ref().is_some_and(|a| a.ready)
            {
                runner.control.write_all(b"R")?;
                runner.announced = true;
            }
        }
        reap_orphans(&[
            executor.id(),
            agent.as_ref().map_or(0, |a| a.child.id()),
            runners[0].as_ref().map_or(0, |r| r.child.id()),
            runners[1].as_ref().map_or(0, |r| r.child.id()),
        ])?;
    }
}

fn start_executor(
    options: &Options,
    state: &Path,
    boot: &Bootstrap,
    updates: &Updates,
    root: &fs::Metadata,
) -> Result<Child> {
    ensure!(
        volumes::register(state, Uuid::parse_str(&boot.node)?, root.dev(), root.ino())?
            == boot.generation,
        "文件执行器启动代次已变化，未开放节点"
    );
    let binary = updates.executable(&boot.pair)?;
    command(&binary)
        .args([
            "--container-node",
            &boot.node,
            "--root",
            "/data",
            "--generation",
            &boot.generation,
        ])
        .arg("--staging")
        .arg(format!(
            ".gsm-file-staging-{}",
            Uuid::parse_str(&boot.generation)?.simple()
        ))
        .arg("--root-dev")
        .arg(root.dev().to_string())
        .arg("--root-ino")
        .arg(root.ino().to_string())
        .arg("--run-uid")
        .arg(options.executor_uid.to_string())
        .arg("--run-gid")
        .arg(options.data_gid.to_string())
        .arg("--peer-uid")
        .arg(options.agent_uid.to_string())
        .spawn()
        .context("启动独立文件执行器失败")
}

pub(super) async fn run(
    options: &Options,
    state: &Path,
    boot: &Bootstrap,
    binary: &Path,
    root: &fs::Metadata,
) -> Result<()> {
    let mut boot = boot.clone();
    let updates = Updates::open(state, options, binary, &mut boot)?;
    let mut executor = start_executor(options, state, &boot, &updates, root)?;
    let mut agent = None;
    let mut runners = [None, None];
    let outcome = monitor(
        options,
        state,
        &mut boot,
        &updates,
        root,
        &mut executor,
        &mut agent,
        &mut runners,
    )
    .await;
    let mut failures = Vec::new();
    let mut record = |result: Result<()>| {
        if let Err(e) = result {
            failures.push(format!("{e:#}"));
        }
    };
    record(outcome);
    if let Some(native) = &mut runners[0] {
        record(
            native
                .control
                .write_all(b"D")
                .context("暂停原生 Runner 变更失败"),
        );
    }
    if let Some(mut active) = agent {
        record(terminate(&mut active.child));
        record(wait(&mut active.child, "Agent", 25).await);
    }
    if let Some(native) = &mut runners[0] {
        record(
            native
                .control
                .write_all(b"S")
                .context("通知原生 Runner 停服失败"),
        );
    }
    if let Some(pty) = &mut runners[1] {
        record(terminate(&mut pty.child));
    }
    for runner in runners.iter_mut().flatten() {
        record(wait(&mut runner.child, "Runner", 20).await);
    }
    record(terminate(&mut executor));
    record(wait(&mut executor, "文件执行器", 5).await);
    ensure!(
        failures.is_empty(),
        "容器未正常结束：{}",
        failures.join("；")
    );
    Ok(())
}
