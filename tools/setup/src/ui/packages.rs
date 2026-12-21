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
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, OS},
    fs,
    net::{IpAddr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
};

mod plan;
use plan::{Mode, clean_root, skip_dependents, tls_snapshot};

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

    pub(super) fn update(&self, only_plugins: Option<()>) -> Result<()> {
        // 自定义路径和监听仅属于本次选择；提交后由主菜单重新发现真实登记。
        Self {
            source: self.source.clone(),
            installation: install::Installation::new(self.installation.service.clone()),
            discovered: self.discovered,
            theme: self.theme,
            deployment: self.deployment,
        }
        .update_plan(only_plugins)
    }

    fn update_plan(mut self, only_plugins: Option<()>) -> Result<()> {
        ensure!(
            self.theme.terminal,
            "安装与更新需要本机交互终端确认，未执行操作"
        );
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

        // 读取选择、版本与依赖均绑定同一份私有快照；错误签名不能进入快捷向导。
        let open = || -> Result<_> {
            let (pinned, signature) =
                Package::open_classified_for(package.path(), OS, ARCH, &build_public_key()?)?;
            ensure!(
                pinned.fingerprint() == package.fingerprint(),
                "原归档在选择后改变；请重新选择"
            );
            pinned.verify_payloads()?;
            Ok((pinned, signature))
        };
        let (pinned, signature) = open()?;
        let panel_owned = platform::panel::owned()?;
        let panel_record = panel::record()?;
        let panel_root = platform::panel::root()?;
        let default = install::Installation::new(platform::Service::new(
            &platform::default_root()?,
            (std::net::Ipv4Addr::LOCALHOST, DEFAULT_PORT).into(),
            None,
            Transport::Https,
        )?);
        let clean = !self.discovered
            && panel_record.is_none()
            && only_plugins.is_none()
            && !panel::recovery_pending()?
            && clean_root(&self.installation, &panel_root, panel_owned)?
            && default.ensure_unclaimed().is_ok();
        let mode = if clean {
            let Some(mode) = self.choose_mode()? else {
                return Ok(());
            };
            mode
        } else {
            Mode::Maintain
        };
        mode.require_components(&pinned.manifest().components, &signature)?;
        if mode.quick() {
            self.installation = default;
        }
        let preset_panel = if mode == Mode::Single {
            let Some(network) = self.quick_panel()? else {
                return Ok(());
            };
            Some(network)
        } else if mode == Mode::Manager {
            Some(plan::panel_default())
        } else {
            None
        };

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
            (
                if self.discovered {
                    self.installation.files.record()?
                } else {
                    None
                },
                Default::default(),
            )
        };

        let missing_client = record.as_ref().is_some_and(|r| r.client.is_some())
            && !state::regular(&self.installation.files.binary(CLIENT))?;
        let agent_first = record.is_none();
        let first = clean;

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
                match pinned.plugin_manifest(&component.id) {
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

        let mut skipped = BTreeMap::new();
        let mut host = install::HostOptions::default();
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut ids = loop {
            let prompt = if mode == Mode::Single {
                "单机：固定安装面板与 Agent，空格调整插件，Enter 进入预检"
            } else if only_plugins.is_some() {
                "勾选要安装或更新的插件（空格勾选，→ 查看插件详情）"
            } else if first {
                "选择要安装的组件与插件（空格勾选，→ 查看详情）"
            } else {
                "勾选要安装或更新的组件与插件（未勾选项保持不变）"
            };
            let mut chosen = match mode {
                Mode::Manager => BTreeSet::from([panel::ID.to_owned()]),
                Mode::Process => std::iter::once(AGENT.to_owned())
                    .chain(
                        selector_items
                            .iter()
                            .filter(|item| item.selected && plugin_manifests.contains_key(&item.id))
                            .map(|item| item.id.clone()),
                    )
                    .collect(),
                Mode::Single | Mode::Custom | Mode::Maintain => {
                    let items = selector_items
                        .iter()
                        .filter(|item| {
                            mode != Mode::Single
                                || listed.iter().any(|c| c.kind == "plugin" && c.id == item.id)
                        })
                        .cloned()
                        .collect();
                    let Some(mut chosen) = multi_select(&self.theme, prompt, items, first)? else {
                        return Ok(());
                    };
                    if mode == Mode::Single {
                        chosen.extend([AGENT.into(), panel::ID.into()]);
                    }
                    chosen
                }
            };
            if chosen.is_empty() {
                self.theme.info("未勾选任何组件，未作修改。");
                return Ok(());
            }

            skipped.clear();
            if mode.quick() {
                skip_dependents(&mut chosen, &plugin_manifests, &listed, &mut skipped);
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
                Err(err) if matches!(mode, Mode::Process | Mode::Manager) => {
                    return Err(err).context("快捷安装组合不兼容，请改用自定义调整组件");
                }
                Err(err) => {
                    host = install::HostOptions::default();
                    self.theme.warn(format!("所选组合需调整：{err:#}"));
                    for item in &mut selector_items {
                        if item.selectable {
                            item.selected = chosen.contains(&item.id);
                        }
                    }
                }
            }
        };

        #[cfg(target_os = "linux")]
        let install_docker = if agent_first && !plugins.contains_key(install::DOCKER_PLUGIN) {
            self.fresh_docker_host(
                &mut ids,
                &plugin_manifests,
                &listed,
                &mut skipped,
                &mut host,
            )?
        } else {
            false
        };
        if ids.is_empty() {
            self.theme
                .info("已跳过 Docker 插件，没有其他要安装的组件；未作修改。");
            return Ok(());
        }

        let selected: Vec<_> = listed
            .iter()
            .copied()
            .filter(|c| ids.contains(&c.id) && c.id != panel::ID)
            .collect();

        let new_agent = agent_first && ids.contains(AGENT);
        let new_panel = panel_record.is_none() && ids.contains(panel::ID);
        let retained = new_panel && panel::has_database()?;
        let existing_network = if ids.contains(panel::ID)
            && panel_owned
            && state::regular(&panel_root.join(panel::SETTINGS))?
        {
            Some(panel::network()?)
        } else {
            None
        };
        if new_agent && !self.discovered && !mode.quick() {
            let Some(path) = ask_input(
                &self.theme,
                &format!(
                    "Agent 安装绝对目录（回车保持 {}）：",
                    self.installation.service.root().display()
                ),
            )?
            else {
                return Ok(());
            };
            if !path.is_empty() {
                self.installation = install::Installation::new(platform::Service::new(
                    Path::new(&path),
                    self.installation.service.listen(),
                    None,
                    Transport::Https,
                )?);
            }
        }
        #[cfg(target_os = "linux")]
        self.host_inputs(mode, &ids, agent_first, &plugins, &mut host)?;
        let enabled = install::validate_plugin_dependencies(
            plugin_manifests
                .values()
                .filter(|m| ids.contains(&m.plugin_id)),
            &plugins,
            host.enable_docker,
            host.file_root().is_some(),
        )?;

        let register_after_commit = should_register_local_node(
            ids.contains(AGENT),
            ids.contains(panel::ID),
            !agent_first,
            panel_record.is_some(),
        );
        let Some((agent_network, panel_network, reservations)) = self.initial_networks(
            new_agent && !self.discovered,
            new_panel,
            mode,
            preset_panel.or_else(|| existing_network.clone()),
        )?
        else {
            return Ok(());
        };
        let agent_target = agent_network.as_ref().unwrap_or(&self.installation.service);
        let actual_panel = panel_network
            .clone()
            .or(existing_network.clone())
            .unwrap_or_default();
        let agent = (!selected.is_empty()).then_some(agent_target);
        let panel = ids.contains(panel::ID).then_some(&actual_panel);
        let certificates = || tls_snapshot(agent.filter(|_| new_agent), panel);
        let tls = certificates()?;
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
        let source_check = || -> Result<()> {
            if !standard_agent && !standard_panel {
                return Ok(());
            }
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
            Ok(())
        };
        source_check()?;
        let unsigned_generation = install::check_signing(
            &pinned,
            &signature,
            &ids,
            self.installation.service.root(),
            self.deployment.unsigned && ids.contains(AGENT),
        )?;
        let mut stage_ids: Vec<_> = ids.iter().map(String::as_str).collect();
        #[cfg(target_os = "linux")]
        if ids.contains(install::FILE_PLUGIN) {
            stage_ids.push(platform::file_manager::EXECUTOR);
        }
        #[cfg(windows)]
        let _ = &mut stage_ids;
        let staged = pinned
            .stage(&stage_ids)
            .context("选中载荷校验失败，未应用任何组件")?;
        let panel_build = if panel.is_some() {
            let component = pinned
                .manifest()
                .components
                .iter()
                .find(|c| c.id == panel::ID)
                .context("缺少面板组件")?;
            let build = panel::candidate(component)?;
            let source = staged.path().join(&component.path);
            panel::preflight(
                &source,
                &build,
                &actual_panel,
                standard_panel,
                mode == Mode::Manager,
            )?;
            Some((build, source))
        } else {
            None
        };

        let snapshot = || -> Result<_> {
            ensure!(
                platform::discover()?.as_ref()
                    == self.discovered.then_some(&self.installation.service),
                "Agent 登记已变化，请重新打开入口"
            );
            ensure!(
                !panel::recovery_pending()?
                    && panel::record()? == panel_record
                    && platform::panel::owned()? == panel_owned
                    && (!new_panel || panel::has_database()? == retained),
                "面板安装、数据库或事务状态已变化，请重新核对"
            );
            let settings = panel_root.join(panel::SETTINGS);
            ensure!(
                panel.is_none()
                    || !panel_owned
                    || state::read::<panel::Network>(&settings)? == existing_network,
                "面板配置已改变，请重新选择"
            );
            ensure!(
                !mode.quick() || clean_root(&self.installation, &panel_root, panel_owned)?,
                "检测到存量状态，不能套用首装预设，请重新打开入口"
            );
            let agent_state = if let Some(service) = agent {
                if self.discovered {
                    self.installation.no_pending()?;
                    ensure!(
                        self.installation.files.record()? == record
                            && (record.is_some()
                                && !state::regular(&self.installation.files.binary(AGENT))?)
                                == missing_agent
                            && (record.as_ref().is_some_and(|r| r.client.is_some())
                                && !state::regular(&self.installation.files.binary(CLIENT))?)
                                == missing_client,
                        "Agent 构建或登记发生变化，请重新核对"
                    );
                    if !missing_agent {
                        ensure!(
                            self.installation.overview()?.1 == plugins,
                            "插件列表、版本或启用状态已变化，请重新选择"
                        );
                    }
                } else {
                    self.installation.ensure_unclaimed()?;
                }
                let status = service.status()?;
                ensure!(
                    !matches!(
                        status,
                        platform::Status::Starting | platform::Status::Stopping
                    ) && (!new_agent || !install::running(&status)),
                    "Agent 正在切换状态或仍在运行但缺少完整登记；请核对后重试"
                );
                Some((
                    status,
                    archive::policy::PluginPolicy::read(service.root())?,
                    plugin_policy::standard(PolicyTarget::Agent, service.root())?,
                ))
            } else {
                None
            };
            let panel_state = if panel.is_some() {
                let root = platform::panel::root()?;
                let binary = root.join(state::executable(panel::ID));
                if let Some(record) = &panel_record {
                    state::verify_digest(&binary, &record.build.digest)?;
                } else {
                    ensure!(
                        panel_owned
                            || !state::directory(&root)?
                            || fs::read_dir(&root)?.next().transpose()?.is_none(),
                        "面板安装目录包含未登记文件，请核对后重试"
                    );
                    ensure!(
                        !state::regular(&binary)?,
                        "检测到未登记面板程序，拒绝覆盖，请先核对残留"
                    );
                }
                let db = if retained && new_panel {
                    Some(plan::database_snapshot(&root.join("data"))?)
                } else {
                    None
                };
                let pid = platform::panel::preview_pid()?;
                ensure!(
                    !new_panel || pid.is_none(),
                    "面板仍在运行但缺少安装记录，请先检查受管登记"
                );
                Some((
                    pid,
                    plugin_policy::panel_locked(&root)?,
                    plugin_policy::standard(PolicyTarget::Panel, &root)?,
                    db,
                ))
            } else {
                None
            };
            Ok((agent_state, panel_state))
        };
        let expected = snapshot()?;
        let bootstrap = if new_panel {
            let Some(bootstrap) = self.ask_bootstrap(retained, mode == Mode::Manager)? else {
                return Ok(());
            };
            Some(bootstrap)
        } else {
            None
        };
        self.theme.section("最终安装摘要（确认前尚未应用）");
        self.theme.kv("模式", mode.label());
        self.theme
            .kv("离线包", visible(&package.path().display().to_string()));
        self.theme.kv("整包 SHA-256", pinned.fingerprint());
        for component in &listed {
            let Some(item) = selector_items.iter().find(|it| it.id == component.id) else {
                continue;
            };
            let id = &component.id;
            let note = if ids.contains(id) {
                match enabled.get(id) {
                    Some(true) => "启用",
                    Some(false) => "禁用",
                    None => "应用",
                }
            } else {
                skipped
                    .get(id)
                    .map(String::as_str)
                    .or(item.unselectable_reason.as_deref())
                    .unwrap_or(
                        if mode == Mode::Manager
                            || (mode == Mode::Process && component.kind != "plugin")
                        {
                            "此角色不安装"
                        } else if !component.default_selected() {
                            "包内默认不选"
                        } else {
                            "未勾选，保持原状"
                        },
                    )
            };
            self.theme.kv(
                if ids.contains(id) { "选中" } else { "跳过" },
                visible(&format!(
                    "{} ({id}) @ {} · {note}",
                    item.name, component.version
                )),
            );
        }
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
        if let Some(service) = agent {
            self.theme
                .kv("Agent 目录", visible(&service.root().display().to_string()));
            self.theme.info(if new_agent {
                "安装后自动启动 Agent，检查就绪并开启开机自启。"
            } else if standard_agent {
                "标准部署：插件或本体变更需重启运行中的 Agent；已停止则保持停止。"
            } else {
                "保留网络和插件启用状态；插件热更新，Agent 本体变化才重启运行中的服务，已停止则保持停止。"
            });
            self.theme.info(format!(
                "Agent：{}，监听 {}，接入 {}。",
                if service.transport() == Transport::Plaintext {
                    "HTTP/2 明文（h2c）"
                } else if service.uses_external_tls() {
                    "HTTPS（已有 PEM 证书）"
                } else {
                    "HTTPS（自动签发自签证书）"
                },
                service.listen(),
                service.advertise().map(visible).unwrap_or_else(|| {
                    format!("{}://{}", service.transport().scheme(), service.listen())
                })
            ));
            if service.transport() == Transport::Plaintext {
                self.theme.warn(PLAINTEXT_WARNING);
            }
            if let Some((cert, key)) = service.https_files() {
                self.theme.kv(
                    "Agent 证书与私钥路径",
                    format!("{} · {}", cert.display(), key.display()),
                );
            }
        }
        if let Some(network) = panel {
            self.theme.kv("面板受管目录", panel_root.display());
            if mode.quick() && existing_network.as_ref().is_some_and(|old| old != network) {
                self.theme.warn(
                    "将按本次选择替换卸载前的面板网络设置。要沿用原设置，请取消并选择自定义安装。",
                );
            }
            self.theme.info(if new_panel {
                "安装后启动面板，检查就绪并开启开机自启；仅在数据库尚未初始化时创建首个管理员，不覆盖已有账号。"
            } else {
                "保留管理员、数据库与监听；切换构建或启用标准部署时重启运行中的面板，已停止则保持停止。"
            });
            if let Some(login) = bootstrap.as_ref().and_then(|b| b.credentials.as_ref()) {
                self.theme.kv("待初始化管理员", visible(login.username()));
            }
            if retained && new_panel {
                self.theme.info(
                    if bootstrap.as_ref().is_some_and(|b| b.credentials.is_some()) {
                        "保留原库，仅未初始化时使用已输入的凭据。"
                    } else {
                        "沿用保留库管理员，若未初始化将停止安装并提示重试。"
                    },
                );
            }
            self.theme.info(format!(
                "面板：{}，监听 {}。",
                super::panel_mode(network),
                network.listen
            ));
            if let Some(origin) = &network.public_origin {
                self.theme.kv("面板外部访问地址", visible(origin));
            }
            if let (Some(cert), Some(key)) = (&network.tls_cert, &network.tls_key) {
                self.theme.kv(
                    "面板证书与私钥路径",
                    format!("{} · {}", cert.display(), key.display()),
                );
            } else if !network.listen.ip().is_loopback() {
                self.theme
                    .warn("面板 HTTP 将明文传输凭据和数据，仅建议可信内网或已有加密反向代理。");
            }
        }
        if register_after_commit {
            self.theme.info(
                "双组件已提交后尝试将本机节点登记到本机面板；回环节点的实例文件通过面板代理。",
            );
        }
        #[cfg(windows)]
        self.theme.info("只用本地包，不联网下载。开机自启使用当前账户的 Windows 计划任务，不保存密码；登记任务及部署策略锁可能请求 UAC。");
        #[cfg(windows)]
        if new_panel || new_agent {
            self.theme.info("Windows 防火墙：仅对已开启且允许本地入站的配置文件按程序和监听地址放通 TCP，不开关防火墙，不开放游戏端口。规则变更可能逐组件请求 UAC，取消不影响安装。");
            for (name, addr) in [
                ("面板", new_panel.then_some(actual_panel.listen)),
                ("Agent", new_agent.then_some(agent_target.listen())),
            ] {
                if let Some(addr) = addr {
                    let action = if platform::firewall::inbound(addr) {
                        "按需放通"
                    } else {
                        "回环，不放通"
                    };
                    self.theme.kv(name, format!("TCP {addr}（{action}）"));
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            self.theme
                .info("由管理员登记受管 systemd 单元与所需专用账号；不停止独立游戏进程。");
            if agent.is_some() {
                self.theme.info("核对 Agent 与独立 PTY Runner 登记；选中原生进程插件时按启用状态配置 Runner 资源委派。");
            }
            if !self.deployment.standard && (ids.contains(AGENT) || panel.is_some()) {
                self.theme.info("按所选核心部署对应的受管更新执行器。");
            }
            if install_docker {
                self.theme.warn(format!(
                    "将联网执行 {} 安装 Docker；脚本可能修改软件源、重启 Docker 并中断容器，也可能继续询问安装选项。",
                    platform::docker::OFFICIAL_INSTALL_COMMAND
                ));
                self.theme
                    .info("脚本成功并核验 Docker Engine 后，按默认 Docker 套接字授予 Agent 服务 docker 补充组；脚本失败时不会安装所选组件，也不会自动卸载已安装的软件包。");
            } else {
                self.theme
                    .info("仅离线安装，不联网下载，不启动、重启或修改 Docker。");
            }
            if host.enable_docker {
                if let Some(Ok(engine)) = &host.engine {
                    self.theme
                        .kv("复用 Docker Engine", visible(&engine.version));
                }
                self.theme.warn(DOCKER_ACCESS_WARNING);
                if let Some(plan) = host.docker_plan {
                    self.theme.info(plan.note);
                } else if !new_agent {
                    self.theme.info("复用已核实的 Docker 补充组，不更改授权。");
                }
            }
            if ids.contains(install::FILE_PLUGIN) {
                let executor = pinned
                    .manifest()
                    .components
                    .iter()
                    .find(|c| c.id == platform::file_manager::EXECUTOR)
                    .context("缺少可信文件执行器")?;
                self.theme.kv(
                    "签名文件执行器",
                    format!(
                        "{} @ {}（按原授权核对、保留或部署）",
                        executor.id, executor.version
                    ),
                );
                if let Some(root) = host.file_root() {
                    self.theme.kv("文件管理授权根", root.display());
                    self.theme.warn("Agent 账号及其插件可读写、遍历该根并可能访问已有数据。仅按需补齐根目录 rwx 和上级遍历 x ACL，不给上级列举或写权限，不递归改属主或权限；操作期间请勿并发改 ACL。");
                } else {
                    self.theme.info("不变更宿主文件授权；新装文件管理插件保持禁用，可从「更新运行环境」授权后启用。");
                }
            }
        }
        super::term::discard_pending_input()?;
        if !plan::confirm_install(&self.theme, confirm)? {
            self.theme.info("已取消，未修改安装。");
            return Ok(());
        }
        let _lock = platform::installation_lock()?;
        source_check()?;
        let (reopened, status) = open()?;
        ensure!(
            status == signature && reopened.fingerprint() == pinned.fingerprint(),
            "离线包或签名已变化，请重新选择"
        );
        drop(reopened);
        ensure!(
            snapshot()? == expected,
            "安装、运行状态或信任策略已变化；未应用计划，请重新核对"
        );
        ensure!(tls == certificates()?, "证书或私钥已变化，请重新确认");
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
        #[cfg(target_os = "linux")]
        {
            host.check(agent_target)?;
            if !agent_first
                && ids.contains(install::DOCKER_PLUGIN)
                && !plugins.contains_key(install::DOCKER_PLUGIN)
            {
                ensure!(
                    host.enable_docker == platform::existing_access(agent_target).unwrap_or(false),
                    "存量 Docker 授权状态已改变，请重新核对"
                );
            }
            if install_docker {
                let engine = platform::docker::install_official()
                    .context("Docker 安装未完成，所选组件尚未安装；请核对上方脚本输出后重试")?;
                self.theme.success(format!(
                    "Docker Engine {} 已安装并核验；后续组件失败不会卸载 Docker。",
                    visible(&engine.version)
                ));
                host.docker_plan = Some(engine.plan);
                host.engine = Some(Ok(engine));
                ensure!(
                    snapshot()? == expected && tls == certificates()?,
                    "联网操作期间安装状态发生变化，未继续应用组件，请重新核对"
                );
                host.check(agent_target)?;
            }
        }
        if let Some(service) = agent_network {
            self.installation.service = service;
        }
        let mut agent_ids = ids.clone();
        let panel_changed = agent_ids.remove(panel::ID);
        drop(reservations);
        if let Some((build, source)) = panel_build {
            panel::apply_locked(
                build,
                &source,
                panel_network,
                self.deployment,
                bootstrap.as_ref(),
            )?;
            #[cfg(windows)]
            if new_panel && platform::firewall::inbound(actual_panel.listen) {
                platform::firewall::after_commit(
                    PolicyTarget::Panel,
                    &platform::panel::root()?,
                    actual_panel.listen,
                    false,
                );
            }
        }
        if !agent_ids.is_empty() {
            self.installation
                .apply_staged_locked(
                    &pinned,
                    &signature,
                    &staged,
                    &agent_ids,
                    &host,
                    self.deployment,
                    unsigned_generation.as_deref(),
                )
                .with_context(|| {
                    if panel_changed {
                        "面板已单独提交，但 Agent 未完成；保留面板与管理员，请从管理菜单恢复或核对后单独修复 Agent"
                    } else {
                        "Agent 组件未完成"
                    }
                })?;
            #[cfg(windows)]
            if new_agent && platform::firewall::inbound(self.installation.service.listen()) {
                platform::firewall::after_commit(
                    PolicyTarget::Agent,
                    self.installation.service.root(),
                    self.installation.service.listen(),
                    false,
                );
            }
        }
        if register_after_commit {
            self.register_local_node_after_commit();
            return Ok(());
        }
        if mode == Mode::Process {
            let (_, access) = self
                .installation
                .access_details()
                .context("Agent 已提交，但无法读取接入信息；请从管理菜单检查运行状态")?;
            let fingerprint = access
                .fingerprint
                .filter(|fp| state::valid_digest(fp))
                .context("Agent 已提交，但未核实 HTTPS 指纹，请从管理菜单检查")?;
            ensure!(
                !access.token.is_empty() && access.endpoint.starts_with("https://"),
                "Agent 已提交，但接入凭据不完整，暂勿登记"
            );
            self.theme
                .section("进程节点已就绪，请在管理面板的「节点」中手工登记，妥善保管令牌");
            self.theme.kv("接入地址", visible(&access.endpoint));
            self.theme.kv("节点令牌", visible(&access.token));
            self.theme.kv("TLS 证书指纹", fingerprint);
            return Ok(());
        }
        self.theme.success(
            "所选组件已应用完成；返回管理首页后可直接查看面板地址、Agent 地址与连接凭证。",
        );
        if new_agent && !panel_changed && panel_record.is_none() {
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
        let manual = if panel::record()
            .ok()
            .flatten()
            .is_some_and(|record| panel::verify_running(&record).is_ok())
        {
            "面板和 Agent 均已就绪；请在面板「节点」核对登记结果，未登记时手工添加，不要重复安装。"
        } else {
            "面板和 Agent 已提交，Agent 已就绪；请核对面板运行状态和「节点」登记结果，未登记时手工添加，不要重复安装。"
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
        mode: Mode,
        preset_panel: Option<panel::Network>,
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
        let agent = if new_agent && mode.quick() {
            let host = if mode == Mode::Process {
                let Some(host) =
                    ask_input(&self.theme, "管理节点可达的主机名或 IP（不含协议和端口）：")?
                else {
                    return Ok(None);
                };
                Some(host)
            } else {
                None
            };
            Some(plan::quick_agent(
                &self.installation.service,
                host.as_deref(),
            )?)
        } else if new_agent {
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
            let Some(mode) = select(&self.theme, "选择 Agent 管理传输协议", &modes, 0, true)?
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
            let Some(advertise) = self.ask_advertise(listen, transport)? else {
                return Ok(None);
            };
            let mut candidate =
                self.installation
                    .service
                    .with_network(listen, advertise.as_deref(), transport)?;
            candidate = candidate.with_https_files(imported)?;
            if transport == Transport::Plaintext && !listen.ip().is_loopback() {
                self.theme.warn(PLAINTEXT_WARNING);
            }
            Some(candidate)
        } else {
            None
        };

        let panel_network = if !new_panel {
            None
        } else if preset_panel.is_some() {
            preset_panel
        } else {
            self.theme
                .info("配置新装面板监听。更新或增装其他组件时会保留已有面板网络设置。");
            let modes = [
                SelectItem::new("HTTP")
                    .with_badge(Badge::Ok("默认".into()))
                    .with_summary("普通 HTTP，不使用 TLS 证书"),
                SelectItem::new("HTTPS（使用已有证书）")
                    .with_summary("输入包含标准 PEM 证书与私钥的目录，不复制私钥"),
                SelectItem::new("反向代理终止 HTTPS")
                    .with_summary("浏览器用 HTTPS，CDN 或代理用 HTTP 回源"),
            ];
            let Some(mode) = select(&self.theme, "选择面板管理传输协议", &modes, 0, true)?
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
            let mut network = panel::Network::default();
            network.listen = listen;
            network.external_https = mode == 2;
            if let Some((cert, key)) = imported {
                network.tls_cert = Some(cert);
                network.tls_key = Some(key);
            }
            if !self.ask_public_origin(&mut network)? {
                return Ok(None);
            }
            if network.tls_cert.is_none() && !listen.ip().is_loopback() {
                self.theme.warn("面板监听使用 HTTP，凭据和数据将以明文传输；仅建议可信内网或已部署加密反向代理。 ");
            }
            Some(network)
        };
        let mut reservations = Vec::new();
        let agent_addr = agent.as_ref().map(platform::Service::listen);
        let panel_addr = panel_network.as_ref().map(|n| n.listen);
        ensure!(
            !agent_addr
                .zip(panel_addr)
                .is_some_and(|(a, b)| listener_overlap(a, b)),
            "同批安装组件监听地址冲突，请使用自定义调整后重试"
        );
        for (name, addr) in [("Agent", agent_addr), ("面板", panel_addr)] {
            if let Some(addr) = addr {
                reservations.push(gsm_node_api::bind_tcp_listener(addr).with_context(|| {
                    format!("{name} 监听地址 {addr} 试绑失败，请检查端口或改用自定义后重试")
                })?);
            }
        }
        Ok(Some((agent, panel_network, reservations)))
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
