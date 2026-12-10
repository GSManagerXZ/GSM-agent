#[cfg(target_os = "linux")]
use super::{DOCKER_ACCESS_WARNING, widgets::ask_input};
use super::{
    Menu, PLAINTEXT_WARNING, compatibility_choice,
    plugins::{manifest_detail_rows, plugin_desc, plugin_name},
    redact_registration_secrets, should_register_local_node,
    term::{visible, visible_multiline},
    widgets::{Badge, MultiSelectItem, SelectItem, confirm, multi_select, select},
};
use crate::{
    archive::{self, Component, Package},
    install, panel, platform,
    state::{self, AGENT, CLIENT},
    transport::Transport,
};
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::{
    collections::BTreeMap,
    env::consts::{ARCH, OS},
    path::PathBuf,
};

impl Menu {
    pub(super) fn package(&self) -> Result<Option<Package>> {
        let discovery = archive::discover_all(&self.source)?;
        for (path, reason) in discovery.rejected {
            self.theme.warn(format!(
                "未采用 {}：{}",
                visible(&path.display().to_string()),
                visible(&reason)
            ));
        }
        if discovery.packages.is_empty() {
            self.theme.warn(format!(
                "未发现可用的本平台离线包。请将离线压缩包放到 {}（不联网下载）。",
                visible(&self.source.display().to_string())
            ));
            return Ok(None);
        }
        if discovery.packages.len() == 1 {
            return Ok(discovery.packages.into_iter().next());
        }

        let mut items: Vec<SelectItem> = discovery
            .packages
            .iter()
            .map(|package| {
                let file_name = package
                    .path()
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| package.path().display().to_string());
                let target_note = if package.check_target(OS, ARCH).is_ok() {
                    format!("{}/{}", visible(&package.manifest().os), visible(&package.manifest().arch))
                } else {
                    format!(
                        "{}/{}（非本机目标，仅供查看）",
                        visible(&package.manifest().os),
                        visible(&package.manifest().arch)
                    )
                };
                let comps: Vec<String> = package
                    .manifest()
                    .components
                    .iter()
                    .map(|c| format!("{}@{}", visible(&c.id), visible(&c.version)))
                    .collect();
                SelectItem::new(file_name)
                    .with_summary(format!("[{target_note}] {}", comps.join(" ")))
            })
            .collect();
        items.push(SelectItem::new("返回上级菜单"));

        let Some(choice) = select(&self.theme, "检测到多个离线包，请选择要使用的离线包", &items, 0, true)?
        else {
            return Ok(None);
        };
        if choice >= discovery.packages.len() {
            return Ok(None);
        }
        Ok(discovery.packages.into_iter().nth(choice))
    }

    pub(super) fn update(&mut self, only_plugins: Option<()>) -> Result<()> {
        let Some(package) = self.package()? else {
            return Ok(());
        };
        self.theme.section("离线包信息");
        self.theme
            .kv("离线包文件", visible(&package.path().display().to_string()));
        self.theme.kv("整包 SHA-256", package.fingerprint());

        let missing_agent = self.discovered
            && self.installation.files.record()?.is_some()
            && !state::regular(&self.installation.files.binary(AGENT))?;
        let bundle_has_agent_components = package
            .manifest()
            .components
            .iter()
            .any(|c| c.id != panel::ID);
        let mut agent_unknown = false;
        let (record, plugins) = if missing_agent {
            self.theme
                .warn("检测到 Agent 程序缺失；请先用原包单独勾选 Agent 节点服务进行修复，节点状态将保留。");
            (self.installation.files.record()?, Default::default())
        } else if self.discovered && bundle_has_agent_components {
            match self.installation.overview() {
                Ok(overview) => overview,
                Err(error)
                    if package
                        .manifest()
                        .components
                        .iter()
                        .any(|c| c.id == panel::ID) =>
                {
                    agent_unknown = true;
                    self.theme.warn(format!(
                        "此时无法核对 Agent 安装状态，Agent 相关项暂不可选，仍可安装或更新管理面板：{error:#}"
                    ));
                    (self.installation.files.record()?, Default::default())
                }
                Err(error) => return Err(error),
            }
        } else {
            (None, Default::default())
        };

        let missing_client = record.as_ref().is_some_and(|r| r.client.is_some())
            && !state::regular(&self.installation.files.binary(CLIENT))?;
        let panel_record = panel::record()?;
        let agent_first = record.is_none();
        let first = agent_first && panel_record.is_none();

        let mut listed: Vec<&Component> = package
            .manifest()
            .components
            .iter()
            .filter(|c| only_plugins.is_none() || c.kind == "plugin")
            .collect();
        // 核心组件优先展示（面板 -> Agent -> 调试客户端），随后展示各业务插件
        listed.sort_by(|a, b| component_rank(a).cmp(&component_rank(b)).then_with(|| a.id.cmp(&b.id)));

        let bundled_framework = package
            .manifest()
            .components
            .iter()
            .find(|c| c.id == AGENT && only_plugins.is_none())
            .map(|c| c.version.as_str());
        let current_framework = record.as_ref().map(|r| r.agent.version.as_str());
        let platform_issue = package.check_target(OS, ARCH).err();

        let mut plugin_manifests = BTreeMap::new();
        let mut selector_items = Vec::new();
        let mut any_eligible = false;

        for component in &listed {
            if !matches!(
                component.kind.as_str(),
                "agent" | "devClient" | "plugin" | "panel"
            ) {
                continue;
            }

            let candidate = install::component_build(component)?;
            let old = if component.kind == "panel" {
                panel_record.as_ref().map(|p| p.build.clone())
            } else {
                install::installed_build(record.as_ref(), &plugins, &component.id)
            };
            let missing = (component.id == AGENT && missing_agent)
                || (component.id == CLIENT && missing_client);

            let mut selectable = platform_issue.is_none();
            let mut unselectable_reason = platform_issue.as_ref().map(|e| format!("不可选：{e}"));
            let mut extra_notes = Vec::new();
            let mut extra_detail_rows = Vec::new();

            let (display_name, display_desc) = if component.kind == "plugin" {
                match package.plugin_manifest(&component.id) {
                    Ok(manifest) => {
                        let name = plugin_name(&component.id, Some(&manifest));
                        let desc = plugin_desc(Some(&manifest), "离线包插件组件");

                        if platform_issue.is_some()
                            && manifest
                                .supported_targets
                                .iter()
                                .any(|t| t.os == OS && t.arch == ARCH)
                        {
                            extra_notes.push(format!(
                                "此插件支持本机，但当前离线包未包含 {OS}/{ARCH} 构建。"
                            ));
                        }
                        if platform_issue.is_none() {
                            let (allowed, reason) = compatibility_choice(
                                &manifest,
                                current_framework,
                                bundled_framework,
                            );
                            selectable = allowed;
                            if let Some(reason) = reason {
                                if !allowed {
                                    unselectable_reason = Some(reason.clone());
                                }
                                extra_notes.push(reason);
                            }
                        }
                        if !plugins.contains_key(&component.id) {
                            if manifest.default_enabled == Some(false) {
                                extra_notes.push("首次安装后默认保持禁用，不立即启动 Worker。".into());
                            } else {
                                extra_notes.push("安装后按清单默认启用。".into());
                            }
                        }
                        extra_detail_rows.extend(manifest_detail_rows(&manifest));
                        plugin_manifests.insert(component.id.clone(), manifest);
                        (name, desc)
                    }
                    Err(reason) => {
                        selectable = false;
                        let msg = format!("插件清单校验失败，不可选：{reason:#}");
                        unselectable_reason = Some(msg.clone());
                        extra_notes.push(msg);
                        (visible(&component.id), "插件清单校验未通过".into())
                    }
                }
            } else {
                core_component_label(component)
            };

            if agent_unknown && component.id != panel::ID {
                selectable = false;
                let msg = "当前 Agent 状态未能确认，此组件暂不可选".to_owned();
                unselectable_reason = Some(msg.clone());
                extra_notes.push(msg);
            }

            let status_text = match &old {
                Some(build) if missing && build == &candidate => "程序缺失，可单独勾选修复",
                Some(_) if missing => "程序缺失，请先使用原版本包修复",
                Some(build) if build == &candidate => "已是此版本",
                Some(build) if build.version == candidate.version => "同版本、不同构建，可切换",
                Some(_) => "可更新或切换版本",
                None => "未安装，可选择安装",
            };

            let default_checked = selectable && first && component.default_selected();
            if selectable {
                any_eligible = true;
            }
            if first && selectable && !component.default_selected() {
                extra_notes.push("首装默认不勾选；如需安装请在列表中按空格键勾选。".into());
            }

            let mut details = vec![
                ("名称".into(), display_name.clone()),
                ("组件 ID".into(), visible(&component.id)),
                ("说明".into(), display_desc.clone()),
                (
                    "版本状态".into(),
                    format!(
                        "已装 {} -> 包内 {}（{}）",
                        old.as_ref().map_or("未安装", |b| b.version.as_str()),
                        visible(&candidate.version),
                        if selectable { status_text } else { "当前不可选" }
                    ),
                ),
                ("包内 SHA-256".into(), candidate.digest.clone()),
            ];
            if let Some(old_build) = old.as_ref().filter(|b| b.digest != candidate.digest) {
                details.push(("已装 SHA-256".into(), old_build.digest.clone()));
            }
            if !component.dependencies.is_empty() {
                let deps: Vec<_> = component
                    .dependencies
                    .iter()
                    .map(|dep| match dep.ipc_major {
                        Some(major) => format!("{}（IPC {major}）", visible(&dep.id)),
                        None => visible(&dep.id),
                    })
                    .collect();
                details.push(("组件依赖".into(), deps.join("、")));
            }
            details.extend(extra_detail_rows);
            for note in extra_notes {
                details.push(("提示".into(), note));
            }

            // 插件列表行默认只显示名称和描述，不堆叠版本/摘要等技术细节；仅不可选时标明不可选。
            let tag = if !selectable {
                Some(Badge::Muted("不可选".into()))
            } else if component.kind != "plugin" {
                Some(match &old {
                    None => Badge::Info(format!("新装 v{}", visible(&candidate.version))),
                    Some(b) if b == &candidate => Badge::Muted("已是当前版本".into()),
                    Some(b) => Badge::Warn(format!("{} -> {}", b.version, visible(&candidate.version))),
                })
            } else {
                None
            };

            let detail_title = if component.kind == "plugin" {
                format!("插件详细信息：{display_name}")
            } else {
                format!("组件详细信息：{display_name}")
            };

            selector_items.push(MultiSelectItem {
                id: component.id.clone(),
                name: display_name,
                description: display_desc,
                tag,
                selectable,
                unselectable_reason,
                selected: default_checked,
                detail_title,
                details,
            });
        }

        if !any_eligible {
            self.theme.warn("此离线包没有适用于本机当前状态的可选组件；未作修改。");
            return Ok(());
        }

        let ids = loop {
            let prompt = if only_plugins.is_some() {
                "勾选要安装或更新的插件（空格勾选，→ 查看插件详情）"
            } else if first {
                "选择要安装的组件与插件（空格勾选，→ 查看详情）"
            } else {
                "勾选要安装或更新的组件与插件（未勾选项保持不变）"
            };
            let Some(chosen) = multi_select(&self.theme, prompt, selector_items.clone(), first)?
            else {
                self.theme.info("已返回，未修改安装。");
                return Ok(());
            };
            if chosen.is_empty() {
                self.theme.info("未勾选任何组件，未作修改。");
                return Ok(());
            }

            let selected_agent_side: Vec<_> = listed
                .iter()
                .copied()
                .filter(|c| chosen.contains(&c.id) && c.id != panel::ID)
                .collect();

            let check_result = (|| -> Result<()> {
                if !selected_agent_side.is_empty() {
                    install::validate_dependencies(&selected_agent_side, record.as_ref())?;
                }
                let target_framework = if chosen.contains(AGENT) {
                    bundled_framework
                } else {
                    current_framework
                };
                for id in &chosen {
                    if let Some(manifest) = plugin_manifests.get(id) {
                        let target_framework =
                            target_framework.context("未勾选 Agent 节点服务，且本机尚未安装 Agent 框架")?;
                        manifest
                            .compatibility(OS, ARCH, target_framework, 1)
                            .with_context(|| format!("{id} 与选定的 Agent {target_framework} 不兼容"))?;
                    }
                }
                Ok(())
            })();

            match check_result {
                Ok(()) => break chosen,
                Err(err) => {
                    self.theme.warn(format!("所选组合需调整：{err:#}"));
                    for item in &mut selector_items {
                        if item.selectable {
                            item.selected = chosen.contains(&item.id);
                        }
                    }
                }
            }
        };

        let selected: Vec<_> = listed
            .iter()
            .copied()
            .filter(|c| ids.contains(&c.id) && c.id != panel::ID)
            .collect();

        // 安装/更新前确认摘要：插件同样只简洁展示名称与描述
        self.theme.section("待应用组件与插件");
        for item in selector_items.iter().filter(|it| ids.contains(&it.id)) {
            println!(
                "  {} {}  {}",
                self.theme.green_bold("+"),
                self.theme.bold(visible(&item.name)),
                self.theme.muted(format!("- {}", visible(&item.description)))
            );
        }
        println!();

        if ids.contains(panel::ID) {
            self.theme.info(format!(
                "管理面板受管位置：{}（默认监听 {}）；未勾选组件保持原状。",
                platform::panel::root()?.display(),
                panel::LISTEN
            ));
        }
        if agent_first && ids.contains(AGENT) {
            self.theme.info(format!(
                "Agent 将安装至 {}，管理传输 {}，监听 {}；安装后自动启动并验证节点就绪。",
                visible(&self.installation.service.root().display().to_string()),
                self.installation.service.transport().label(),
                self.installation.service.listen()
            ));
            if self.installation.service.transport() == Transport::Plaintext {
                self.theme.warn(PLAINTEXT_WARNING);
            }
        } else if !selected.is_empty() {
            self.theme.info(
                "仅应用已勾选变更：运行中的插件单独热更新，Agent 框架变化才重启一次，原先停止的服务保持停止。请先关闭正在占用待更新程序的调试客户端。",
            );
        }

        #[cfg(target_os = "linux")]
        let enable_docker = if ids.contains(install::DOCKER_PLUGIN)
            && !plugins.contains_key(install::DOCKER_PLUGIN)
        {
            if agent_first {
                self.theme.warn(DOCKER_ACCESS_WARNING);
                confirm(
                    &self.theme,
                    "启用 Docker 实例插件并确认配置默认 Docker Engine 组权限？",
                    false,
                )?
            } else {
                let existing_access = self
                    .installation
                    .service
                    .plan_runtime(true)
                    .and_then(|plan| {
                        if !plan.grants_docker() || !self.installation.service.resync_runtime()? {
                            return Ok(false);
                        }
                        self.installation.service.check_runtime(plan, true)
                    })
                    .unwrap_or(false);
                if existing_access {
                    true
                } else {
                    self.theme.warn(
                        "当前未核实到默认 Docker Engine 组权限；插件安装后将保持禁用。可稍后在「更新运行环境」中配置权限，再从「管理插件」启用。",
                    );
                    false
                }
            }
        } else {
            false
        };
        #[cfg(not(target_os = "linux"))]
        let enable_docker = false;

        #[cfg(target_os = "linux")]
        let file_root = if agent_first
            && ids.contains(install::FILE_PLUGIN)
            && !plugins.contains_key(install::FILE_PLUGIN)
        {
            self.ask_file_root()?
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        if !agent_first
            && ids.contains(install::FILE_PLUGIN)
            && !plugins.contains_key(install::FILE_PLUGIN)
        {
            self.theme.info(
                "存量 Agent 的文件授权不在插件安装事务中直接变更；新装「节点文件管理」保持禁用。请稍后在「更新运行环境」中设置授权目录，再到「管理插件」启用。",
            );
        }
        #[cfg(not(target_os = "linux"))]
        let file_root: Option<PathBuf> = None;

        self.theme
            .warn("请仅确认来自可信渠道的离线包；载荷 SHA-256 摘要用于完整性核对，不代表发行方签名。");
        if !confirm(&self.theme, "确认开始安装 / 应用所选变更？", false)? {
            self.theme.info("已取消，未修改安装。");
            return Ok(());
        }

        let _lock = platform::installation_lock()?;
        let agent_previously_installed = self.installation.files.record()?.is_some();
        let panel_previously_installed = panel::record()?.is_some();
        let register_after_commit = should_register_local_node(
            ids.contains(AGENT),
            ids.contains(panel::ID),
            agent_previously_installed,
            panel_previously_installed,
        );
        let mut stage_ids: Vec<_> = ids.iter().map(String::as_str).collect();
        #[cfg(target_os = "linux")]
        if ids.contains(install::FILE_PLUGIN) {
            stage_ids.push("gsm-file-executor");
        }
        #[cfg(windows)]
        let _ = &mut stage_ids;
        let staged = package
            .stage(&stage_ids)
            .context("选中载荷校验失败，未应用任何组件")?;
        let mut agent_ids = ids.clone();
        let panel_changed = agent_ids.remove(panel::ID);
        if panel_changed {
            let component = package
                .manifest()
                .components
                .iter()
                .find(|c| c.id == panel::ID)
                .context("缺少面板组件")?;
            panel::apply_locked(
                panel::candidate(component)?,
                &staged.path().join(&component.path),
            )?;
        }
        if !agent_ids.is_empty() {
            self.installation
                .apply_staged_locked(
                    package.manifest(),
                    &staged,
                    &agent_ids,
                    enable_docker,
                    file_root.as_deref(),
                )
                .with_context(|| {
                    if panel_changed {
                        "Agent 组件未完成；上面的面板结果已经单独提交"
                    } else {
                        "Agent 组件未完成"
                    }
                })?;
        }
        if register_after_commit {
            self.register_local_node_after_commit();
        }
        self.theme
            .success("所选组件已应用完成；返回管理首页后可直接查看面板地址、Agent 地址与连接凭证。");
        if agent_first && ids.contains(AGENT) && !panel_changed && !panel_previously_installed {
            self.client_hint();
        }
        Ok(())
    }

    fn register_local_node_after_commit(&self) {
        let manual = "双组件已提交；请在面板「节点」核对，或手动登记本机节点。";
        let status = match self.installation.service.status() {
            Ok(status) => status,
            Err(_) => {
                self.theme.error(format!("无法确认 Agent 运行状态。{manual}"));
                return;
            }
        };
        if !install::running(&status) {
            self.theme
                .warn(format!("Agent 当前已停止；安装器未额外启动 Agent。{manual}"));
            return;
        }
        let record = match self.installation.need_record() {
            Ok(record) => record,
            Err(_) => {
                self.theme.error(format!("无法读取 Agent 安装记录。{manual}"));
                return;
            }
        };
        let health = match self.installation.health(&record.agent) {
            Ok(health) => health,
            Err(_) => {
                self.theme
                    .error(format!("Agent 健康检查未通过，未提交节点登记。{manual}"));
                return;
            }
        };
        let access: serde_json::Value = match self
            .installation
            .access()
            .and_then(|text| serde_json::from_str(&text).context("接入信息格式无效"))
        {
            Ok(access) => access,
            Err(_) => {
                self.theme
                    .error(format!("无法安全读取 Agent 接入信息，未提交节点登记。{manual}"));
                return;
            }
        };
        let Some(endpoint) = access.get("endpoint").and_then(serde_json::Value::as_str) else {
            self.theme
                .error(format!("Agent 接入信息缺少连接地址，未提交节点登记。{manual}"));
            return;
        };
        let Some(token) = access.get("token").and_then(serde_json::Value::as_str) else {
            self.theme
                .error(format!("Agent 接入信息缺少节点令牌，未提交节点登记。{manual}"));
            return;
        };
        let fingerprint = access
            .get("fingerprint")
            .and_then(serde_json::Value::as_str);
        let https = endpoint.starts_with("https://");
        let explicit_http = self.installation.service.transport() == Transport::Plaintext;
        let valid_fingerprint = fingerprint.is_some_and(|value| {
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if endpoint.is_empty()
            || token.is_empty()
            || (!https && !endpoint.starts_with("http://"))
            || https == explicit_http
            || (https && !valid_fingerprint)
            || (!https && fingerprint.is_some())
        {
            self.theme.error(format!(
                "Agent 接入地址与已配置传输或 HTTPS 指纹不匹配，未提交节点登记。{manual}"
            ));
            return;
        }
        let mut payload = serde_json::json!({
            "nodeId": health.node_id,
            "endpoint": endpoint,
            "token": token,
        });
        if let Some(fingerprint) = fingerprint {
            payload["fingerprint"] = serde_json::Value::String(fingerprint.into());
        }
        let input = match serde_json::to_vec(&payload) {
            Ok(input) => input,
            Err(_) => {
                self.theme
                    .error(format!("无法生成本机节点登记输入，未提交登记。{manual}"));
                return;
            }
        };
        match panel::register_local_node(&input) {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let safe_stdout = redact_registration_secrets(
                    &stdout,
                    &[token, endpoint, fingerprint.unwrap_or_default()],
                );
                if !safe_stdout.trim().is_empty() {
                    self.theme.success(safe_stdout.trim());
                } else {
                    self.theme.success("已自动将本机 Agent 节点登记至本机面板。");
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.trim().is_empty() {
                    let safe_stderr = redact_registration_secrets(
                        &stderr,
                        &[token, endpoint, fingerprint.unwrap_or_default()],
                    );
                    self.theme
                        .warn(format!("面板登记诊断：{}", visible_multiline(&safe_stderr)));
                }
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let safe_stderr = redact_registration_secrets(
                    &stderr,
                    &[token, endpoint, fingerprint.unwrap_or_default()],
                );
                let diagnostic = safe_stderr.trim();
                if diagnostic.is_empty() {
                    self.theme.error(format!(
                        "面板节点登记失败（退出码 {:?}）。{manual}",
                        output.status.code()
                    ));
                } else {
                    self.theme.error(format!(
                        "面板节点登记失败（退出码 {:?}）：{}。{manual}",
                        output.status.code(),
                        visible_multiline(diagnostic)
                    ));
                }
            }
            Err(_) => self.theme.error(format!("无法调用面板本机节点登记命令。{manual}")),
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ask_file_root(&self) -> Result<Option<PathBuf>> {
        let Some(input) = ask_input(
            &self.theme,
            "文件管理授权目录（填写现有宿主绝对目录，直接回车暂不授权）：",
        )?
        else {
            return Ok(None);
        };
        if input.is_empty() {
            return Ok(None);
        }
        let root = crate::platform::file_manager::root_dir(
            Path::new(&input),
            self.installation.service.root(),
        )?;
        self.theme.info(format!(
            "待授权根目录：{}。仅节点文件管理可列出、读写或删除该目录树中的文件。",
            visible(&root.display().to_string())
        ));
        self.theme.info(
            "安装器仅向 Agent 服务账号补齐授权根及必要上级目录的遍历权限，不额外授予上级目录列举或写入权限。",
        );
        Ok(confirm(&self.theme, "确认授权该宿主目录？", false)?.then_some(root))
    }
}

fn component_rank(component: &Component) -> u8 {
    match component.kind.as_str() {
        "panel" => 0,
        "agent" => 1,
        "devClient" => 2,
        "plugin" => 3,
        _ => 4,
    }
}

fn core_component_label(component: &Component) -> (String, String) {
    match component.kind.as_str() {
        "panel" => (
            "管理面板".into(),
            "Web 管理面板服务，提供图形化节点、实例、用户与文件管理".into(),
        ),
        "agent" => (
            "Agent 节点服务".into(),
            "本机节点守护框架，负责安全连接、任务持久化与插件生命周期调度".into(),
        ),
        "devClient" => (
            "独立调试客户端".into(),
            "本机节点独立连接、诊断与调试工具".into(),
        ),
        _ => (visible(&component.id), "系统组件".into()),
    }
}
