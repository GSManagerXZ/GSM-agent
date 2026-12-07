import { buildFields, element } from './schema.js';

import { startNodes } from './nodes.js';
import { attachPluginManagement } from './plugin-management.js';
import {isConfigMethod, GET_CONFIG, plaintextConfigWarning} from './plugin-config.mjs';
import { attachTerminal } from './terminal.js';
import { attachInstances } from './instances.js';
import { attachFiles } from './files.js';
import { safeDraft, CREATE, OFFLINE_SUBMIT } from './file-protocol.mjs';
import {WATCH, resourceSubscription} from './resources.mjs';
import {attachPackageMaintenance} from './package-maintenance.js';
import {BEGIN, isMutation as packageMutation} from './package-protocol.mjs';
const pretty = (value) => JSON.stringify(value, null, 2);
const invoke = '/gsm.agent.v1.PluginService/Invoke';
const phases = { not_sent:'未发送', rpc:'gRPC', deadline:'等待回执超时', response:'响应解码失败', config:'接入信息错误', identity:'节点身份或协议不匹配', certificate:'证书指纹不匹配', tls:'TLS 失败', transport:'节点不可达', local:'本地界面连接中断' };

function post(path, data, headers, signal) {
  return fetch(`/api/${path}`, { method:'POST', mode:'same-origin', credentials:'omit', cache:'no-store', redirect:'error', headers:{'X-GSM-Dev-Client':'1', 'Content-Type':'application/json', ...headers}, body:JSON.stringify(data ?? {}), signal });
}

async function api(path, data, headers) {
  const response = await post(path, data, headers);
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
const ui = Object.fromEntries(['state','node','version','boot','reconnect','refresh','connection-problem','standard-tab','advanced-tab','standard','advanced','action','action-detail','fields','form-problem','run','inspect','method','signature','config-transport-warning','message','metadata','deadline','send','stop-resources','direct-package','use-standard','receipt','receipt-meta','result-problem','response','copy','copy-status','history'].map((id) => [id, root.querySelector(`#${id}`)]));
const model = { snapshot: null, methods, actionKey:'', actionSignature:'', options:[], read:() => ({}), history:[], active: null, prepared: null, drafts: new Map(), sending:false, refreshing:false, revision:0 };
const call = (path, data, headers) => api(`nodes/${target.id}/${path}`, data, headers);
const files = attachFiles(root, {call, explain, inspect:inspectFrame});
const plugins = attachPluginManagement(root, call, explain, () => refresh('refresh'));
let configEpoch = 0, configReceipt = false;
const packages = attachPackageMaintenance(root, {call, explain, inspect:inspectFrame, targetName:target.name,
  refreshCapabilities:() => refresh('refresh'), rawBusy:() => model.sending,
  onControls:() => { if (model.snapshot) renderControls(); }});
const terminal = attachTerminal(root, {targetId:target.id, call, explain});
const openResources = (frame, signal) => post(`nodes/${target.id}/resources`, frame, undefined, signal);
const rawResources = resourceSubscription(openResources, renderRawResource);
let rawProvider, rawGeneration;
const resourceGeneration = (snapshot, provider) => snapshot?.capabilities?.plugins?.find((plugin) => plugin.pluginId === provider && plugin.streamingMethods?.includes(WATCH))?.generation;
const instances = attachInstances(root, {call, explain, openTerminal:terminal.openInstance, inspect:inspectFrame,
  openResources, onRunSelection:() => rawResources.stop('原运行选择已改变；已关闭资源订阅。')});
root.insertBefore(root.querySelector('.instance-panel'), root.querySelector('.pty-panel'));
root.querySelector('#target-name').textContent = target.name;

function renderSnapshot(snapshot) {
  const bootChanged = model.snapshot?.node?.bootId !== snapshot?.node?.bootId;
  model.snapshot = snapshot;
  if (!snapshot.connected || bootChanged || (rawProvider && resourceGeneration(snapshot, rawProvider) !== rawGeneration)) {
    rawResources.stop('节点连接或提供方代次已改变；已关闭资源订阅。');
  }
  if (!snapshot.connected || bootChanged) clearConfigContext();
  plugins.update(snapshot);
  packages.update(snapshot);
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
  const stream = method?.path === WATCH;
  const detail = stream ? ' · 服务端流（deadline 0 = 手动停止）' : method?.path === BEGIN ? ' · 回执不显示一次性票据；可选用原始请求直传所选包。' : '';
  ui.signature.textContent = method ? `${method.input} → ${method.output}${detail}` : '';
  const config = isConfigMethod(method?.path);
  if (config) ui.signature.textContent += ' · 配置回执仅临时显示，不记入历史。';
  renderConfigWarning();
  ui.deadline.min = stream ? '0' : '1';
  renderControls();
}

function renderConfigWarning() {
  notice(ui['config-transport-warning'], isConfigMethod(ui.method.value) && model.snapshot?.fileTransferHttp ? plaintextConfigWarning : '');
}

function renderControls() {
  renderConfigWarning();
  const connected = model.snapshot?.connected;
  const hasCapabilities = connected && Boolean(model.snapshot.capabilities);
  ui.action.disabled = !hasCapabilities || !model.options.length;
  ui.run.disabled = model.sending || !hasCapabilities || !model.actionKey;
  ui.inspect.disabled = !hasCapabilities || !model.actionKey;
  const watch = ui.method.value === WATCH;
  ui.send.textContent = watch ? '开始资源订阅' : '发送请求';
  ui.send.disabled = model.sending || rawResources.active() || !connected || !model.methods.some((method) => method.path === ui.method.value && method.implemented) ||
    (packageMutation(ui.method.value) && !packages.canAdvanced());
  ui['stop-resources'].hidden = !watch;
  ui['stop-resources'].disabled = !rawResources.active();
  ui['direct-package'].hidden = ui.method.value !== BEGIN;
  ui['direct-package'].disabled = !packages.canDirect() || model.sending || rawResources.active();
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
  if (isConfigMethod(model.selectedMethod)) {
    fillDraft({message:'{}', metadata:'{}', deadlineMs:10000});
    return;
  }
  const draft = currentDraft();
  const safe = safeDraft({...draft, method:model.selectedMethod});
  if (safe.message !== draft.message) fillDraft(safe);
}

function clearConfigContext() {
  configEpoch++;
  if (isConfigMethod(model.selectedMethod)) clearSensitiveDraft();
  if (!configReceipt) return;
  configReceipt = false;
  model.active = null;
  ui.receipt.textContent = '尚未发送请求';
  ui.receipt.removeAttribute('data-ok'); ui.receipt.removeAttribute('data-error');
  ui['receipt-meta'].replaceChildren(); ui['receipt-meta'].hidden = true;
  ui.response.textContent = '—'; ui.copy.disabled = true; ui['copy-status'].textContent = '';
  ui.history.disabled = model.sending || !model.history.length;
  notice(ui['result-problem'], '');
}

function saveDraft() {
  if (model.selectedMethod && !isConfigMethod(model.selectedMethod)) model.drafts.set(model.selectedMethod, safeDraft({...currentDraft(), method:model.selectedMethod}));
}

function loadStandard() {
  if (model.prepared) inspectFrame(model.prepared);
}

function inspectFrame(frame) {
  if (!model.methods.some((method) => method.path === frame.method && method.implemented)) return;
  rawResources.stop('原请求已替换；已关闭资源订阅。');
  instances.stopResources('已切换到原始请求；如需继续，请手动开始订阅。');
  clearConfigContext();
  saveDraft();
  ui.method.value = frame.method;
  model.selectedMethod = frame.method;
  fillDraft(frame);
  showMethod();
  showMode('advanced');
}

function showMode(mode) {
  if (mode !== 'advanced') {
    clearConfigContext();
    clearSensitiveDraft();
    rawResources.stop('已离开高级模式；已关闭资源订阅。');
  } else {
    plugins.deactivate();
    instances.stopResources('已离开标准模式；已关闭资源订阅。');
  }
  instances.showMode(mode);
  files.show(mode);
  ui.standard.hidden = mode !== 'standard';
  ui.advanced.hidden = mode !== 'advanced';
  ui['standard-tab'].setAttribute('aria-pressed', String(mode === 'standard'));
  ui['advanced-tab'].setAttribute('aria-pressed', String(mode === 'advanced'));
  renderControls();
}

function renderRawResource(event) {
  if (event.type === 'idle') { renderControls(); return; }
  if (event.type === 'starting') {
    ui.receipt.textContent = '等待资源订阅回执';
    ui.receipt.removeAttribute('data-ok'); ui.receipt.removeAttribute('data-error');
    ui['receipt-meta'].hidden = true;
    ui.history.disabled = true;
    model.active = null;
    ui.response.textContent = '—'; ui.copy.disabled = true; ui['copy-status'].textContent = '';
    notice(ui['result-problem'], '');
  } else if (event.type === 'reading') {
    renderReply({method:'Watch', reply:{phase:'rpc', code:'OK', response:event.reading}});
    ui.receipt.textContent = 'Watch · 正在接收资源样本';
  } else if (event.type === 'problem') {
    renderReply({method:'Watch', reply:event.problem});
  } else {
    ui.receipt.textContent = event.type === 'ready' ? 'Watch · 已订阅，等待样本' : event.text || 'Watch · 订阅已结束';
  }
  if (!rawResources.active() || ['end', 'problem', 'stopped'].includes(event.type)) ui.history.disabled = !model.history.length;
  renderControls();
}

async function send(frame, source) {
  if (model.sending || rawResources.active() || !root.isConnected || !model.snapshot?.connected ||
      (packageMutation(frame.method) && !packages.canAdvanced())) return;
  clearConfigContext();
  const config = isConfigMethod(frame.method);
  const ticket = configEpoch;
  configReceipt = config;
  model.sending = true;
  packages.render();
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
  catch { reply = { phase:'local', reason:'本地连接中断，未取得回执', outcomeUnknown:frame.method === invoke || frame.method === CREATE || packageMutation(frame.method) || (frame.method !== GET_CONFIG && /\/PluginManagementService\/(?!ListPlugins$)/.test(frame.method)) }; }
  finally { model.sending = false; packages.render(); }
  const entry = {reply, source, method:frame.method.split('/').at(-1)};
  if (config) {
    ui.history.disabled = !model.history.length;
    if (ticket === configEpoch && root.isConnected && model.snapshot?.connected && !ui.advanced.hidden && ui.method.value === frame.method) renderReply(entry, true);
    return;
  }
  if (source === '高级') packages.trackAdvanced(frame, reply);
  model.history.unshift(entry); model.history.length = Math.min(model.history.length, 30);
  ui.history.replaceChildren(...model.history.map(({reply,source,method}, index) => new Option(`${source} · ${method} · ${reply.code || phases[reply.phase] || '无状态'}${reply.requestId ? ` · ${reply.requestId}` : ''}`, String(index))));
  ui.history.disabled = false;
  renderReply(entry);
}

function renderReply(entry, transient = false) {
  if (!transient && configReceipt) clearConfigContext();
  model.active = transient ? null : entry;
  const {reply, method} = entry;
  const {phase,code,response,reason,requestId,elapsedMs,outcomeUnknown} = reply;
  ui.receipt.textContent = `${method} · ${code || phases[phase] || '无 gRPC 状态'}${outcomeUnknown ? ' · 结果未知' : ''}`;
  const configFailure = method === 'SavePluginConfig' && code === 'OK' &&
    !['PLUGIN_CONFIG_OUTCOME_RELOADED', 'PLUGIN_CONFIG_OUTCOME_SAVED', 'PLUGIN_CONFIG_OUTCOME_UNCHANGED'].includes(response?.outcome);
  const operationProblem = configFailure ? response?.message || '节点未确认保存配置成功。' :
    response?.applied === true ? null : response?.problem?.message;
  ui.receipt.dataset.ok = String(code === 'OK' && !reason && !operationProblem);
  ui.receipt.dataset.error = String(code !== 'OK' || Boolean(reason || operationProblem));
  const facts = [['请求号', requestId || '—'], ['耗时', Number.isFinite(elapsedMs) && phase !== 'not_sent' ? `${elapsedMs} ms` : '—']];
  if (response?.pluginVersion !== undefined) facts.push(['实际插件版本', response.pluginVersion]);
  if (response?.generation !== undefined) facts.push(['实际代次', response.generation]);
  ui['receipt-meta'].replaceChildren(...facts.flatMap(([label, value]) => [element('dt', label), element('dd', value)]));
  ui['receipt-meta'].hidden = false;
  notice(ui['result-problem'], [reason || operationProblem, outcomeUnknown ? '此调用没有确定结果；客户端没有自动重发。' : null].filter(Boolean).join(' '));
  ui.response.textContent = response === undefined || response === null ? '—' : pretty(response);
  ui.copy.disabled = transient;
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
  rawResources.stop('已切换方法；已关闭资源订阅。');
  clearConfigContext();
  saveDraft(); model.selectedMethod = ui.method.value;
  fillDraft(model.drafts.get(model.selectedMethod) || { message:'{}', metadata:'{}', deadlineMs:model.selectedMethod === WATCH ? 0 : 10000 });
  showMethod();
});
ui.advanced.addEventListener('submit', (event) => {
  event.preventDefault();
  const frame = {...currentDraft(), method:ui.method.value, deadlineMs:Number(ui.deadline.value)};
  clearSensitiveDraft();
  if (frame.method === WATCH) {
    if (!model.sending && !rawResources.active() && root.isConnected && model.snapshot?.connected) {
      rawProvider = undefined;
      try { const message = JSON.parse(frame.message); rawProvider = message?.pluginId ?? message?.plugin_id; } catch { /* 由描述符编码回执说明语法错误。 */ }
      rawGeneration = resourceGeneration(model.snapshot, rawProvider);
      void rawResources.start(frame);
    }
  } else void send(frame, '高级');
});
ui['stop-resources'].addEventListener('click', () => rawResources.stop('已取消资源订阅。'));
ui['direct-package'].addEventListener('click', () => {
  if (ui.method.value !== BEGIN || !ui.advanced.reportValidity()) return;
  packages.direct({...currentDraft(), method:BEGIN, deadlineMs:Number(ui.deadline.value)});
});
ui.reconnect.addEventListener('click', () => {
  clearConfigContext();
  plugins.deactivate();
  rawResources.stop('正在重连节点；已关闭资源订阅。');
  instances.stopResources('正在重连节点；已关闭资源订阅。');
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
  deactivate() {
    rawResources.stop('已离开节点；已关闭资源订阅。');
    terminal.deactivate(); instances.deactivate(); files.deactivate(); packages.deactivate(); plugins.deactivate();
    clearConfigContext(); clearSensitiveDraft();
  },
  revision: () => model.revision,
  applySnapshot(snapshot, revision) {
    if (!model.refreshing && model.revision === revision) renderSnapshot(snapshot);
  },
};
}

startNodes({api, explain, createWorkbench});
