mod files;
mod marker;
#[cfg(windows)]
mod spawn_windows;

use crate::{
    PROTOCOL_VERSION, ipc,
    model::now_ms,
    service::Service,
    store,
    wire::{Answer, Command},
};
use anyhow::{Context, Result, anyhow, ensure};
pub(crate) use files::private_directory;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const CONTROL: Duration = Duration::from_secs(4);
const STEP: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Starting,
    Running,
    Retiring,
    Stopped,
    Lost,
}

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Owner {
    protocol: u32,
    node_id: Uuid,
    owner_id: Uuid,
    state: Phase,
    pid: u32,
    started_at_unix_ms: u64,
}

#[derive(Clone)]
pub struct Link {
    pub state: PathBuf,
    node: Uuid,
    owner: Uuid,
    resource_protocol: u32,
    pub stop_control: bool,
    pub event_policy: bool,
    pub scheduled_control: bool,
    pub cpu_cores: bool,
    pub java_home: bool,
    pub jdk_guard: bool,
    pub storage_quota_version: u32,
}
impl Link {
    pub fn supports_resources(&self) -> bool {
        self.resource_protocol == crate::wire::RESOURCE_PROTOCOL
    }

    pub async fn request(
        &self,
        command: Command,
        timeout: Duration,
    ) -> Result<Answer, ipc::TransportError> {
        ipc::request(&self.state, self.node, self.owner, command, timeout).await
    }

    pub async fn request_with_cancel(
        &self,
        command: Command,
        timeout: Duration,
        cancellation: impl Future<Output = ()>,
    ) -> Result<Answer, ipc::TransportError> {
        ipc::request_with_cancel(
            &self.state,
            self.node,
            self.owner,
            command,
            timeout,
            cancellation,
        )
        .await
    }
}

fn claim(state: &Path, node: Uuid) -> Result<Option<Owner>> {
    let path = transient(state).join("owner.json");
    let owner: Option<Owner> = store::read_json(&path)?;
    if let Some(owner) = &owner {
        ensure!(
            owner.protocol == PROTOCOL_VERSION && owner.node_id == node && !owner.owner_id.is_nil(),
            "现有原生 Runner 身份或协议不匹配"
        );
    }
    Ok(owner)
}

fn transient(state: &Path) -> PathBuf {
    state.join("process-native")
}
fn open_runner_lock(dir: &Path, create: bool) -> Result<File> {
    let path = dir.join("runner.lock");
    if let Ok(meta) = fs::symlink_metadata(&path) {
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "Runner 生命周期锁不是普通文件"
        );
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.file_attributes() & 0x400 == 0,
            "Runner 生命周期锁不是普通文件"
        );
        Ok(file)
    }
    #[cfg(unix)]
    {
        let file = opts.open(path)?;
        ensure!(file.metadata()?.is_file(), "Runner 生命周期锁不是普通文件");
        Ok(file)
    }
}

async fn lock(state: &Path, deadline: Instant) -> Result<File> {
    let file = files::activation_lock(state)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                sleep(STEP).await
            }
            Err(error) => return Err(error).context("不能锁定原生 Runner 激活状态"),
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_marker(state: &Path, name: &str, expected: &[u8]) -> Result<bool> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let directory = state
        .parent()
        .context("节点状态目录没有上级目录")?
        .join(".gsm-setup");
    let path = directory.join(name);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("不能读取原生进程 systemd 登记"),
    };
    let parent = fs::symlink_metadata(&directory)?;
    ensure!(
        parent.is_dir() && parent.uid() == 0 && parent.mode() & 0o022 == 0,
        "原生进程 systemd 登记目录不受保护"
    );
    let protected = |meta: &fs::Metadata| {
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0 && meta.nlink() == 1
    };
    ensure!(
        protected(&meta),
        "原生进程 systemd 登记文件不受保护：{name}"
    );
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    ensure!(
        protected(&opened) && opened.ino() == meta.ino() && opened.dev() == meta.dev(),
        "原生进程 systemd 登记文件已变化：{name}"
    );
    let mut bytes = Vec::new();
    file.take(128).read_to_end(&mut bytes)?;
    ensure!(bytes == expected, "原生进程 systemd 登记内容不兼容：{name}");
    Ok(true)
}

fn resources_registered(state: &Path) -> bool {
    #[cfg(windows)]
    {
        let _ = state;
        false
    }
    #[cfg(target_os = "linux")]
    match linux_marker(
        state,
        "process-native-resources",
        b"gsm-process-native-cgroup-v1\n",
    ) {
        Ok(registered) => registered,
        Err(error) => {
            eprintln!("WARN process-native 委派登记未确认，继续原有运行：{error:#}");
            false
        }
    }
}

fn systemd(state: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        if linux_marker(
            state,
            "process-native-systemd",
            b"gsm-process-native-systemd-v1\n",
        )? {
            return Ok(true);
        }
        ensure!(
            std::env::var("GSM_TERMINAL_ACTIVATION").as_deref() != Ok("systemd"),
            "正式 Linux 节点缺少原生 Runner 的独立 systemd 登记"
        );
    }
    #[cfg(windows)]
    let _ = state;
    Ok(false)
}

// 调用方持有激活锁。遗失证明只确认 Runner 消失，绝不认领它的业务进程。
async fn recover_slot(
    state: &Path,
    dir: &Path,
    node: Uuid,
    previous: Option<&Owner>,
) -> Result<()> {
    let lifetime = open_runner_lock(dir, previous.is_none())?;
    lifetime
        .try_lock()
        .context("原 Runner 生命周期锁仍被占用")?;
    ensure!(
        claim(state, node)?.as_ref() == previous,
        "原 Runner 身份已变化"
    );
    ensure!(
        !files::systemd_pending(dir)?,
        "存在未确认的 systemd 激活请求"
    );
    let dev = files::dev_intent(dir, node)?;
    ensure!(
        ipc::endpoint_absent(state, node).await?,
        "原 Runner IPC 端点仍接受连接"
    );
    ensure!(
        claim(state, node)?.as_ref() == previous
            && files::dev_intent(dir, node)? == dev
            && !files::systemd_pending(dir)?,
        "所有者或激活请求已变化"
    );
    ipc::clear_absent_endpoint(state)?;
    if dev.is_some() {
        files::clear_dev_intent(dir)?;
    }
    if let Some(previous) = previous
        && !matches!(previous.state, Phase::Stopped | Phase::Lost)
    {
        let mut lost = previous.clone();
        lost.state = Phase::Lost;
        let history = store::directory(state).join("lost-owners");
        private_directory(&store::directory(state))?;
        private_directory(&history)?;
        store::atomic_json(&history.join(format!("{}.json", lost.owner_id)), &lost)?;
        store::atomic_json(&dir.join("owner.json"), &lost)?;
    }
    Ok(())
}

fn require_terminal(supported: bool) -> Result<()> {
    ensure!(
        supported,
        "旧原生 Runner 不提供 PTY，保留现有运行。请先停止原生实例，再通过安装菜单单独卸载原生进程插件以退役旧 Runner，最后选装并启用新版"
    );
    Ok(())
}

pub async fn start(state: &Path) -> Result<Link> {
    let state = state.canonicalize().context("无法解析节点状态目录")?;
    let mut deadline = Instant::now() + CONTROL;
    let guard = lock(&state, deadline).await?;
    let node = marker::read_node_identity(&state)?.node_id;
    let dir = transient(&state);
    private_directory(&dir)?;
    files::mark_managed(&state)?;
    let container = cfg!(target_os = "linux")
        && std::env::var("GSM_CONTAINER_ACTIVATION").as_deref() == Ok("1");
    let systemd = !container && systemd(&state)?;
    let managed = systemd || container;
    let mut old = claim(&state, node)?;
    if let Some(owner) = &old
        && owner.state == Phase::Running
        && let Ok(hello) = ipc::hello(&state, node, owner.owner_id).await
    {
        require_terminal(hello.terminal_attach)?;
        let update_environment = systemd
            && resources_registered(&state)
            && hello.resource_protocol == crate::wire::RESOURCE_PROTOCOL
            && !hello.resource_environment;
        let retired = if hello.resource_protocol == 0
            || update_environment
            || !hello.stop_control
            || !hello.scheduled_control
            || !hello.create_id
            || !hello.cpu_cores
            || !hello.native_interrupt
            || (cfg!(windows) && !hello.native_console_input)
            || !hello.java_home
            || !hello.jdk_guard
            || !hello.resolve_save
            || hello.storage_quota_version == 0
        {
            // 只在 Worker 激活时尝试一次。旧版 Retire 原子核对活运行与在途操作；不得强制退出。
            match ipc::request(
                &state,
                node,
                owner.owner_id,
                Command::Retire,
                Duration::from_secs(2),
            )
            .await
            {
                Ok(Ok(_)) => true,
                Ok(Err(fault)) if matches!(fault.code, gsm_plugin_sdk::CallCode::Unavailable) => {
                    false
                }
                Ok(Err(fault)) => return Err(anyhow!(fault.message)),
                Err(error) if error.after_dispatch => true,
                Err(error) => return Err(error.source).context("没有向原 Runner 派发协作退役"),
            }
        } else {
            false
        };
        if !retired {
            if files::dev_intent(&dir, node)?.is_some() {
                files::clear_dev_intent(&dir)?;
            }
            return Ok(Link {
                state,
                node,
                owner: owner.owner_id,
                resource_protocol: hello.resource_protocol,
                storage_quota_version: hello.storage_quota_version,
                stop_control: hello.stop_control,
                event_policy: hello.event_policy,
                scheduled_control: hello.scheduled_control,
                cpu_cores: hello.cpu_cores,
                java_home: hello.java_home,
                jdk_guard: hello.jdk_guard,
            });
        }
        wait_retired(&state, &dir, node, owner.owner_id, Instant::now() + CONTROL).await?;
        old = claim(&state, node)?;
        deadline = Instant::now() + CONTROL;
    }
    let stale_owner = old
        .as_ref()
        .is_some_and(|owner| !matches!(owner.state, Phase::Lost | Phase::Stopped));
    if stale_owner || files::dev_intent(&dir, node)?.is_some() {
        recover_slot(&state, &dir, node, old.as_ref()).await?;
    }
    let mut pending = files::activation_pending(&dir)?;
    if managed
        && pending
        && claim(&state, node)?
            .is_none_or(|owner| matches!(owner.state, Phase::Stopped | Phase::Lost))
    {
        files::finish_untriggered_systemd_marker(&dir, node)?;
        pending = files::activation_pending(&dir)?;
    }
    if !pending {
        ensure!(
            ipc::endpoint_absent(&state, node).await?,
            "出现未登记的原生 IPC 所有者"
        );
        let source = std::env::current_exe()?;
        let copy_dir = dir.clone();
        let (path, binary_sha256) =
            tokio::task::spawn_blocking(move || files::version_copy(&source, &copy_dir)).await??;
        if managed {
            files::publish_activation(
                &dir,
                &path,
                &marker::ActivationMarker {
                    protocol: PROTOCOL_VERSION,
                    node_id: node,
                    binary_sha256,
                    request_id: Uuid::new_v4(),
                },
            )?;
        } else {
            let request = files::publish_dev_intent(&dir, node)?;
            if let Err(error) = spawn(&path, &state, node, request) {
                files::clear_dev_intent(&dir)?;
                return Err(error);
            }
        }
    }
    drop(guard);
    loop {
        if let Some(current) = claim(&state, node)?
            && current.state == Phase::Running
            && let Ok(hello) = ipc::hello(&state, node, current.owner_id).await
        {
            require_terminal(hello.terminal_attach)?;
            let _lock = lock(&state, deadline).await?;
            let verified = claim(&state, node)?.context("Runner 所有者记录消失")?;
            ensure!(
                verified.state == Phase::Running && verified.owner_id == current.owner_id,
                "Runner 身份在启动期间变化"
            );
            files::clear_dev_intent(&dir)?;
            return Ok(Link {
                state,
                node,
                owner: current.owner_id,
                resource_protocol: hello.resource_protocol,
                storage_quota_version: hello.storage_quota_version,
                stop_control: hello.stop_control,
                event_policy: hello.event_policy,
                scheduled_control: hello.scheduled_control,
                cpu_cores: hello.cpu_cores,
                java_home: hello.java_home,
                jdk_guard: hello.jdk_guard,
            });
        }
        ensure!(
            Instant::now() < deadline,
            "等待原生 Runner 身份确认超时；保留原激活请求，不重复派发"
        );
        sleep(STEP).await;
    }
}

pub async fn run(
    state: &Path,
    node: Option<Uuid>,
    activate: bool,
    dev_request: Option<Uuid>,
) -> Result<()> {
    let state = state.canonicalize()?;
    let node = match node {
        Some(value) => value,
        None => marker::read_node_identity(&state)?.node_id,
    };
    ensure!(!node.is_nil(), "节点 UUID 不能为空");
    let activation = lock(&state, Instant::now() + CONTROL).await?;
    let dir = transient(&state);
    private_directory(&dir)?;
    let lifetime = open_runner_lock(&dir, true)?;
    lifetime.try_lock().context("已有原生 Runner 所有者")?;
    ensure!(
        claim(&state, node)?.is_none_or(|old| matches!(old.state, Phase::Stopped | Phase::Lost)),
        "旧所有者退役未确认"
    );
    ensure!(
        ipc::endpoint_absent(&state, node).await?,
        "原生 Runner IPC 端点已占用"
    );
    ensure!(
        files::dev_intent(&dir, node)? == dev_request,
        "开发激活请求已撤销、身份不匹配或缺少请求键"
    );
    if !activate {
        ensure!(
            !files::systemd_pending(&dir)?,
            "存在正式 systemd 待激活请求，不能直接启动 Runner"
        );
    }
    if activate {
        let activated =
            marker::read_and_consume(&state, node).context("原生 Runner 激活身份或摘要错误")?;
        eprintln!(
            "INFO process-native activation {} {}",
            activated.marker.request_id,
            activated.binary.display()
        );
    }
    let mut owner = Owner {
        protocol: PROTOCOL_VERSION,
        node_id: node,
        owner_id: Uuid::new_v4(),
        state: Phase::Starting,
        pid: std::process::id(),
        started_at_unix_ms: now_ms(),
    };
    let record = dir.join("owner.json");
    store::atomic_json(&record, &owner)?;
    if dev_request.is_some() {
        files::clear_dev_intent(&dir)?;
    }
    ipc::clear_absent_endpoint(&state)?;
    let prepared = (|| {
        #[cfg(target_os = "linux")]
        let delegated = activate
            && std::env::var("GSM_NATIVE_RESOURCE_DELEGATION").as_deref() == Ok("systemd")
            && systemd(&state)?
            && resources_registered(&state);
        #[cfg(not(target_os = "linux"))]
        let delegated = false;
        Ok::<_, anyhow::Error>((
            Arc::new(Service::open(&state, owner.owner_id, delegated)?),
            ipc::Listener::bind(&state, node)?,
        ))
    })();
    let (service, listener) = match prepared {
        Ok(value) => value,
        Err(error) => {
            owner.state = Phase::Stopped;
            store::atomic_json(&record, &owner)?;
            return Err(error);
        }
    };
    owner.state = Phase::Running;
    store::atomic_json(&record, &owner)?;
    drop(activation);
    #[cfg(target_os = "linux")]
    let result = if std::env::var_os("GSM_GAME_UID").is_some() {
        tokio::select! {
            result = listener.run(service.clone(), node, owner.owner_id) => result.map_err(anyhow::Error::from),
            result = container_control(service.clone()) => result,
        }
    } else {
        listener
            .run(service, node, owner.owner_id)
            .await
            .map_err(anyhow::Error::from)
    };
    #[cfg(not(target_os = "linux"))]
    let result = listener.run(service, node, owner.owner_id).await;
    result?;
    owner.state = Phase::Retiring;
    store::atomic_json(&record, &owner)?;
    owner.state = Phase::Stopped;
    store::atomic_json(&record, &owner)?;
    lifetime.unlock()?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn container_control(service: Arc<Service>) -> Result<()> {
    use std::os::fd::AsFd;
    use tokio::io::AsyncReadExt;
    let socket =
        std::os::unix::net::UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    socket.set_nonblocking(true)?;
    let mut socket = tokio::net::UnixStream::from_std(socket)?;
    let mut ready = false;
    loop {
        match socket
            .read_u8()
            .await
            .context("容器运行入口断开，不能确认整体停机")?
        {
            b'R' if !ready => {
                let boot_id = std::env::var("GSM_CONTAINER_BOOT")?;
                service
                    .dispatch(Command::AgentBoot { boot_id }, false)
                    .map_err(|fault| anyhow!("容器自启策略处理失败：{}", fault.message))?;
                ready = true;
            }
            b'D' => service.container_drain(),
            b'S' => return tokio::task::spawn_blocking(move || service.container_stop()).await?,
            _ => anyhow::bail!("容器运行入口发出无效或重复的生命周期通知"),
        }
    }
}

// 调用方持有激活锁，退出证明须同时核对所有者、端点与生命周期锁。
async fn wait_retired(
    state: &Path,
    dir: &Path,
    node: Uuid,
    owner: Uuid,
    deadline: Instant,
) -> Result<()> {
    loop {
        let current = claim(state, node)?.context("正在退役的原生 Runner 记录消失")?;
        ensure!(
            current.owner_id == owner,
            "退役过程中原生 Runner 身份已变化"
        );
        if current.state == Phase::Stopped && ipc::endpoint_absent(state, node).await? {
            let held = open_runner_lock(dir, false)?;
            match held.try_lock() {
                Ok(()) => return Ok(()),
                Err(std::fs::TryLockError::WouldBlock) => (),
                Err(error) => return Err(error.into()),
            }
        }
        ensure!(
            Instant::now() < deadline,
            "没有收到原生 Runner 干净退役证明"
        );
        sleep(STEP).await;
    }
}

pub async fn owner_command(mode: &str, state: &Path) -> Result<()> {
    ensure!(
        matches!(mode, "check" | "retire"),
        "所有者命令必须为 check 或 retire"
    );
    let state = state.canonicalize()?;
    let deadline = Instant::now() + CONTROL;
    let _guard = lock(&state, deadline).await?;
    let node = marker::read_node_identity(&state)?.node_id;
    let dir = transient(&state);
    if !files::existing_directory(&dir)? {
        ensure!(
            ipc::endpoint_absent(&state, node).await?,
            "未登记原生 Runner 的端点在线"
        );
        return Ok(());
    }
    ensure!(
        !files::activation_pending(&dir)?,
        "原生 Runner 存在尚未确认的激活请求"
    );
    if let Some(owner) = claim(&state, node)? {
        if owner.state != Phase::Stopped {
            ensure!(
                owner.state == Phase::Running,
                "原生 Runner 未确认在线或退役"
            );
            let command = if mode == "retire" {
                Command::Retire
            } else {
                Command::Check
            };
            match ipc::request(
                &state,
                node,
                owner.owner_id,
                command,
                Duration::from_secs(2),
            )
            .await
            {
                Ok(Ok(_)) => (),
                Ok(Err(fault)) => return Err(anyhow!(fault.message)),
                Err(error) if mode == "retire" && error.after_dispatch => (),
                Err(error) => return Err(error.source).context("无法确认原生 Runner 可退役"),
            }
            if mode == "check" {
                return Ok(());
            }
        }
        wait_retired(&state, &dir, node, owner.owner_id, deadline).await?;
    } else {
        ensure!(
            ipc::endpoint_absent(&state, node).await?,
            "原生 Runner 端点存在但没有所有者记录"
        );
        if dir.join("runner.lock").exists() {
            open_runner_lock(&dir, false)?
                .try_lock()
                .context("原生 Runner 生命周期锁仍被持有")?;
        }
    }
    if mode == "retire" {
        loop {
            match files::remove_retired(&dir) {
                Ok(()) => break,
                Err(_) if cfg!(windows) && Instant::now() < deadline => sleep(STEP).await,
                Err(error) => return Err(error).context("无法清理已退役的原生 Runner 载荷"),
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
use spawn_windows::spawn;
#[cfg(unix)]
fn spawn(binary: &Path, state: &Path, node: Uuid, request: Uuid) -> Result<()> {
    use std::{
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };
    let mut command = Command::new(binary);
    command
        .args(["runner", "--state"])
        .arg(state)
        .arg("--node-id")
        .arg(node.to_string())
        .arg("--dev-request")
        .arg(request.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn().context("不能独立启动开发原生 Runner")?;
    // spawn 已确认，不可把回收线程创建失败当成从未派发。
    let _ = std::thread::Builder::new()
        .name("native-runner-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn container_worker_reconnects_to_the_same_live_run() -> Result<()> {
        use serde_json::json;
        if std::env::var_os("GSM_RECONNECT_FIXTURE").is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .env("GSM_RECONNECT_FIXTURE", "1")
                .env("GSM_CONTAINER_ACTIVATION", "1")
                .env("GSM_TERMINAL_ACTIVATION", "systemd")
                .args([
                    "--exact",
                    "activation::tests::container_worker_reconnects_to_the_same_live_run",
                ])
                .status()?;
            ensure!(status.success(), "容器 Runner 接回测试失败");
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        let node = Uuid::new_v4();
        store::atomic_json(&state.join("node-identity.json"), &json!({"nodeId":node}))?;
        let activate = transient(state).join("activate");
        let runner = async {
            while !activate.exists() {
                sleep(STEP).await;
            }
            run(state, None, true, None).await
        };
        async fn call(link: &Link, command: Command) -> Result<serde_json::Value> {
            link.request(command, CONTROL)
                .await
                .map_err(|e| e.source)?
                .map_err(|e| anyhow!(e.message))
        }
        let worker = async {
            let link = start(state).await?;
            let owner = link.owner;
            let request = |action: &str, input, key| Command::Invoke {
                action: action.to_owned(),
                input,
                task_id: key,
            };
            let input = json!({"name":"fixture", "config":{"mode":"native","program":"/bin/sleep","args":["20"]}});
            let created = call(&link, request("instance.save", input, None)).await?;
            let target = json!({"instanceId":created["instanceId"]});
            let started = call(
                &link,
                request("instance.start", target.clone(), Some("start".into())),
            )
            .await?;
            drop(link);
            let (a, b) = tokio::try_join!(start(state), start(state))?;
            assert_eq!((a.owner, b.owner), (owner, owner));
            for link in [&a, &b] {
                let current = call(link, request("instance.get", target.clone(), None)).await?;
                assert_eq!(current["run"]["runId"], started["run"]["runId"]);
                assert_eq!(current["run"]["pid"], started["run"]["pid"]);
                assert_eq!(current["state"], "running");
            }
            assert!(!activate.exists() && !transient(state).join("activate.dev").exists());
            let stop = json!({"instanceId":created["instanceId"], "runId":started["run"]["runId"]});
            call(
                &a,
                request("instance.stopGracefully", stop, Some("stop".into())),
            )
            .await?;
            call(&b, Command::Retire).await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(runner, worker)
        })
        .await??;
        assert!(claim(state, node)?.is_some_and(|o| o.state == Phase::Stopped));
        Ok(())
    }

    #[tokio::test]
    async fn released_owner_is_archived_but_held_lock_is_not_bypassed() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().canonicalize().unwrap();
        let dir = transient(&state);
        private_directory(&dir).unwrap();
        let node = Uuid::new_v4();
        let previous = Owner {
            protocol: PROTOCOL_VERSION,
            node_id: node,
            owner_id: Uuid::new_v4(),
            state: Phase::Running,
            pid: 7,
            started_at_unix_ms: 1,
        };
        let _activation = lock(&state, Instant::now() + CONTROL).await.unwrap();
        let held = open_runner_lock(&dir, true).unwrap();
        held.try_lock().unwrap();
        store::atomic_json(&dir.join("owner.json"), &previous).unwrap();
        assert!(
            recover_slot(&state, &dir, node, Some(&previous))
                .await
                .is_err()
        );
        held.unlock().unwrap();
        drop(held);
        #[cfg(unix)]
        {
            let path = dir.join("runner.sock");
            fs::write(&path, "keep").unwrap();
            assert!(
                recover_slot(&state, &dir, node, Some(&previous))
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), b"keep");
            fs::remove_file(&path).unwrap();
            let held_socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
            assert!(
                recover_slot(&state, &dir, node, Some(&previous))
                    .await
                    .is_err()
            );
            drop(held_socket);
        }
        recover_slot(&state, &dir, node, Some(&previous))
            .await
            .unwrap();
        assert!(claim(&state, node).unwrap().is_some_and(|lost| lost.state == Phase::Lost && lost.owner_id == previous.owner_id));
        assert!(
            store::directory(&state)
                .join("lost-owners")
                .join(format!("{}.json", previous.owner_id))
                .is_file()
        );
        assert!(!dir.join("runner.sock").exists());
    }

    #[tokio::test]
    async fn revoked_development_request_cannot_claim_runner() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().canonicalize().unwrap();
        let dir = transient(&state);
        private_directory(&dir).unwrap();
        let node = Uuid::new_v4();
        let request = files::publish_dev_intent(&dir, node).unwrap();
        {
            let _activation = lock(&state, Instant::now() + CONTROL).await.unwrap();
            recover_slot(&state, &dir, node, None).await.unwrap();
        }
        let replacement = files::publish_dev_intent(&dir, node).unwrap();
        assert_ne!(request, replacement);
        let error = run(&state, Some(node), false, Some(request))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("撤销"));
        assert_eq!(files::dev_intent(&dir, node).unwrap(), Some(replacement));
        assert!(claim(&state, node).unwrap().is_none());
    }
}
