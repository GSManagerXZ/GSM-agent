import {pluginConfigEditor} from './plugin-config-editor.mjs';

const service = '/gsm.agent.v1.PluginManagementService/';

function add(parent, tag, text) {
  const node = document.createElement(tag);
  node.textContent = text;
  parent.append(node);
  return node;
}

function target(value) { return value ? `${value.os}/${value.arch}` : '未声明'; }

function describe(row, metadata) {
  add(row, 'strong', `${metadata.name || metadata.pluginId} · ${metadata.version || '—'}`);
  add(row, 'p', metadata.description || '未提供插件描述').className = 'minor';
  const supported = (metadata.supportedTargets || []).map(target).join('、');
  const dependencies = (metadata.dependencies || []).map((dep) => `${dep.pluginId}${dep.versionRequirement ? ` ${dep.versionRequirement}` : ''}`).join('、');
  add(row, 'p', [metadata.pluginId, `包目标 ${target(metadata.packageTarget)}`, `支持 ${supported || '未声明'}`, metadata.agentVersionRequirement && `要求 Agent ${metadata.agentVersionRequirement}`, dependencies && `依赖 ${dependencies}`].filter(Boolean).join(' · ')).className = 'minor';
}

export function attachPluginManagement(root, call, explain, refreshCapabilities) {
  const pane = root.querySelector('#plugin-management');
  const refresh = pane.querySelector('[data-plugin-refresh]');
  const controls = pane.querySelector('[data-plugin-controls]');
  const installed = pane.querySelector('[data-plugin-installed]');
  const candidates = pane.querySelector('[data-plugin-candidates]');
  const notice = pane.querySelector('[data-plugin-notice]');
  let snapshot, inventory, busy = false, epoch = 0;
  const editor = pluginConfigEditor({root, request, add, action, async refresh() {
    await load();
    if (root.isConnected && snapshot?.connected) await refreshCapabilities();
  }});

  function buttons() {
    refresh.disabled = busy || !snapshot?.connected;
    controls.disabled = refresh.disabled || !inventory;
  }

  async function request(method, data = {}, write = false) {
    try {
      return await call('send', { method:service + method, message:JSON.stringify(data), metadata:'{}', deadlineMs:write ? 60000 : 20000 });
    } catch {
      return { reason:write ? '连接中断，操作结果未知；请先刷新，不要直接再次提交。' : '无法从节点读取数据。', outcomeUnknown:write };
    }
  }

  function action(parent, label, handler, disabled = false) {
    const button = add(parent, 'button', label);
    button.type = 'button';
    button.disabled = disabled;
    if (handler) button.addEventListener('click', handler);
    return button;
  }

  function render() {
    const active = editor.current();
    let kept = false;
    installed.replaceChildren();
    candidates.replaceChildren();
    if (!inventory) { editor.close(); return; }
    const installedItems = inventory.installed || [];
    const candidateItems = inventory.candidates || [];
    if (!installedItems.length) add(installed, 'p', '节点没有已装插件。').className = 'minor';
    if (!candidateItems.length) add(candidates, 'p', '节点没有离线安装候选。').className = 'minor';
    for (const item of installedItems) {
      const row = add(installed, 'article', '');
      const metadata = item.metadata;
      const pluginId = metadata.pluginId;
      describe(row, metadata);
      const state = [item.enabled ? (item.generation ? '已启用、可调用' : '已启用、未就绪') : '已禁用', item.uninstallPending && '卸载未完成', item.stoppingGenerations?.length && `待停止代次：${item.stoppingGenerations.join('、')}`].filter(Boolean).join(' · ');
      add(row, 'p', state).className = 'minor';
      if (item.problem) add(row, 'p', item.problem.message).className = 'problem';
      const actions = add(row, 'div', ''); actions.className = 'node-actions';
      action(actions, item.enabled ? '禁用' : '启用', () => void change('SetPluginEnabled', {pluginId, enabled:!item.enabled}), !item.enabled && Boolean(item.uninstallPending || item.stoppingGenerations?.length));
      if (inventory.supportsReload === true && item.enabled && !item.uninstallPending) {
        action(actions, '重载', () => {
          const mode = item.customReload && item.generation ? '将由原 Worker 应用配置。' : '节点会确认旧 Worker 已退出，再启动同一插件；期间此插件可能暂不可用。';
          if (window.confirm(`重载 ${pluginId}？${mode}`)) void change('ReloadPlugin', {pluginId});
        });
      }
      const generations = [...new Set([...(item.stoppingGenerations || []), item.workerGeneration].filter(Boolean))];
      for (const generation of generations) {
        const bootId = inventory.bootId;
        action(actions, `强停代次 ${generation}`, () => {
          if (window.confirm(`强制停止 ${pluginId} 的 Worker 代次 ${generation}？未完成的调用可能没有结果。`)) void change('ForceStopPlugin', {pluginId, generation:String(generation), bootId});
        });
      }
      action(actions, item.uninstallPending ? '继续卸载' : '卸载', () => {
        if (window.confirm(`卸载 ${pluginId}？节点会先禁用插件，确认 Worker 退出后再删除安装文件。`)) void change('UninstallPlugin', {pluginId});
      });
      if (inventory.supportsConfigEdit === true && item.hasEditableConfig === true && !item.uninstallPending) {
        const opener = action(actions, '编辑配置', () => editor.open(pluginId, row, opener));
        if (active?.id === pluginId) { row.append(active.box); kept = true; }
      }
    }
    if (!kept) editor.close();
    for (const item of candidateItems) {
      const row = add(candidates, 'article', '');
      const {metadata, archiveSha256, packageDigest, selectable, problem} = item;
      describe(row, metadata);
      if (problem) add(row, 'p', problem.message).className = 'problem';
      add(row, 'p', `包摘要：${packageDigest || '—'}`).className = 'minor';
      action(row, selectable ? '安装' : '不可安装', () => void change('InstallPlugin', {pluginId:metadata.pluginId, archiveSha256, packageDigest}), !selectable);
    }
    for (const problem of inventory.catalogProblems || []) add(candidates, 'p', problem.message).className = 'problem';
  }

  const isCurrent = (ticket) => ticket === epoch && root.isConnected && snapshot?.connected;

  async function read(ticket, message = '') {
    const reply = await request('ListPlugins');
    if (!isCurrent(ticket)) return;
    if (reply.code !== 'OK' || !reply.response) {
      inventory = undefined;
      const failure = reply.code === 'UNIMPLEMENTED' ? '此节点的 Agent 版本没有插件管理接口。' : (explain(reply) || reply.reason || '无法读取节点插件列表。');
      notice.textContent = [message, failure].filter(Boolean).join(' ');
    } else if (snapshot?.node?.bootId && reply.response.bootId !== snapshot.node.bootId) {
      inventory = undefined;
      notice.textContent = [message, '节点已重启，请重新连接后再管理插件。'].filter(Boolean).join(' ');
    } else {
      inventory = reply.response;
      notice.textContent = [message, `节点 ${target(inventory.nodeTarget)} · Agent ${inventory.agentVersion || '—'}`].filter(Boolean).join(' ');
    }
    render();
  }

  async function load() {
    if (busy || !snapshot?.connected || !root.isConnected) return;
    busy = true;
    const ticket = ++epoch;
    buttons();
    notice.textContent = '正在读取节点插件列表…';
    try { await read(ticket); } finally { if (isCurrent(ticket)) { busy = false; buttons(); } }
  }

  async function change(method, data) {
    if (busy || !inventory || !snapshot?.connected || !root.isConnected) return;
    busy = true;
    const ticket = ++epoch;
    buttons();
    notice.textContent = '等待节点操作回执…';
    let message;
    try {
      const reply = await request(method, {requestId:`plugin-${crypto.randomUUID()}`, ...data}, true);
      if (!isCurrent(ticket)) return;
      if (reply.code === 'OK') {
        message = reply.response?.applied === true ? '操作已完成。' : (reply.response?.problem?.message || '节点未完成操作。');
      } else {
        message = [explain(reply) || reply.reason, reply.outcomeUnknown && '结果未知，客户端未重新提交。'].filter(Boolean).join(' ');
      }
      await read(ticket, message);
      if (isCurrent(ticket)) await refreshCapabilities();
    } finally { if (isCurrent(ticket)) { busy = false; buttons(); } }
  }

  function deactivate() {
    ++epoch;
    busy = false;
    editor.close();
    buttons();
  }

  refresh.addEventListener('click', () => void load());
  pane.addEventListener('toggle', () => {
    if (pane.open && !inventory) void load();
    if (!pane.open) editor.close();
  });
  buttons();
  return {deactivate, update(next) {
    const boot = next?.node?.bootId;
    const previousBoot = snapshot?.node?.bootId;
    snapshot = next;
    if (!next?.connected || (boot && previousBoot && boot !== previousBoot)) {
      deactivate();
      inventory = undefined;
      render();
      notice.textContent = next?.connected ? '节点已重启，请刷新插件列表。' : '节点未连接。';
    }
    editor.update(next);
    buttons();
  }};
}
