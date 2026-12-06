import { buildFields, element } from './schema.js';

import { startNodes } from './nodes.js';
import { attachPluginManagement } from './plugin-management.js';
import { attachTerminal } from './terminal.js';
import { attachInstances } from './instances.js';
import { attachFiles } from './files.js';
import { safeDraft, CREATE, OFFLINE_SUBMIT } from './file-protocol.mjs';
const pretty = (value) => JSON.stringify(value, null, 2);
const invoke = '/gsm.agent.v1.PluginService/Invoke';
const phases = { not_sent:'未发送', rpc:'gRPC', deadline:'等待回执超时', response:'响应解码失败', config:'接入信息错误', identity:'节点身份或协议不匹配', certificate:'证书指纹不匹配', tls:'TLS 失败', transport:'节点不可达', local:'本地界面连接中断' };

async function api(path, data, headers) {
  const response = await fetch(`/api/${path}`, { method:'POST', mode:'same-origin', credentials:'omit', cache:'no-store', redirect:'error', headers:{'X-GSM-Dev-Client':'1', 'Content-Type':'application/json', ...headers}, body:JSON.stringify(data ?? {}) });
  if (!response.ok) throw new Error('local request failed');
  return response.json();
}

function notice(node, value) { node.hidden = !value; node.textContent = value || ''; }
function explain(reply) {
  if (!reply) return '';
  return [reply.code || phases[reply.phase], reply.reason].filter(Boolean).join('：');
}

function createWorkbench(target, methods) {
const root = document.getElementById('workbench-template').content.firstElementChild.cloneNode(true);
const ui = Object.fromEntries(['state','node','version','boot','reconnect','refresh','connection-problem','standard-tab','advanced-tab','standard','advanced','action','action-detail','fields','form-problem','run','inspect','method','signature','message','metadata','deadline','send','use-standard','receipt','receipt-meta','result-problem','response','copy','copy-status','history'].map((id) => [id, root.querySelector(`#${id}`)]));
const model = { snapshot: null, methods, actionKey:'', actionSignature:'', options:[], read:() => ({}), history:[], active: null, prepared: null, drafts: new Map(), sending:false, refreshing:false, revision:0 };
const call = (path, data, headers) => api(`nodes/${target.id}/${path}`, data, headers);
const files = attachFiles(root, {call, explain, inspect:inspectFrame});
const updatePluginManagement = attachPluginManagement(root, call, explain, () => refresh('refresh'));
const terminal = attachTerminal(root, {targetId:target.id, call, explain});
const instances = attachInstances(root, { call, explain, openTerminal:terminal.openInstance, inspect:inspectFrame });
root.insertBefore(root.querySelector('.instance-panel'), root.querySelector('.pty-panel'));
root.querySelector('#target-name').textContent = target.name;

function renderSnapshot(snapshot) {
  model.snapshot = snapshot;
  updatePluginManagement(snapshot);
  terminal.update(snapshot);
  instances.update(snapshot);
  files.update(snapshot);
  const {connected, problem, node, capabilities, capabilityProblem} = snapshot;
  ui.state.dataset.state = connected ? 'connected' : problem ? 'offline' : 'waiting';
  ui.state.textContent = connected ? '节点已连接' : problem ? '节点未连接' : '正在查询节点';
  ui.node.textContent = node?.nodeId || '—';
  ui.version.textContent = node ? `${node.agentVersion || '—'} / ${node.apiMajor}.${node.apiMinor}` : '—';
  ui.boot.textContent = node?.bootId || '—';
  notice(ui['connection-problem'], explain(problem || capabilityProblem));
  // 暂时离线时保留此节点的未提交表单；实际能力表变化时再重新生成。
  if (!capabilities && model.options.length) {
    renderControls();
    return;
  }
  const options = (Array.isArray(capabilities?.plugins) ? capabilities.plugins : []).flatMap((plugin) =>
    (Array.isArray(plugin.actions) ? plugin.actions : []).filter((action) => action.name !== OFFLINE_SUBMIT).map((action) => ({ key:JSON.stringify([plugin.pluginId, action.name]), plugin, action })));
  const signature = JSON.stringify(options.map(({key,plugin,action}) => [key, plugin.pluginVersion, plugin.generation, action.inputSchema]));
  if (signature !== model.actionSignature || !options.length) {
    const prior = model.actionKey;
    model.options = options;
    model.actionSignature = signature;
    ui.action.replaceChildren(...options.map(({key,plugin,action}) => new Option(`${plugin.pluginId} / ${action.name}`, key)));
    if (!options.length) ui.action.append(new Option(connected ? capabilities ? '没有就绪动作' : '尚未取得就绪能力' : '节点未连接', ''));
    else if (options.some(({key}) => key === prior)) ui.action.value = prior;
    renderAction();
  }
  renderControls();
}

function renderAction() {
  const current = model.options.find(({key}) => key === ui.action.value);
  const schema = current?.action.inputSchema;
  const schemaKey = JSON.stringify([current?.key, schema]);
  if (schemaKey !== model.fieldKey) {
    model.fieldKey = schemaKey;
    model.read = buildFields(ui.fields, schema);
    notice(ui['form-problem'], '');
  }
  model.actionKey = current?.key || '';
  const {pluginVersion, generation} = current?.plugin || {};
  ui['action-detail'].textContent = current ? `插件 ${pluginVersion || '—'} · 代次 ${generation ?? '—'}` : '';
  renderControls();
}

function renderMethods() {
  const selected = ui.method.value;
  ui.method.replaceChildren();
  const groups = new Map();
  for (const method of model.methods) {
    if (!groups.has(method.service)) {
      const group = element('optgroup'); group.label = method.service; groups.set(method.service, group); ui.method.append(group);
    }
    const option = new Option(`${method.name}${method.implemented ? '' : '（未实现）'}`, method.path);
    option.disabled = !method.implemented;
    groups.get(method.service).append(option);
  }
  const defaultPath = selected || model.methods.find((method) => method.implemented)?.path;
  if (defaultPath) ui.method.value = defaultPath;
  model.selectedMethod = ui.method.value;
  showMethod();
}

function showMethod() {
  const method = model.methods.find((item) => item.path === ui.method.value);
  ui.signature.textContent = method ? `${method.input} → ${method.output}` : '';
  renderControls();
}

function renderControls() {
  const connected = model.snapshot?.connected;
  const hasCapabilities = connected && Boolean(model.snapshot.capabilities);
  ui.action.disabled = !hasCapabilities || !model.options.length;
  ui.run.disabled = model.sending || !hasCapabilities || !model.actionKey;
  ui.inspect.disabled = !hasCapabilities || !model.actionKey;
  ui.send.disabled = model.sending || !connected || !model.methods.some((method) => method.path === ui.method.value && method.implemented);
  ui.refresh.disabled = model.refreshing || !connected;
  ui.reconnect.disabled = model.refreshing;
  ui['use-standard'].hidden = !model.prepared;
}

function frame() {
  const {plugin,action} = model.options.find(({key}) => key === model.actionKey);
  const input = model.read();
  return { method:invoke, message:pretty({requestId:`r-${crypto.randomUUID()}`,pluginId:plugin.pluginId, action:action.name,input}), metadata:'{}', deadlineMs:10000 };
}

function standardFrame(reuse) {
  if (!ui.standard.reportValidity()) return;
  try {
    const next = frame();
    if (reuse && model.prepared) {
      const current = JSON.parse(next.message);
      const prior = JSON.parse(model.prepared.message);
      if (current.pluginId === prior.pluginId && current.action === prior.action && pretty(current.input) === pretty(prior.input)) return model.prepared;
    }
    notice(ui['form-problem'], '');
    return next;
  } catch (error) { notice(ui['form-problem'], error.message); }
}

function currentDraft() {
  return {message:ui.message.value, metadata:ui.metadata.value, deadlineMs:ui.deadline.value};
}

function fillDraft(draft) {
  ui.message.value = draft.message; ui.metadata.value = draft.metadata; ui.deadline.value = draft.deadlineMs;
}

function clearSensitiveDraft() {
  const draft = currentDraft();
  const safe = safeDraft({...draft, method:model.selectedMethod});
  if (safe.message !== draft.message) fillDraft(safe);
}

function saveDraft() {
  if (model.selectedMethod) model.drafts.set(model.selectedMethod, safeDraft({...currentDraft(), method:model.selectedMethod}));
}

function loadStandard() {
  if (model.prepared) inspectFrame(model.prepared);
}

function inspectFrame(frame) {
  if (!model.methods.some((method) => method.path === frame.method && method.implemented)) return;
  saveDraft();
  ui.method.value = frame.method;
  model.selectedMethod = frame.method;
  fillDraft(frame);
  showMode('advanced');
}

function showMode(mode) {
  if (mode !== 'advanced') clearSensitiveDraft();
  files.show(mode);
  ui.standard.hidden = mode !== 'standard';
  ui.advanced.hidden = mode !== 'advanced';
  ui['standard-tab'].setAttribute('aria-pressed', String(mode === 'standard'));
  ui['advanced-tab'].setAttribute('aria-pressed', String(mode === 'advanced'));
  renderControls();
}

async function send(frame, source) {
  if (model.sending || !root.isConnected || !model.snapshot?.connected) return;
  model.sending = true;
  renderControls();
  ui.receipt.textContent = '等待节点回执';
  ui.receipt.removeAttribute('data-ok'); ui.receipt.removeAttribute('data-error');
  ui['receipt-meta'].hidden = true;
  notice(ui['result-problem'], '');
  ui.response.textContent = '—';
  ui.copy.disabled = true;
  ui['copy-status'].textContent = '';
  ui.history.disabled = true;
  let reply;
  try { reply = await call('send', frame); }
  catch { reply = { phase:'local', reason:'本地连接中断，未取得回执', outcomeUnknown:frame.method === invoke || frame.method === CREATE || /\/PluginManagementService\/(?!ListPlugins$)/.test(frame.method) }; }
  finally { model.sending = false; renderControls(); }
  const entry = {reply, source, method:frame.method.split('/').at(-1)};
  model.history.unshift(entry); model.history.length = Math.min(model.history.length, 30);
  ui.history.replaceChildren(...model.history.map(({reply,source,method}, index) => new Option(`${source} · ${method} · ${reply.code || phases[reply.phase] || '无状态'}${reply.requestId ? ` · ${reply.requestId}` : ''}`, String(index))));
  ui.history.disabled = false;
  renderReply(entry);
}

function renderReply(entry) {
  model.active = entry;
  const {reply, method} = entry;
  const {phase,code,response,reason,requestId,elapsedMs,outcomeUnknown} = reply;
  ui.receipt.textContent = `${method} · ${code || phases[phase] || '无 gRPC 状态'}${outcomeUnknown ? ' · 结果未知' : ''}`;
  const operationProblem = response?.applied === true ? null : response?.problem?.message;
  ui.receipt.dataset.ok = String(code === 'OK' && !reason && !operationProblem);
  ui.receipt.dataset.error = String(code !== 'OK' || Boolean(reason || operationProblem));
  const facts = [['请求号', requestId || '—'], ['耗时', Number.isFinite(elapsedMs) && phase !== 'not_sent' ? `${elapsedMs} ms` : '—']];
  if (response?.pluginVersion !== undefined) facts.push(['实际插件版本', response.pluginVersion]);
  if (response?.generation !== undefined) facts.push(['实际代次', response.generation]);
  ui['receipt-meta'].replaceChildren(...facts.flatMap(([label, value]) => [element('dt', label), element('dd', value)]));
  ui['receipt-meta'].hidden = false;
  notice(ui['result-problem'], [reason || operationProblem, outcomeUnknown ? '此调用没有确定结果；客户端没有自动重发。' : null].filter(Boolean).join(' '));
  ui.response.textContent = response === undefined || response === null ? '—' : pretty(response);
  ui.copy.disabled = false;
  ui['copy-status'].textContent = '';
}

async function refresh(path) {
  if (model.refreshing) return;
  model.refreshing = true; model.revision++; renderControls();
  try {
    const {value, problem} = await call(path);
    renderSnapshot(value ?? {connected:false, problem});
  } catch {
    renderSnapshot({connected:false, problem:{phase:'local',reason:'本地界面连接已中断'}});
  }
  finally { model.refreshing = false; model.revision++; renderControls(); }
}

ui.action.addEventListener('change', renderAction);
ui['standard-tab'].addEventListener('click', () => showMode('standard'));
ui['advanced-tab'].addEventListener('click', () => showMode('advanced'));
ui.standard.addEventListener('submit', (event) => {
  event.preventDefault();
  const next = standardFrame(false);
  if (!next) return;
  model.prepared = next;
  void send(next, '标准');
});
ui.inspect.addEventListener('click', () => {
  const next = standardFrame(true);
  if (!next) return;
  model.prepared = next;
  if (model.selectedMethod !== invoke && !model.drafts.has(invoke)) loadStandard();
  else if (model.selectedMethod === invoke && ui.message.value.trim() === '{}' && ui.metadata.value.trim() === '{}' && ui.deadline.value === '10000') loadStandard();
  showMode('advanced');
});
ui['use-standard'].addEventListener('click', loadStandard);
ui.method.addEventListener('change', () => {
  saveDraft(); model.selectedMethod = ui.method.value;
  fillDraft(model.drafts.get(model.selectedMethod) || { message:'{}', metadata:'{}', deadlineMs:10000 });
  showMethod();
});
ui.advanced.addEventListener('submit', (event) => {
  event.preventDefault();
  const frame = {...currentDraft(), method:ui.method.value, deadlineMs:Number(ui.deadline.value)};
  clearSensitiveDraft();
  void send(frame, '高级');
});
ui.refresh.addEventListener('click', () => void refresh('refresh'));
ui.reconnect.addEventListener('click', () => void refresh('reconnect'));
ui.history.addEventListener('change', () => renderReply(model.history[Number(ui.history.value)]));
ui.copy.addEventListener('click', async () => {
  if (!model.active) return;
  const value = pretty(model.active.reply);
  try { await navigator.clipboard.writeText(value); ui['copy-status'].textContent = '已复制脱敏响应'; return; } catch { /* 回环 HTTP 浏览器可能拒绝剪贴板权限。 */ }
  if (!root.isConnected) return;
  const input = element('textarea'); input.value = value; input.className = 'copy-fallback'; input.readOnly = true;
  ui['copy-status'].replaceChildren(input); input.select();
  if (document.execCommand('copy')) ui['copy-status'].textContent = '已复制脱敏响应';
  else { ui['copy-status'].prepend('无法自动复制，请从选中的文本手动复制：'); input.focus(); input.select(); }
});

renderMethods();
return {
  root,
  deactivate() { terminal.deactivate(); instances.deactivate(); files.deactivate(); clearSensitiveDraft(); },
  revision: () => model.revision,
  applySnapshot(snapshot, revision) {
    if (!model.refreshing && model.revision === revision) renderSnapshot(snapshot);
  },
};
}

startNodes({api, explain, createWorkbench});
