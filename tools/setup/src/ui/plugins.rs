use super::{
    Menu,
    term::visible,
    widgets::{SelectItem, confirm, print_detail_box, select, wait_back},
};
use crate::{
    install, panel,
    state::CLIENT,
};
use anyhow::{Context, Result, ensure};
use gsm_plugin_manifest::Manifest;

pub fn plugin_name(id: &str, manifest: Option<&Manifest>) -> String {
    manifest
        .and_then(|m| m.name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| visible(id), visible)
}

pub fn plugin_desc(manifest: Option<&Manifest>, fallback: &str) -> String {
    manifest
        .and_then(|m| m.description.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| visible(fallback), visible)
}

pub fn plugin_state(plugin: &install::Plugin) -> &'static str {
    match (plugin.uninstall_pending, plugin.enabled, plugin.ready) {
        (true, _, _) => "待完成卸载",
        (false, false, _) => "已禁用",
        (false, true, true) => "已启用、已就绪",
        (false, true, false) => "已启用、未就绪",
    }
}

pub fn manifest_detail_rows(manifest: &Manifest) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let target = format!("{}/{}", visible(&manifest.os), visible(&manifest.arch));
    let supported = if manifest.supported_targets.is_empty() {
        target.clone()
    } else {
        manifest
            .supported_targets
            .iter()
            .map(|t| format!("{}/{}", visible(&t.os), visible(&t.arch)))
            .collect::<Vec<_>>()
            .join("、")
    };
    rows.push(("包目标平台".into(), target));
    rows.push(("支持平台".into(), supported));
    rows.push((
        "要求 Agent 版本".into(),
        manifest
            .agent_version_requirement
            .as_deref()
            .map_or_else(|| "未声明范围".into(), visible),
    ));
    rows.push(("Worker IPC".into(), format!("v{}", manifest.ipc_major)));
    if !manifest.dependencies.is_empty() {
        let dependencies = manifest
            .dependencies
            .iter()
            .map(|dep| match &dep.version_requirement {
                Some(version) => format!("{} {}", visible(&dep.id), visible(version)),
                None => visible(&dep.id),
            })
            .collect::<Vec<_>>()
            .join("、");
        rows.push(("必需插件".into(), dependencies));
    }
    rows
}

pub fn installed_plugin_details(plugin: &install::Plugin) -> Vec<(String, String)> {
    let mut rows = vec![
        (
            "插件名称".into(),
            plugin_name(&plugin.plugin_id, plugin.manifest.as_ref()),
        ),
        ("插件 ID".into(), visible(&plugin.plugin_id)),
        (
            "功能说明".into(),
            plugin_desc(plugin.manifest.as_ref(), "未提供插件说明"),
        ),
        ("已装版本".into(), visible(&plugin.plugin_version)),
        ("运行状态".into(), plugin_state(plugin).into()),
        (
            "当前代次".into(),
            plugin
                .worker_generation
                .or(plugin.generation)
                .map_or_else(|| "无活动 Worker".into(), |g| format!("#{g}")),
        ),
    ];
    if !plugin.stopping_generations.is_empty() {
        let stopping = plugin
            .stopping_generations
            .iter()
            .map(|g| format!("#{g}"))
            .collect::<Vec<_>>()
            .join("、");
        rows.push(("未确认退出代次".into(), stopping));
    }
    rows.push(("构建 SHA-256".into(), plugin.digest.clone()));
    if let Some(path) = &plugin.config_path {
        rows.push(("配置位置".into(), visible(&path.display().to_string())));
    }
    if let Some(problem) = &plugin.problem {
        rows.push(("状态原因".into(), visible(problem)));
    }
    if let Some(manifest) = &plugin.manifest {
        rows.extend(manifest_detail_rows(manifest));
    }
    rows
}

impl Menu {
    pub(super) fn component_status(&self, overview: &super::Overview) -> Result<()> {
        if let Ok(Some(info)) = &overview.panel {
            self.theme.section("面板状态与构建");
            self.theme.kv("版本", visible(&info.version));
            let state_text = match &info.state {
                panel::PanelState::Running { pid } => {
                    self.theme.green_bold(format!("● 运行中（PID {pid}）"))
                }
                panel::PanelState::Unready { pid, reason } => self
                    .theme
                    .yellow_bold(format!("▲ PID {pid} 已启动但未就绪：{}", visible(reason))),
                panel::PanelState::Stopped => self.theme.yellow("○ 已停止"),
                panel::PanelState::Broken(err) => self.theme.red_bold(format!("× {}", visible(err))),
            };
            self.theme.kv("运行状态", state_text);
            if let Some(net) = &info.network {
                self.panel_addresses(net);
            }
            self.theme.kv("SHA-256", &info.digest);
            if matches!(overview.panel_pending, Ok(true)) {
                self.theme.kv("更新事务", self.theme.yellow_bold("存在未收尾的更新事务"));
            }
        }
        if matches!(overview.agent, Ok(Some(_))) {
            self.status_overview()?;
        } else if matches!(overview.panel, Ok(Some(_))) {
            wait_back(&self.theme, "返回主菜单")?;
        }
        Ok(())
    }

    fn status_overview(&self) -> Result<()> {
        let (record, plugins) = self.installation.overview()?;
        let status = self.installation.service.status()?;
        let record = record.context("没有完整安装记录")?;

        self.theme.section("Agent 状态与构建");
        self.theme.kv("版本", visible(&record.agent.version));
        self.theme
            .kv("状态", visible(&install::status_text(&status)));
        self.theme.kv("SHA-256", &record.agent.digest);
        if install::running(&status) {
            let health = self.installation.health(&record.agent)?;
            self.theme.kv("节点 ID", visible(&health.node_id));
            self.theme.kv("本次启动标识", visible(&health.boot_id));
        }
        match record.client {
            Some(client) => {
                self.installation.files.verify_build(CLIENT, &client)?;
                self.theme.kv(
                    "调试客户端",
                    format!("{}（SHA-256 {}）", visible(&client.version), client.digest),
                );
            }
            None => self.theme.kv("调试客户端", self.theme.muted("未安装")),
        }

        if plugins.is_empty() {
            self.theme.section("已装插件");
            println!("  {}", self.theme.muted("当前未安装任何插件"));
            wait_back(&self.theme, "返回主菜单")?;
            return Ok(());
        }

        let ordered: Vec<_> = plugins.values().collect();
        loop {
            self.theme.section(&format!("已装插件（共 {} 个）", ordered.len()));
            let mut items: Vec<SelectItem> = ordered
                .iter()
                .map(|p| {
                    let name = plugin_name(&p.plugin_id, p.manifest.as_ref());
                    let desc = plugin_desc(p.manifest.as_ref(), "未提供插件说明");
                    SelectItem::new(name).with_summary(desc)
                })
                .collect();
            items.push(SelectItem::new("返回主菜单"));

            let Some(choice) = select(
                &self.theme,
                "选择插件查看详细信息（默认仅展示名称与描述）",
                &items,
                0,
                true,
            )?
            else {
                return Ok(());
            };
            if choice >= ordered.len() {
                return Ok(());
            }
            let plugin = ordered[choice];
            let title = format!(
                "插件详细信息：{}",
                plugin_name(&plugin.plugin_id, plugin.manifest.as_ref())
            );
            println!();
            print_detail_box(&self.theme, &title, &installed_plugin_details(plugin));
            wait_back(&self.theme, "返回已装插件列表")?;
        }
    }

    pub(super) fn plugin_menu(&mut self) -> Result<()> {
        loop {
            let record = self.installation.need_record()?;
            let (_, plugins) = self.installation.plugin_status(&record.agent)?;
            let ids: Vec<String> = plugins.keys().cloned().collect();

            self.theme
                .section(&format!("插件管理（已装 {} 个插件）", ids.len()));
            let mut items = vec![
                SelectItem::new("从离线包安装 / 更新插件")
                    .with_summary("使用空格勾选插件，按 → 查看插件详情"),
            ];
            for id in &ids {
                if let Some(plugin) = plugins.get(id) {
                    let name = plugin_name(&plugin.plugin_id, plugin.manifest.as_ref());
                    let desc = plugin_desc(plugin.manifest.as_ref(), "未提供插件说明");
                    items.push(SelectItem::new(name).with_summary(desc));
                }
            }
            items.push(SelectItem::new("返回主菜单"));

            let Some(choice) = select(
                &self.theme,
                "选择要查看或管理的插件（默认仅显示名称与描述）",
                &items,
                0,
                true,
            )?
            else {
                return Ok(());
            };

            if choice == 0 {
                self.update(Some(()))?;
                continue;
            }
            let back_idx = ids.len() + 1;
            if choice >= back_idx {
                return Ok(());
            }
            let target_id = &ids[choice - 1];
            if let Err(err) = self.manage_single_plugin(target_id) {
                self.theme.error(format!("插件操作未完成：{err:#}"));
            }
        }
    }

    fn manage_single_plugin(&self, id: &str) -> Result<()> {
        loop {
            let record = self.installation.need_record()?;
            let (boot_id, plugins) = self.installation.plugin_status(&record.agent)?;
            let Some(plugin) = plugins.get(id) else {
                self.theme.info("该插件已不在已装列表中。");
                return Ok(());
            };

            let display_name = plugin_name(&plugin.plugin_id, plugin.manifest.as_ref());
            println!();
            print_detail_box(
                &self.theme,
                &format!("插件详情与管理：{display_name}"),
                &installed_plugin_details(plugin),
            );

            enum PluginAction {
                Reload,
                Enable,
                Disable,
                ForceStop,
                Uninstall,
                Back,
            }

            let mut actions = Vec::new();
            let mut items = Vec::new();

            if plugin.enabled && !plugin.uninstall_pending {
                actions.push(PluginAction::Reload);
                items.push(
                    SelectItem::new("热重载此插件")
                        .with_summary("重新加载该插件配置或 Worker，不影响其他插件"),
                );
                actions.push(PluginAction::Disable);
                items.push(SelectItem::new("禁用此插件").with_summary("停止该插件并标记为禁用"));
            } else if !plugin.uninstall_pending {
                actions.push(PluginAction::Enable);
                items.push(SelectItem::new("启用此插件").with_summary("启用并启动该插件 Worker"));
            }

            let has_generations = plugin.worker_generation.or(plugin.generation).is_some()
                || !plugin.stopping_generations.is_empty();
            if has_generations && boot_id.is_some() {
                actions.push(PluginAction::ForceStop);
                items.push(
                    SelectItem::new("强停指定 Worker 代次")
                        .with_summary("仅终止所选代次 Worker 进程"),
                );
            }

            actions.push(PluginAction::Uninstall);
            items.push(
                SelectItem::new("卸载此插件")
                    .with_summary("移除插件程序文件，保留插件配置文件"),
            );

            actions.push(PluginAction::Back);
            items.push(SelectItem::new("返回插件列表"));

            let Some(choice) = select(&self.theme, "选择对该插件执行的操作", &items, 0, true)? else {
                return Ok(());
            };

            match actions[choice] {
                PluginAction::Back => return Ok(()),
                PluginAction::Reload => {
                    self.execute_plugin_reload_or_remove(plugin, true)?;
                }
                PluginAction::Uninstall => {
                    if self.execute_plugin_reload_or_remove(plugin, false)? {
                        return Ok(());
                    }
                }
                PluginAction::Enable => {
                    if confirm(
                        &self.theme,
                        &format!("确认启用插件「{display_name}」？"),
                        false,
                    )? {
                        let actual = self.installation.set_enabled(id, true)?;
                        self.theme
                            .success(format!("{display_name}：{}。", plugin_state(&actual)));
                    }
                }
                PluginAction::Disable => {
                    if confirm(
                        &self.theme,
                        &format!("确认禁用插件「{display_name}」？"),
                        false,
                    )? {
                        let actual = self.installation.set_enabled(id, false)?;
                        self.theme
                            .success(format!("{display_name}：{}。", plugin_state(&actual)));
                    }
                }
                PluginAction::ForceStop => {
                    let boot = boot_id
                        .as_deref()
                        .context("Agent 没有返回运行中的启动标识；此状态无法强停")?;
                    self.force_stop_plugin_generation(plugin, &display_name, boot)?;
                }
            }
        }
    }

    fn force_stop_plugin_generation(
        &self,
        plugin: &install::Plugin,
        display_name: &str,
        boot_id: &str,
    ) -> Result<()> {
        let mut generations = Vec::new();
        let mut items = Vec::new();
        if let Some(active) = plugin.worker_generation.or(plugin.generation) {
            generations.push(active);
            items.push(
                SelectItem::new(format!("代次 #{active}")).with_summary("当前活动 Worker 代次"),
            );
        }
        for &stopping in &plugin.stopping_generations {
            if !generations.contains(&stopping) {
                generations.push(stopping);
                items.push(
                    SelectItem::new(format!("代次 #{stopping}"))
                        .with_summary("正在退出中的旧代次"),
                );
            }
        }
        if generations.is_empty() {
            self.theme.info("当前没有可强停的 Worker 代次。");
            return Ok(());
        }
        items.push(SelectItem::new("返回"));
        let Some(idx) = select(&self.theme, "选择要强制终止的 Worker 代次", &items, 0, true)?
        else {
            return Ok(());
        };
        if idx >= generations.len() {
            return Ok(());
        }
        let generation = generations[idx];
        self.theme.warn(
            "强停只终止指定 Worker，可能跳过清理钩子，未收到回执的在途请求结果未知。",
        );
        if !confirm(
            &self.theme,
            &format!("确认强停「{display_name}」的代次 #{generation}？"),
            false,
        )? {
            return Ok(());
        }
        self.installation
            .force_stop(&plugin.plugin_id, generation, boot_id)?;
        self.theme.success(format!(
            "已确认「{display_name}」的指定代次 #{generation} 退出。"
        ));
        Ok(())
    }

    pub(super) fn plugin_operation(&self, reload: bool) -> Result<()> {
        let record = self.installation.need_record()?;
        let plugins = self.installation.plugins(&record.agent)?;
        if plugins.is_empty() {
            self.theme.info("当前没有已装插件。");
            return Ok(());
        }
        let candidates: Vec<_> = plugins
            .values()
            .filter(|p| !reload || (p.enabled && !p.uninstall_pending))
            .collect();
        if candidates.is_empty() {
            self.theme
                .info("当前没有可重载的已启用插件（已禁用插件请先从「管理插件」启用）。");
            return Ok(());
        }

        let mut items: Vec<SelectItem> = candidates
            .iter()
            .map(|p| {
                let name = plugin_name(&p.plugin_id, p.manifest.as_ref());
                let desc = plugin_desc(p.manifest.as_ref(), "未提供插件说明");
                SelectItem::new(name).with_summary(desc)
            })
            .collect();
        items.push(SelectItem::new("返回"));

        let title = if reload {
            "选择要热重载的插件"
        } else {
            "选择要卸载的插件"
        };
        let Some(idx) = select(&self.theme, title, &items, 0, true)? else {
            return Ok(());
        };
        if idx >= candidates.len() {
            return Ok(());
        }
        self.execute_plugin_reload_or_remove(candidates[idx], reload)?;
        Ok(())
    }

    fn execute_plugin_reload_or_remove(
        &self,
        selected: &install::Plugin,
        reload: bool,
    ) -> Result<bool> {
        let id = &selected.plugin_id;
        let display_name = plugin_name(id, selected.manifest.as_ref());
        if reload {
            ensure!(
                selected.enabled && !selected.uninstall_pending,
                "只可重载已启用且未待卸载的插件"
            );
            if let Some(path) = &selected.config_path {
                self.theme
                    .kv("配置位置", visible(&path.display().to_string()));
            }
            if selected.custom_reload && selected.ready {
                self.theme.info("将由原 Worker 原位应用配置。");
            } else {
                self.theme
                    .info("需要停启 Worker 时，此插件将短暂不可用；不会重启依赖插件。");
            }
            if !confirm(
                &self.theme,
                &format!("确认热重载插件「{display_name}」？"),
                false,
            )? {
                return Ok(false);
            }
        } else {
            if cfg!(windows) && selected.uninstall_pending {
                self.theme.warn(
                    "该插件上次未卸载完。若仍提示无法确认 Worker 退出，请从管理菜单停止 Agent，再回这里确认重试。重试不会强停旧 Worker，也不会跳过独立所有者检查。",
                );
            }
            if !confirm(
                &self.theme,
                &format!("确认卸载插件「{display_name}」及其版本文件（保留插件配置）？"),
                false,
            )? {
                return Ok(false);
            }
        }
        self.installation.reload_or_remove(id, reload)?;
        self.theme.success(format!(
            "插件「{display_name}」{}。",
            if reload { "已重载" } else { "已卸载" }
        ));
        Ok(true)
    }
}
