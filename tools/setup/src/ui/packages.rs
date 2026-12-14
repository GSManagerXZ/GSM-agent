#[cfg(target_os = "linux")]
use super::DOCKER_ACCESS_WARNING;
use super::{
    DEFAULT_PORT, Menu, PLAINTEXT_WARNING, compatibility_choice,
    plugins::{manifest_detail_rows, plugin_desc, plugin_name},
    redact_registration_secrets, should_register_local_node,
    term::{visible, visible_multiline},
    widgets::ask_input,
    widgets::{Badge, MultiSelectItem, SelectItem, confirm, multi_select, select},
};
use crate::{
    archive::{self, Component, Package, build_public_key},
    install, panel, platform,
    plugin_policy::{self, Target as PolicyTarget},
    state::{self, AGENT, CLIENT},
    transport::Transport,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    env::consts::{ARCH, OS},
    fs,
    net::{IpAddr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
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
                    format!(
                        "{}/{}",
                        visible(&package.manifest().os),
                        visible(&package.manifest().arch)
                    )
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

        let Some(choice) = select(
            &self.theme,
            "检测到多个离线包，请选择要使用的离线包",
            &items,
            0,
            true,
        )?
        else {
            return Ok(None);
        };
        if choice >= discovery.packages.len() {
            return Ok(None);
        }
        Ok(discovery.packages.into_iter().nth(choice))
    }

    pub(super) fn update(&mut self, only_plugins: Option<()>) -> Result<()> {
        let standard_agent = self.deployment.standard
            || plugin_policy::standard(PolicyTarget::Agent, self.installation.service.root())
                .unwrap_or(true);
        if standard_agent && only_plugins.is_some() {
            bail!("{}", crate::archive::policy::OFFLINE_UPDATE_REQUIRED);
        }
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
        listed.sort_by(|a, b| {
            component_rank(a)
                .cmp(&component_rank(b))
                .then_with(|| a.id.cmp(&b.id))
        });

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
                                extra_notes
                                    .push("首次安装后默认保持禁用，不立即启动 Worker。".into());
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

            if standard_agent && bundled_framework.is_none() && component.id != panel::ID {
                selectable = false;
                unselectable_reason = Some("标准部署需要包内兼容 Agent 本体".into());
            }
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

            let default_checked = preselected(component, first, selectable);
            if selectable {
                any_eligible = true;
            }
            if first && selectable && !default_checked {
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
                        if selectable {
                            status_text
                        } else {
                            "当前不可选"
                        }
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
                    Some(b) => {
                        Badge::Warn(format!("{} -> {}", b.version, visible(&candidate.version)))
                    }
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
            self.theme
                .warn("此离线包没有适用于本机当前状态的可选组件；未作修改。");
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
                    // 新插件的授权稍后询问，此处先检查可满足的组合，已装插件保持原启用态。
                    install::validate_plugin_dependencies(
                        plugin_manifests
                            .values()
                            .filter(|m| chosen.contains(&m.plugin_id)),
                        &plugins,
                        true,
                        true,
                    )?;
                }
                let target_framework = if chosen.contains(AGENT) {
                    bundled_framework
                } else {
                    current_framework
                };
                for id in &chosen {
                    if let Some(manifest) = plugin_manifests.get(id) {
                        let target_framework = target_framework
                            .context("未勾选 Agent 节点服务，且本机尚未安装 Agent 框架")?;
                        manifest
                            .compatibility(OS, ARCH, target_framework, 1)
                            .with_context(|| {
                                format!("{id} 与选定的 Agent {target_framework} 不兼容")
                            })?;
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
                self.theme
                    .muted(format!("- {}", visible(&item.description)))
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
            self.theme.info(if standard_agent && ids.iter().any(|id| id != panel::ID) {
                "标准部署只应用已勾选的可信覆盖项。标准节点应用插件变更时短暂重启 Agent；已停止的服务保持停止，不停止独立游戏进程。"
            } else {
                "仅应用已勾选变更：运行中的插件单独热更新，Agent 框架变化才重启一次，原先停止的服务保持停止。请先关闭正在占用待更新程序的调试客户端。"
            });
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
        install::validate_plugin_dependencies(
            plugin_manifests
                .values()
                .filter(|m| ids.contains(&m.plugin_id)),
            &plugins,
            enable_docker,
            file_root.is_some(),
        )?;

        let _lock = platform::installation_lock()?;
        let (pinned, signature) =
            Package::open_classified_for(package.path(), OS, ARCH, &build_public_key()?)?;
        ensure!(
            pinned.fingerprint() == package.fingerprint(),
            "原归档在选择后改变；请重新选择"
        );
        let standard_agent = ids.iter().any(|id| id != panel::ID)
            && plugin_policy::require_complete(
                PolicyTarget::Agent,
                self.installation.service.root(),
                self.deployment.standard,
                ids.contains(AGENT),
                &signature,
            )?;
        let standard_panel = ids.contains(panel::ID)
            && plugin_policy::require_complete(
                PolicyTarget::Panel,
                &platform::panel::root()?,
                self.deployment.standard,
                true,
                &signature,
            )?;
        if standard_agent || standard_panel {
            let path = package.path().canonicalize()?;
            ensure!(
                path.parent() == Some(self.source.as_path()),
                "标准覆盖只接受与安装入口放在同一目录的发布包"
            );
            #[cfg(windows)]
            ensure!(
                std::env::current_exe()?.canonicalize()?.parent() == path.parent(),
                "标准覆盖不接受通过 --source-dir 指定其他目录"
            );
        }
        let unsigned_generation = install::check_signing(
            &pinned,
            &signature,
            &ids,
            self.installation.service.root(),
            self.deployment.unsigned && ids.contains(AGENT),
        )?;
        pinned.verify_payloads()?;
        if let Some(key) = signature.key_id() {
            self.theme.kv("已验证所有者指纹", key);
        } else {
            self.theme
                .warn("此包完全无签名；当前本机例外只允许安装所选普通插件。");
        }
        if self.deployment.unsigned {
            self.theme
                .warn("本次仅为勾选的 Agent 本体或面板锁定未签名例外；未勾选的组件不受影响。");
        }
        if self.deployment.standard {
            self.theme.warn(
                "覆盖成功后，仅为勾选的 Agent 本体或面板设置持久标准部署；未勾选的组件不受影响。",
            );
        }
        let agent_previously_installed = self.installation.files.record()?.is_some();
        let panel_previously_installed = panel::record()?.is_some();
        let register_after_commit = should_register_local_node(
            ids.contains(AGENT),
            ids.contains(panel::ID),
            agent_previously_installed,
            panel_previously_installed,
        );
        let Some((agent_network, panel_network, reservations)) = self.initial_networks(
            ids.contains(AGENT) && !agent_previously_installed,
            ids.contains(panel::ID) && !panel_previously_installed,
        )?
        else {
            self.theme.info("已取消网络首装配置，未修改安装。");
            return Ok(());
        };
        if let Some(service) = agent_network.as_ref() {
            self.theme.info(format!(
                "Agent 首装：{}，监听 {}，接入 {}。",
                if service.transport() == Transport::Plaintext {
                    "HTTP 明文"
                } else if service.uses_external_tls() {
                    "HTTPS（已有 PEM 证书）"
                } else {
                    "HTTPS（自动签发自签证书）"
                },
                service.listen(),
                service.advertise().map(str::to_owned).unwrap_or_else(|| {
                    format!("{}://{}", service.transport().scheme(), service.listen())
                })
            ));
        }
        if let Some(network) = panel_network.as_ref() {
            self.theme.info(format!(
                "面板首装：{}，监听 {}。",
                if network.tls_cert.is_some() {
                    "HTTPS（已有 PEM 证书）"
                } else {
                    "HTTP"
                },
                network.listen
            ));
        }
        if !confirm(&self.theme, "确认开始安装 / 应用所选变更？", false)? {
            self.theme.info("已取消，未修改安装。");
            return Ok(());
        }
        if let Some(service) = agent_network {
            self.installation.service = service;
        }
        let mut stage_ids: Vec<_> = ids.iter().map(String::as_str).collect();
        #[cfg(target_os = "linux")]
        if ids.contains(install::FILE_PLUGIN) {
            stage_ids.push("gsm-file-executor");
        }
        #[cfg(windows)]
        let _ = &mut stage_ids;
        let checked = install::check_signing(
            &pinned,
            &signature,
            &ids,
            self.installation.service.root(),
            self.deployment.unsigned && ids.contains(AGENT),
        )?;
        ensure!(
            checked == unsigned_generation,
            "本机未签名例外已改变；请重新选择归档"
        );
        let staged = pinned
            .stage(&stage_ids)
            .context("选中载荷校验失败，未应用任何组件")?;
        #[cfg(target_os = "linux")]
        if enable_docker && agent_first && !agent_previously_installed && ids.contains(AGENT) {
            let items = [
                SelectItem::new("仅使用已有环境（离线）"),
                SelectItem::new("安装 Docker（联网）"),
                SelectItem::new("添加镜像加速器（联网，不升级 Engine）"),
            ];
            match select(
                &self.theme,
                "首装 Docker 运行环境（取消联网仍继续离线安装）",
                &items,
                0,
                true,
            )? {
                Some(1) => self.docker_online(true, true)?,
                Some(2) => self.docker_online(false, true)?,
                _ => (),
            }
        }
        let mut agent_ids = ids.clone();
        let panel_changed = agent_ids.remove(panel::ID);
        drop(reservations);
        if panel_changed {
            let component = pinned
                .manifest()
                .components
                .iter()
                .find(|c| c.id == panel::ID)
                .context("缺少面板组件")?;
            panel::apply_locked(
                panel::candidate(component)?,
                &staged.path().join(&component.path),
                panel_network,
                self.deployment,
            )?;
        }
        if !agent_ids.is_empty() {
            self.installation
                .apply_staged_locked(
                    &pinned,
                    &signature,
                    &staged,
                    &agent_ids,
                    enable_docker,
                    file_root.as_deref(),
                    self.deployment,
                    unsigned_generation.as_deref(),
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
        self.theme.success(
            "所选组件已应用完成；返回管理首页后可直接查看面板地址、Agent 地址与连接凭证。",
        );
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
                self.theme
                    .error(format!("无法确认 Agent 运行状态。{manual}"));
                return;
            }
        };
        if !install::running(&status) {
            self.theme.warn(format!(
                "Agent 当前已停止；安装器未额外启动 Agent。{manual}"
            ));
            return;
        }
        let record = match self.installation.need_record() {
            Ok(record) => record,
            Err(_) => {
                self.theme
                    .error(format!("无法读取 Agent 安装记录。{manual}"));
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
                self.theme.error(format!(
                    "无法安全读取 Agent 接入信息，未提交节点登记。{manual}"
                ));
                return;
            }
        };
        let Some(endpoint) = access.get("endpoint").and_then(serde_json::Value::as_str) else {
            self.theme.error(format!(
                "Agent 接入信息缺少连接地址，未提交节点登记。{manual}"
            ));
            return;
        };
        let Some(token) = access.get("token").and_then(serde_json::Value::as_str) else {
            self.theme.error(format!(
                "Agent 接入信息缺少节点令牌，未提交节点登记。{manual}"
            ));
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
                    self.theme
                        .success("已自动将本机 Agent 节点登记至本机面板。");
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
            Err(_) => self
                .theme
                .error(format!("无法调用面板本机节点登记命令。{manual}")),
        }
    }

    fn initial_networks(
        &self,
        new_agent: bool,
        new_panel: bool,
    ) -> Result<
        Option<(
            Option<platform::Service>,
            Option<panel::Network>,
            Vec<TcpListener>,
        )>,
    > {
        if !new_agent && !new_panel {
            return Ok(Some((None, None, Vec::new())));
        }
        loop {
            let mut reservations = Vec::new();
            let mut addresses = Vec::new();
            let result =
                (|| -> Result<Option<(Option<platform::Service>, Option<panel::Network>)>> {
                    let agent = if new_agent {
                        self.theme.info("配置新装 Agent 的管理监听与客户端接入信息。默认 HTTPS 使用 Agent 自动签发的本机自签证书；HTTP 会明文传输令牌和请求。"
                    );
                        let modes = [
                            SelectItem::new("HTTPS（自动签发自签证书）")
                                .with_badge(Badge::Ok("默认推荐".into()))
                                .with_summary("Agent 自动生成 TLS 证书，不需要外部证书"),
                            SelectItem::new("HTTPS（使用已有证书）")
                                .with_summary("输入包含标准 PEM 证书与私钥的目录，不复制私钥"),
                            SelectItem::new("HTTP 明文")
                                .with_badge(Badge::Warn("明文传输".into()))
                                .with_summary("仅建议可信内网或加密隧道"),
                        ];
                        let Some(mode) =
                            select(&self.theme, "选择 Agent 管理传输协议", &modes, 0, true)?
                        else {
                            return Ok(None);
                        };
                        let imported = if mode == 1 {
                            self.ask_certificate_pair("Agent")?
                        } else {
                            None
                        };
                        if mode == 1 && imported.is_none() {
                            return Ok(None);
                        }
                        let transport = if mode == 2 {
                            Transport::Plaintext
                        } else {
                            Transport::Https
                        };
                        let Some(listen) = ask_listener(&self.theme, "Agent", DEFAULT_PORT)? else {
                            return Ok(None);
                        };
                        ensure!(
                            addresses
                                .iter()
                                .all(|existing| !listener_overlap(*existing, listen)),
                            "同批安装组件的监听地址 {listen} 与已选地址冲突"
                        );
                        addresses.push(listen);
                        reservations.push(gsm_node_api::bind_tcp_listener(listen).with_context(
                            || format!("Agent 监听地址 {listen} 无法试绑，可能与本机服务冲突"),
                        )?);
                        let Some(advertise) = self.ask_advertise(listen, transport)? else {
                            return Ok(None);
                        };
                        let mut candidate = self.installation.service.with_network(
                            listen,
                            advertise.as_deref(),
                            transport,
                        )?;
                        if let Some((cert, key)) = imported {
                            candidate = candidate.with_https_files(Some((cert, key)))?;
                        }
                        if transport == Transport::Plaintext && !listen.ip().is_loopback() {
                            self.theme.warn(PLAINTEXT_WARNING);
                        }
                        Some(candidate)
                    } else {
                        None
                    };

                    let panel_network = if new_panel {
                        self.theme.info("配置新装面板监听。可选择 HTTP 或使用已有 PEM 证书的 HTTPS；更新和已安装组件增装不会改现有监听。"
                    );
                        let modes = [
                            SelectItem::new("HTTP")
                                .with_badge(Badge::Ok("默认".into()))
                                .with_summary("普通 HTTP，不使用 TLS 证书"),
                            SelectItem::new("HTTPS（使用已有证书）")
                                .with_summary("输入包含标准 PEM 证书与私钥的目录，不复制私钥"),
                        ];
                        let Some(mode) =
                            select(&self.theme, "选择面板管理传输协议", &modes, 0, true)?
                        else {
                            return Ok(None);
                        };
                        let imported = if mode == 1 {
                            self.ask_certificate_pair("面板")?
                        } else {
                            None
                        };
                        if mode == 1 && imported.is_none() {
                            return Ok(None);
                        }
                        let Some(listen) = ask_listener(
                            &self.theme,
                            "面板",
                            panel::LISTEN.parse::<SocketAddr>()?.port(),
                        )?
                        else {
                            return Ok(None);
                        };
                        ensure!(
                            addresses
                                .iter()
                                .all(|existing| !listener_overlap(*existing, listen)),
                            "同批安装组件的监听地址 {listen} 与已选地址冲突"
                        );
                        addresses.push(listen);
                        reservations.push(gsm_node_api::bind_tcp_listener(listen).with_context(
                            || format!("面板监听地址 {listen} 无法试绑，可能与本机服务冲突"),
                        )?);
                        let mut network = panel::Network::default();
                        network.listen = listen;
                        if let Some((cert, key)) = imported {
                            network.tls_cert = Some(cert);
                            network.tls_key = Some(key);
                        }
                        if network.tls_cert.is_none() && !listen.ip().is_loopback() {
                            self.theme.warn("面板监听使用 HTTP，凭据和数据将以明文传输；仅建议可信内网或已部署加密反向代理。 ");
                        }
                        Some(network)
                    } else {
                        None
                    };
                    Ok(Some((agent, panel_network)))
                })();
            match result {
                Ok(Some((agent, panel))) => return Ok(Some((agent, panel, reservations))),
                Ok(None) => return Ok(None),
                Err(error) => {
                    self.theme
                        .warn(format!("监听或证书预检失败：{error:#}。未应用网络配置。"));
                    if !confirm(&self.theme, "重新填写新装组件的监听和证书信息？", true)?
                    {
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn ask_advertise(
        &self,
        listen: SocketAddr,
        transport: Transport,
    ) -> Result<Option<Option<String>>> {
        let Some(value) = ask_input(
            &self.theme,
            "Agent 客户端接入地址（回车自动按监听生成回环地址）：",
        )?
        else {
            return Ok(None);
        };
        if !value.is_empty() {
            return Ok(Some(Some(value)));
        }
        if listen.ip().is_unspecified() {
            let host = if listen.is_ipv4() {
                "127.0.0.1"
            } else {
                "[::1]"
            };
            Ok(Some(Some(format!(
                "{}://{host}:{}",
                transport.scheme(),
                listen.port()
            ))))
        } else {
            Ok(Some(None))
        }
    }

    fn ask_certificate_pair(&self, component: &str) -> Result<Option<(PathBuf, PathBuf)>> {
        self.theme.warn(format!(
            "{component} HTTPS 需要可读的标准 PEM 证书与私钥文件；请提供证书目录。安装器只引用原文件，不复制或改写私钥。"
        ));
        let Some(directory) = ask_input(&self.theme, "证书目录（回车取消）：")? else {
            return Ok(None);
        };
        if directory.is_empty() {
            return Ok(None);
        }
        let pairs = certificate_pairs(Path::new(&directory))?;
        match pairs.as_slice() {
            [] => anyhow::bail!(
                "目录中未找到可读的 fullchain.pem + privkey.pem 或 cert.pem + key.pem 证书对"
            ),
            [pair] => Ok(Some(pair.clone())),
            _ => {
                let items: Vec<_> = pairs
                    .iter()
                    .map(|(cert, key)| {
                        SelectItem::new(format!(
                            "{} + {}",
                            cert.file_name().unwrap().to_string_lossy(),
                            key.file_name().unwrap().to_string_lossy()
                        ))
                        .with_summary("确认完整 PEM 证书与私钥文件")
                    })
                    .collect();
                Ok(select(&self.theme, "选择要使用的证书对", &items, 0, true)?
                    .map(|choice| pairs[choice].clone()))
            }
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
            "待授权根目录：{}。节点服务账号及其插件将获得该目录的读写和遍历权限，可能访问其中已有数据。",
            visible(&root.display().to_string())
        ));
        self.theme.info(
            "仅管理该目录自身与上级遍历权限，不递归更改已有文件或属主；上级目录不授予列举或写入权限。操作期间请勿并发修改同一目录 ACL。",
        );
        Ok(confirm(&self.theme, "确认授权该宿主目录？", false)?.then_some(root))
    }
}

fn ask_listener(
    theme: &super::term::Theme,
    component: &str,
    default_port: u16,
) -> Result<Option<SocketAddr>> {
    loop {
        let Some(ip) = ask_input(
            theme,
            &format!("{component} 监听 IP [回车默认 :: 双栈通配]："),
        )?
        else {
            return Ok(None);
        };
        let ip = if ip.is_empty() {
            "::".parse::<IpAddr>()?
        } else {
            match ip.parse::<IpAddr>() {
                Ok(ip) => canonical_ip(ip),
                Err(error) => {
                    theme.warn(format!("监听 IP 格式无效：{error}；请重试。"));
                    continue;
                }
            }
        };
        let Some(port) = ask_input(
            theme,
            &format!("{component} 监听端口 [回车默认 {default_port}]："),
        )?
        else {
            return Ok(None);
        };
        let port = if port.is_empty() {
            default_port
        } else {
            match port.parse::<u16>() {
                Ok(port @ 1..=u16::MAX) => port,
                _ => {
                    theme.warn("端口须为 1–65535；请重试。");
                    continue;
                }
            }
        };
        return Ok(Some(SocketAddr::new(ip, port)));
    }
}

fn listener_overlap(a: SocketAddr, b: SocketAddr) -> bool {
    if a.port() != b.port() {
        return false;
    }
    if a.ip() == b.ip() {
        return true;
    }
    if a.is_ipv4() && b.is_ipv4() && (a.ip().is_unspecified() || b.ip().is_unspecified()) {
        return true;
    }
    (a.is_ipv6() && a.ip().is_unspecified() && (b.is_ipv6() || b.is_ipv4()))
        || (b.is_ipv6() && b.ip().is_unspecified() && (a.is_ipv6() || a.is_ipv4()))
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(address) => address
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(address)),
        ip => ip,
    }
}

fn certificate_pairs(directory: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let metadata = fs::metadata(directory)
        .with_context(|| format!("无法读取证书目录 {}", directory.display()))?;
    anyhow::ensure!(
        metadata.is_dir(),
        "证书路径不是目录：{}",
        directory.display()
    );
    let mut pairs = Vec::new();
    for (certificate_name, key_name) in [("fullchain.pem", "privkey.pem"), ("cert.pem", "key.pem")]
    {
        let certificate = directory.join(certificate_name);
        let key = directory.join(key_name);
        if !certificate.exists() || !key.exists() {
            continue;
        }
        let cert_meta = fs::metadata(&certificate)
            .with_context(|| format!("无法读取证书文件 {}", certificate.display()))?;
        let key_meta =
            fs::metadata(&key).with_context(|| format!("无法读取私钥文件 {}", key.display()))?;
        anyhow::ensure!(
            cert_meta.is_file() && key_meta.is_file(),
            "证书与私钥必须指向普通文件"
        );
        pairs.push((certificate, key));
    }
    Ok(pairs)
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

fn preselected(component: &Component, first_install: bool, selectable: bool) -> bool {
    first_install && selectable && component.id != CLIENT && component.default_selected()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_selectable_first_install_defaults_are_checked_and_client_is_opt_in() -> Result<()> {
        for (id, kind, package_default, expected) in [
            (AGENT, "agent", None, true),
            (panel::ID, "panel", None, true),
            (CLIENT, "devClient", None, false),
            ("demo.echo", "plugin", Some(false), false),
            ("network.egress", "plugin", None, true),
            (install::FILE_PLUGIN, "plugin", None, true),
        ] {
            let mut json = serde_json::json!({
                "id": id, "kind": kind, "version": "1.0.0", "path": "example",
                "dependencies": [], "files": [],
            });
            if let Some(value) = package_default {
                json["defaultSelected"] = value.into();
            }
            let component: Component = serde_json::from_value(json)?;
            assert_eq!(preselected(&component, true, true), expected, "{id}");
            assert!(!preselected(&component, false, true), "{id}");
            assert!(!preselected(&component, true, false), "{id}");
        }
        Ok(())
    }

    #[test]
    fn canonicalizes_ipv4_mapped_ipv6_without_changing_native_ipv6() {
        assert_eq!(
            canonical_ip("::ffff:192.0.2.8".parse().unwrap()),
            IpAddr::V4("192.0.2.8".parse().unwrap())
        );
        assert_eq!(
            canonical_ip("::".parse().unwrap()),
            "::".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            canonical_ip("2001:db8::1".parse().unwrap()),
            "2001:db8::1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn detects_same_batch_wildcard_conflicts_without_rejecting_specific_cross_family_addresses() {
        assert!(listener_overlap(
            "[::]:2080".parse().unwrap(),
            "192.0.2.4:2080".parse().unwrap()
        ));
        assert!(listener_overlap(
            "0.0.0.0:2080".parse().unwrap(),
            "127.0.0.1:2080".parse().unwrap()
        ));
        assert!(!listener_overlap(
            "[::1]:2080".parse().unwrap(),
            "127.0.0.1:2080".parse().unwrap()
        ));
        assert!(!listener_overlap(
            "[::]:2080".parse().unwrap(),
            "127.0.0.1:2081".parse().unwrap()
        ));
    }

    #[test]
    fn certificate_pair_detection_requires_complete_standard_names_and_allows_symlinks()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::write(temp.path().join("fullchain.pem"), b"not parsed here")?;
        assert!(certificate_pairs(temp.path())?.is_empty());
        fs::write(temp.path().join("privkey.pem"), b"key file")?;
        fs::write(temp.path().join("cert.pem"), b"cert file")?;
        fs::write(temp.path().join("key.pem"), b"key file")?;
        assert_eq!(certificate_pairs(temp.path())?.len(), 2);
        #[cfg(unix)]
        {
            let links = tempfile::tempdir()?;
            fs::write(links.path().join("cert-target.pem"), b"cert")?;
            fs::write(links.path().join("key-target.pem"), b"key")?;
            std::os::unix::fs::symlink(
                links.path().join("cert-target.pem"),
                links.path().join("fullchain.pem"),
            )?;
            std::os::unix::fs::symlink(
                links.path().join("key-target.pem"),
                links.path().join("privkey.pem"),
            )?;
            assert_eq!(certificate_pairs(links.path())?.len(), 1);
        }
        Ok(())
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
