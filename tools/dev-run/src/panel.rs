use crate::{
    process::{self, Owner},
    release,
    session::{self, Workspace},
    signing::Development,
};
use anyhow::{Context, Result, ensure};
use gsm_release_package::ReleasePublicKey;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    path::PathBuf,
    process::{Command, Stdio},
};

fn owner(workspace: &Workspace) -> Result<Option<Owner>> {
    let record = workspace.home.join("panel-owner.json");
    if !record.try_exists()? {
        return Ok(None);
    }
    let owner: Owner = release::read_json(&record)?;
    let path = workspace.home.join("panels").canonicalize()?;
    ensure!(
        owner.binary_path().starts_with(path),
        "面板进程不属于当前工作区"
    );
    Ok(owner.alive()?.then_some(owner))
}

pub fn logs(workspace: &Workspace) -> PathBuf {
    workspace.home.join("panel-logs")
}

fn show_running(owner: &Owner) -> Result<String> {
    let port = owner.port.context("面板登记缺少监听端口")?;
    let url = format!("http://127.0.0.1:{port}/");
    println!("开发面板：运行中（PID {}），{url}", owner.pid);
    Ok(url)
}

#[derive(Deserialize, Serialize)]
struct Frontend {
    backend: Owner,
    owner: Owner,
}

fn frontend(workspace: &Workspace) -> Result<Option<Frontend>> {
    let path = workspace.home.join("panel-web-owner.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let frontend: Frontend = release::read_json(&path)?;
    Ok(frontend.owner.alive()?.then_some(frontend))
}

pub fn status(workspace: &Workspace) -> Result<()> {
    if let Some(owner) = owner(workspace)? {
        show_running(&owner)?;
    } else {
        println!("开发面板：未运行");
    }
    if let Some(frontend) = frontend(workspace)? {
        println!("开发前端：{}", frontend_url(&frontend.owner)?);
    } else {
        println!("开发前端：未运行");
    }
    println!("日志目录：{}", logs(workspace).display());
    Ok(())
}

pub fn start(workspace: &Workspace, public: Option<&ReleasePublicKey>) -> Result<()> {
    let _session = session::exclusive(&workspace.home.join("panel-session.lock"))?;
    let existing = owner(workspace)?;
    let backend = if let Some(owner) = &existing {
        let port = owner.port.context("面板登记缺少监听端口")?;
        process::http_ready(port, "/api/v1/health").context("已启动的开发面板未就绪")?;
        owner.clone()
    } else {
        let public = match public {
            Some(key) => *key,
            None => Development::resolve()?.public,
        };
        stop_frontend(workspace)?;
        launch_backend(workspace, &public)?
    };
    let frontend = match ensure_frontend(workspace, &backend) {
        Ok(frontend) => frontend,
        Err(error) => {
            if existing.is_none() {
                stop_record(workspace, "panel-owner.json", Some(&backend)).with_context(|| {
                    format!("前端启动失败（{error:#}），未能清理本次启动的后端")
                })?;
            }
            return Err(error);
        }
    };
    show_running(&backend)?;
    let url = frontend_url(&frontend)?;
    println!("开发前端（Vite 热重载）：{url}");
    println!("日志目录：{}", logs(workspace).display());
    process::open_browser(&url);
    Ok(())
}

fn launch_backend(workspace: &Workspace, public: &ReleasePublicKey) -> Result<Owner> {
    let source = release::panel_root(&workspace.root)?;
    let _build = session::exclusive(&workspace.home.join("build.lock"))?;
    let release::PanelBuild { binary, .. } =
        release::build_panel(&source, &workspace.home, public)?;
    let data = workspace.home.join("panel-data");
    let logs = logs(workspace);
    for path in [&data, &logs] {
        fs::create_dir_all(path)?;
        ensure!(
            fs::symlink_metadata(path)?.is_dir()
                && path
                    .canonicalize()?
                    .starts_with(workspace.home.canonicalize()?),
            "开发面板目录指向工作区之外：{}",
            path.display()
        );
    }
    let port = process::port()?;
    let configure = |command: &mut Command| {
        command
            .env_remove(release::SIGNING_KEY_ENV)
            .env("GSM_PANEL_DATA_DIR", &data)
            .env("GSM_PANEL_LISTEN", format!("127.0.0.1:{port}"))
            .env_remove("GSM_PANEL_TLS_CERT")
            .env_remove("GSM_PANEL_TLS_KEY")
            .env_remove("GSM_PANEL_EXTERNAL_HTTPS")
            .env_remove("GSM_PANEL_SETTINGS")
            .env_remove("GSM_PANEL_LAUNCH_ACK");
    };
    let mut init = Command::new(&binary.path);
    configure(&mut init);
    ensure!(
        init.args(["init-admin", "--if-needed"]).status()?.success(),
        "开发面板管理员初始化失败；面板未启动"
    );
    let log = tempfile::Builder::new()
        .prefix("panel-")
        .suffix(".log")
        .tempfile_in(logs)?;
    let (_, log_path) = log.keep()?;
    let file = OpenOptions::new().append(true).open(log_path)?;
    let mut command = process::detached(&binary.path, &data);
    configure(&mut command);
    command
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    let launched = process::launch(
        &mut command,
        &binary.path,
        Some(port),
        "开发面板",
        |pid| {
            let mut probe = Command::new(&binary.path);
            configure(&mut probe);
            let result = probe
                .args(["probe", &pid.to_string(), &binary.version])
                .output()?;
            ensure!(
                result.status.success(),
                "面板未就绪：{}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
            Ok(())
        },
    )?;
    if let Err(error) = release::write_json(&workspace.home.join("panel-owner.json"), &launched) {
        process::stop_client(&launched).context("无法保存面板进程记录且停止失败")?;
        return Err(error);
    }
    Ok(launched)
}

fn frontend_url(owner: &Owner) -> Result<String> {
    let port = owner.port.context("前端登记缺少监听端口")?;
    Ok(format!("http://127.0.0.1:{port}/"))
}

fn frontend_ready(port: u16, pid: u32) -> Result<()> {
    process::http_ready(port, &format!("/__gsm_vite_ready/{pid}"))?;
    process::http_ready(port, "/api/v1/health")
}

fn ensure_frontend(workspace: &Workspace, backend: &Owner) -> Result<Owner> {
    if let Some(frontend) = frontend(workspace)? {
        let port = frontend.owner.port.context("前端登记缺少监听端口")?;
        if frontend.backend == *backend {
            frontend_ready(port, frontend.owner.pid).context("已启动的 Vite 前端未就绪")?;
            return Ok(frontend.owner);
        }
        stop_record(workspace, "panel-web-owner.json", Some(&frontend.owner))?;
    }
    let web = release::panel_root(&workspace.root)?.join("web");
    let output = Command::new("node")
        .env_remove(release::SIGNING_KEY_ENV)
        .args(["-p", "process.execPath"])
        .output()
        .context("无法找到 Node.js，请检查开发环境")?;
    ensure!(output.status.success(), "无法确定 Node.js 路径");
    let node = PathBuf::from(std::str::from_utf8(&output.stdout)?.trim());
    let vite = "node_modules/vite/bin/vite.js";
    ensure!(
        web.join(vite).is_file(),
        "Vite 未安装；请先停止并重新启动开发面板"
    );
    let port = process::port()?;
    let backend_port = backend.port.context("面板登记缺少监听端口")?;
    let file = tempfile::Builder::new()
        .prefix("vite-")
        .suffix(".log")
        .tempfile_in(logs(workspace))?;
    let (file, _) = file.keep()?;
    let mut command = process::detached(&node, &web);
    command
        .args([vite, "--host", "127.0.0.1", "--strictPort", "--port"])
        .arg(port.to_string())
        .env(
            "GSM_PANEL_DEV_BACKEND",
            format!("http://127.0.0.1:{backend_port}"),
        )
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    let launched = process::launch(&mut command, &node, Some(port), "Vite 开发前端", |pid| {
        frontend_ready(port, pid)
    })?;
    let record = Frontend {
        backend: backend.clone(),
        owner: launched,
    };
    if let Err(error) = release::write_json(&workspace.home.join("panel-web-owner.json"), &record) {
        process::stop_client(&record.owner).context("无法保存前端登记且停止失败")?;
        return Err(error);
    }
    Ok(record.owner)
}

fn stop_record(workspace: &Workspace, record: &str, owner: Option<&Owner>) -> Result<()> {
    if let Some(owner) = owner {
        process::stop_client(owner).with_context(|| format!("停止 {record} 登记的开发进程失败"))?;
    }
    match fs::remove_file(workspace.home.join(record)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn stop_frontend(workspace: &Workspace) -> Result<()> {
    let frontend = frontend(workspace)?;
    stop_record(
        workspace,
        "panel-web-owner.json",
        frontend.as_ref().map(|it| &it.owner),
    )
}

pub fn stop(workspace: &Workspace) -> Result<()> {
    let _session = session::exclusive(&workspace.home.join("panel-session.lock"))?;
    stop_frontend(workspace)?;
    stop_record(workspace, "panel-owner.json", owner(workspace)?.as_ref())
}
