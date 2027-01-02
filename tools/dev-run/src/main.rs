mod log_view;
mod panel;
mod process;
mod release;
mod session;
mod setup_entry;
mod signing;

use anyhow::{Result, bail, ensure};
use release::{Plugin, Selection};
use signing::Development;
use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::Path,
};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("开发工具失败：{error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let usage = "用法：gsm-dev-run --workspace <Agent 源码目录> [--with-panel] [--package-only <输出目录> [agent|panel|both] [--require-signature]]\n仅构建 Linux x86_64 安装入口：gsm-dev-run --workspace <Agent 源码目录> --linux-setup-only <新输出目录>\n离线签名：gsm-dev-run --sign-package <原归档> <新归档> <原归档SHA-256>";
    if args.first().is_some_and(|arg| arg == "--sign-package") {
        ensure!(args.len() == 4, "{usage}");
        let expected = args[3].to_str().unwrap_or_default();
        let sha = release::offline_sign(Path::new(&args[1]), Path::new(&args[2]), expected)?;
        println!("已核验并离线签名，新归档 SHA-256：{sha}");
        return Ok(());
    }
    ensure!(args.len() >= 2 && args[0] == "--workspace", "{usage}");
    let root = Path::new(&args[1]);
    let mut rest = &args[2..];
    if let [flag, output] = rest
        && flag == "--linux-setup-only"
    {
        let entry = release::build_trusted_linux_setup(root, Path::new(output))?;
        println!("Linux x86_64 安装入口：{}", entry.display());
        return Ok(());
    }
    let with_panel = rest.first().is_some_and(|arg| arg == "--with-panel");
    if with_panel {
        rest = &rest[1..];
    }
    if !rest.is_empty() {
        let require_signature = rest.last().is_some_and(|arg| arg == "--require-signature");
        if require_signature {
            rest = &rest[..rest.len() - 1];
        }
        ensure!(
            matches!(rest.len(), 2 | 3) && rest[0] == "--package-only",
            "{usage}"
        );
        let scope = rest.get(2).and_then(|it| it.to_str()).unwrap_or("agent");
        ensure!(
            scope == "agent" || (with_panel && matches!(scope, "panel" | "both")),
            "{usage}"
        );
        let workspace = session::Workspace::open(root)?;
        let output = Path::new(&rest[1]);
        std::fs::create_dir_all(output)?;
        let output = output.canonicalize()?;
        let selection = if scope == "panel" {
            Selection {
                agent: false,
                client: false,
                plugins: vec![],
            }
        } else {
            Selection::all(release::available(&workspace.root)?)
        };
        let panel = (scope != "agent")
            .then(|| release::panel_root(&workspace.root))
            .transpose()?;
        let package = release::build_publication(
            &workspace.root,
            &workspace.home,
            &output,
            &selection,
            panel.as_deref(),
            require_signature,
        )?;
        println!(
            "离线压缩包：{}\n原归档 SHA-256：{}\n同目录安装入口：{}",
            package.archive.display(),
            package.archive_sha256,
            package.setup_entry.display()
        );
        return Ok(());
    }
    let workspace = session::Workspace::open(root)?;
    log_view::install_handler()?;
    loop {
        println!(
            "\nGSManager 开发菜单\n1. 启动 Agent 与调试客户端（手动访问），实时查看日志\n2. 编译打包，可选择应用更新\n3. 高级设置与会话管理\n4. 一键关闭所有 GSM 进程（本工作区）\n0. 退出（保留开发会话）"
        );
        if with_panel {
            println!(
                "5. 启动开发面板\n6. 同时启动 Agent 和面板\n7. 面板状态、日志与停止\n8. 编译面板或合包"
            );
        }
        let Some(answer) = read("选择：")? else {
            return Ok(());
        };
        let result = match answer.as_str() {
            "1" => (|| {
                let identity = Development::resolve()?;
                workspace.start(&identity)?;
                drop(identity);
                log_view::follow(&workspace.logs())
            })(),
            "2" => build_menu(&workspace),
            "3" => advanced(&workspace),
            "5" if with_panel => panel::start(&workspace, None)
                .and_then(|()| log_view::follow(&panel::logs(&workspace))),
            "6" if with_panel => (|| {
                let identity = Development::resolve()?;
                workspace.start(&identity)?;
                let public = identity.public;
                drop(identity);
                panel::start(&workspace, Some(&public))
                    .map_err(|error| error.context("Agent 和调试客户端已启动，面板未启动"))?;
                log_view::follow_many(&[&workspace.logs(), &panel::logs(&workspace)])
            })(),
            "7" if with_panel => panel_menu(&workspace),
            "8" if with_panel => panel_build_menu(&workspace),
            "4" => (|| -> Result<()> {
                if confirm(
                    "确认停止本工作区的所有 GSM 进程？不影响正式安装、其他工作区、游戏和容器。[y/N] ",
                )? {
                    if with_panel {
                        panel::stop(&workspace)?;
                    }
                    workspace.stop_all()?;
                }
                Ok(())
            })(),
            "0" | "" => return Ok(()),
            _ => {
                println!("请输入菜单中的编号。");
                Ok(())
            }
        };
        if let Err(error) = result {
            eprintln!("操作未完成：{error:#}");
        }
    }
}

fn read(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

fn confirm(prompt: &str) -> Result<bool> {
    Ok(read(prompt)?.is_some_and(|text| text.eq_ignore_ascii_case("y")))
}

fn advanced(workspace: &session::Workspace) -> Result<()> {
    println!(
        "\n开发会话\n1. 查看实际状态、构建和插件代次\n2. 仅附着实时日志\n3. 停止本工作区开发会话\n4. 启用已安装的插件\n5. 设置 HTTP / HTTPS 管理与文件传输\n0. 返回"
    );
    #[cfg(target_os = "linux")]
    println!("6. 撤销本开发节点的文件管理授权");
    println!("7. 设置开发 Agent 监听地址（默认仅本机）");
    match read("选择：")?.as_deref() {
        Some("5") => network_mode(workspace),
        Some("7") => {
            let Some(address) = read(
                "输入本机网卡 IP:端口（IPv6 用 [地址]:端口，0 为自动端口；127.0.0.1:0 恢复默认，回车返回）：",
            )?
            else {
                return Ok(());
            };
            if address.is_empty() {
                return Ok(());
            }
            workspace.set_listen(&address, confirm)
        }
        #[cfg(target_os = "linux")]
        Some("6") => {
            if confirm("停用本开发节点的文件插件并撤销授权？业务文件保留。[y/N] ")?
            {
                workspace.revoke_file_grant()?;
            }
            Ok(())
        }
        Some("1") => workspace.status(),
        Some("2") => log_view::follow(&workspace.logs()),
        Some("3") if confirm("停止本开发会话（不影响其他节点）？[y/N] ")? => {
            workspace.stop()
        }
        Some("4") => workspace.enable_plugin(
            || {
                let Some(id) = read("输入要启用的插件 ID（回车返回）：")? else {
                    return Ok(None);
                };
                if id.is_empty() || !confirm("确认启用所选插件？[y/N] ")? {
                    return Ok(None);
                }
                Ok(Some(id))
            },
            || {
                let Some(path) = read("Linux 文件管理：请输入现有宿主绝对目录（回车返回）：")?
                else {
                    return Ok(None);
                };
                if path.is_empty() {
                    return Ok(None);
                }
                let path = std::path::PathBuf::from(path);
                ensure!(path.is_absolute(), "请输入绝对目录");
                let path = path.canonicalize()?;
                println!(
                    "仅文件管理可操作此目录树，包括其私有文件：{}",
                    path.display()
                );
                Ok(confirm("确认授予此开发节点该目录？[y/N] ")?.then_some(path))
            },
        ),
        Some("3" | "0" | "") | None => Ok(()),
        _ => bail!("请输入菜单中的编号"),
    }
}

fn network_mode(workspace: &session::Workspace) -> Result<()> {
    let current = if workspace.plaintext_mode()? {
        "HTTP（明文）"
    } else {
        "HTTPS"
    };
    println!("当前开发节点传输：{current}");
    let Some(choice) = read("1. HTTPS（默认）  2. HTTP（明文）  0. 返回 [回车保持当前]：")?
    else {
        return Ok(());
    };
    let plaintext = match choice.as_str() {
        "1" => false,
        "2" => true,
        "0" | "" => return Ok(()),
        _ => bail!("请输入 1、2 或 0"),
    };
    if plaintext
        && !confirm(
            "HTTP 不加密令牌或文件，也不验证节点身份。仅用于可信内网或加密隧道；确认启用？[y/N] ",
        )?
    {
        return Ok(());
    }
    workspace.set_plaintext(plaintext)
}

fn panel_menu(workspace: &session::Workspace) -> Result<()> {
    panel::status(workspace)?;
    match read("1. 查看实时日志  2. 停止开发面板  0. 返回：")?.as_deref() {
        Some("1") => log_view::follow(&panel::logs(workspace)),
        Some("2") if confirm("停止本工作区的开发面板？[y/N] ")? => {
            panel::stop(workspace)
        }
        Some("2" | "0" | "") | None => Ok(()),
        _ => bail!("请输入菜单中的编号"),
    }
}

fn panel_build_menu(workspace: &session::Workspace) -> Result<()> {
    let selection = match read("1. 仅面板  2. Agent 与面板合包  0. 返回：")?.as_deref() {
        Some("1") => Selection {
            agent: false,
            client: false,
            plugins: vec![],
        },
        Some("2") => Selection::all(release::available(&workspace.root)?),
        Some("0" | "") | None => return Ok(()),
        _ => bail!("请输入菜单中的编号"),
    };
    let panel = release::panel_root(&workspace.root)?;
    let identity = Development::resolve()?;
    let package = release::build_development(
        &workspace.root,
        &workspace.home,
        &selection,
        Some(&panel),
        &identity,
    )?;
    println!(
        "离线压缩包：{}\n同目录安装入口：{}\n未应用更新。",
        package.archive.display(),
        package.setup_entry.display()
    );
    Ok(())
}

fn build_menu(workspace: &session::Workspace) -> Result<()> {
    println!(
        "\n构建范围\n1. 构建全部（框架、调试客户端和全部插件；安装保留默认及既有选择）\n2. 指定插件（可多选）\n3. 仅框架\n0. 返回"
    );
    let scope = read("选择：")?;
    let explicit_plugins = scope.as_deref() == Some("2");
    let selection = match scope.as_deref() {
        Some("1") => Selection::all(release::available(&workspace.root)?),
        Some("2") => {
            let plugins = release::available(&workspace.root)?;
            if plugins.is_empty() {
                println!("当前平台没有可选插件。");
                return Ok(());
            }
            for (i, plugin) in plugins.iter().enumerate() {
                let note = if plugin.default_selected() {
                    ""
                } else {
                    "（默认不安装）"
                };
                println!("  {}. {} {}{note}", i + 1, plugin.id, plugin.version);
            }
            let Some(ids) = read("输入编号，用逗号或空格分隔；直接回车返回：")?
            else {
                return Ok(());
            };
            if ids.is_empty() || ids == "0" {
                return Ok(());
            }
            Selection {
                agent: false,
                client: false,
                plugins: choose_plugins(&plugins, &ids)?,
            }
        }
        Some("3") => Selection {
            agent: true,
            client: false,
            plugins: vec![],
        },
        Some("0" | "") | None => return Ok(()),
        _ => bail!("请输入菜单中的编号"),
    };
    let identity = Development::resolve()?;
    let release = release::build_development(
        &workspace.root,
        &workspace.home,
        &selection,
        None,
        &identity,
    )?;
    let public = identity.public;
    drop(identity);
    println!(
        "\n离线压缩包：{}\n同目录安装入口：{}",
        release.archive.display(),
        release.setup_entry.display()
    );
    for c in &release.components {
        let id = c
            .package_digest
            .as_deref()
            .or_else(|| c.files.first().map(|f| f.sha256.as_str()))
            .unwrap_or("-");
        println!("  {} {}  构建摘要 {}", c.id, c.version, id);
    }
    workspace.update(
        &selection,
        &release,
        &public,
        explicit_plugins,
        || confirm("是否应用到当前开发环境？[y/N] "),
        |id, running| {
            let effect = if running {
                "会启动该插件的 Worker，不重启 Agent"
            } else {
                "不会启动 Agent；下次启动 Agent 时会启动该插件的 Worker"
            };
            confirm(&format!(
                "是否补装并启用 {id}（{effect}）？拒绝则不补装此项。[y/N] "
            ))
        },
    )
}

fn choose_plugins(plugins: &[Plugin], input: &str) -> Result<Vec<Plugin>> {
    let mut indexes = BTreeSet::new();
    for token in input
        .split(|c: char| c == ',' || c == '，' || c.is_whitespace())
        .filter(|s| !s.is_empty())
    {
        let index: usize = token
            .parse()
            .map_err(|_| anyhow::anyhow!("无效插件编号：{token}"))?;
        ensure!(
            (1..=plugins.len()).contains(&index),
            "插件编号超出范围：{index}"
        );
        indexes.insert(index - 1);
    }
    ensure!(!indexes.is_empty(), "没有选择插件");
    Ok(indexes.into_iter().map(|i| plugins[i].clone()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiselect_deduplicates_and_rejects_invalid_index() -> Result<()> {
        let plugins: Vec<Plugin> = serde_json::from_str(
            r#"[{"id":"x","package":"x","version":"1","binary":"x"},{"id":"y","package":"y","version":"1","binary":"y"}]"#,
        )?;
        let selected = choose_plugins(&plugins, "2, 1，2")?;
        assert_eq!(
            selected.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["x", "y"]
        );
        assert!(choose_plugins(&plugins, "1, 3").is_err());
        assert!(choose_plugins(&plugins, "1, 0").is_err());
        Ok(())
    }
}
