import { element } from './schema.js';
import {dockerRunningLimitSummary, resourceLimitFields, resourcePanel} from './instance-resources.js';
import {WATCH, resourceTarget} from './resources.mjs';

const INVOKE = '/gsm.agent.v1.PluginService/Invoke';
const GET_TASK = '/gsm.agent.v1.TaskService/GetTask';
const ATTACH = '/gsm.agent.v1.TerminalService/Attach';
const labels = { 'process.native':'原生进程', 'process.docker':'Docker' };
const states = { starting:'正在启动', running:'运行中', stopping:'正在停止', stopped:'已停止', exited:'已退出', unknown:'结果未知', owner_unavailable:'所有者不可达', outcome_unknown:'结果未知' };
const taskStates = { QUEUED:'排队中', RUNNING:'执行中', SUCCEEDED:'成功', FAILED:'失败', CANCELLED:'已取消', OUTCOME_UNKNOWN:'结果未知' };
const lifecycle = new Set(['instance.start', 'instance.stop', 'instance.restart']);

function button(text, type = 'button') { return Object.assign(element('button', text), { type }); }
function field(text, input) { const row = element('label', text); row.append(input); return row; }
function textbox(required = false) { return Object.assign(element('input'), { required, spellcheck:false, autocomplete:'off' }); }
function status() { const node = element('p'); node.setAttribute('role', 'status'); return node; }
function row(...children) { const node = element('div'); node.className = 'actions'; node.append(...children); return node; }
function frame(method, message) { return { method, message:JSON.stringify(message, null, 2), metadata:'{}', deadlineMs:10000 }; }
function inputRow(container, fields, values = {}) {
  const controls = {};
  const item = row(...fields.map(([key, label, type]) => {
    const input = textbox(type !== 'optional');
    if (type === 'port') Object.assign(input, {type:'number', min:'1', max:'65535', step:'1'});
    if (type === 'check') Object.assign(input, {type:'checkbox', required:false, checked:values[key] === true});
    else input.value = values[key] ?? '';
    controls[key] = input;
    return field(label, input);
  }));
  const remove = button('移除');
  remove.setAttribute('aria-label', `移除${fields[0][1]}`);
  remove.addEventListener('click', () => item.remove());
  item.append(remove);
  item.read = () => Object.fromEntries(Object.entries(controls).map(([key, input]) =>
    [key, input.type === 'checkbox' ? input.checked : input.type === 'number' ? input.valueAsNumber : input.value]));
  container.append(item);
  return Object.values(controls)[0];
}

export function attachInstances(root, {call, explain, inspect, openTerminal, openResources, onRunSelection}) {
  const limits = resourceLimitFields();
  const resources = resourcePanel({open:openResources, explain, inspect});
  const section = element('section'); section.className = 'instance-panel'; section.hidden = true;
  section.setAttribute('aria-label', '实例');
  const heading = element('header'); heading.className = 'pane-heading'; heading.append(element('h2', '实例'));
  const body = element('div'); body.className = 'instance-body';
  const provider = element('select'), picker = element('select');
  const refresh = button('刷新实例'), create = button('新建实例');
  const details = element('p'); details.className = 'instance-facts';
  const runningLimits = element('p'); runningLimits.className = 'instance-facts';
  const start = button('启动'), stop = button('停止'), restart = button('重启'), remove = button('删除实例');
  const terminal = button('打开终端'), check = button('查询原任务'), discard = button('清除查询提示');
  const raw = button('查看原始请求'), rawTask = button('查看任务查询请求');
  const result = status(), error = status(); error.className = 'problem';
  const statusControls = row(start, stop, restart, terminal, remove);
  const selection = element('div'); selection.className = 'instance-grid';
  selection.append(field('提供方', provider), field('已保存实例', picker), row(refresh, create));

  const form = element('form'); form.className = 'instance-form';
  const title = element('h3', '新建实例');
  const name = textbox(true), program = textbox(true), cwd = textbox(), mode = element('select');
  const record = Object.assign(element('input'), { type:'checkbox', checked:true });
  const nativeFields = element('div'); nativeFields.className = 'instance-grid';
  const size = (value, max) => Object.assign(element('input'), { type:'number', min:'1', max:String(max), required:true, value:String(value) });
  const cols = size(80, 500), rows = size(24, 300);
  const layout = element('div'); layout.className = 'instance-grid'; layout.append(field('初始列数', cols), field('初始行数', rows));
  const recordField = field('记录进程日志', record); recordField.className = 'instance-toggle';
  nativeFields.append(field('程序', program), field('工作目录（可选）', cwd), recordField, layout);
  const image = Object.assign(element('select'), {required:true});
  const refreshImages = button('刷新镜像');
  const dockerFields = element('div'); dockerFields.className = 'instance-stack';
  const ports = element('div'), mounts = element('div'), args = element('div');
  const portFields = [['hostPort', '主机端口', 'port'], ['containerPort', '容器端口', 'port'], ['hostIp', '绑定地址（可选）', 'optional']];
  const mountFields = [['source', '主机路径'], ['target', '容器路径'], ['readOnly', '只读', 'check']];
  const addPort = button('添加端口映射'), addMount = button('添加数据挂载'), addArg = button('添加参数');
  addPort.addEventListener('click', () => inputRow(ports, portFields).focus());
  addMount.addEventListener('click', () => inputRow(mounts, mountFields).focus());
  function addArgument(value = '') {
    const input = inputRow(args, [['value', '独立参数']], {value});
    input.required = false;
    return input;
  }
  addArg.addEventListener('click', () => addArgument().focus());
  dockerFields.append(row(field('已有镜像', image), refreshImages), ports, row(addPort), mounts, row(addMount));
  const identity = element('div'); identity.className = 'instance-grid'; identity.append(field('实例名称', name), field('启动方式', mode));
  const save = button('保存配置', 'submit'); save.className = 'primary';
  form.append(title, identity, nativeFields, dockerFields, limits.root, args, row(addArg, save));

  const logs = element('details'); logs.className = 'instance-logs';
  const logRun = element('select'), logRefresh = button('读取运行日志'), logNext = button('读取下一页');
  const logStatus = status(), output = element('pre'); output.tabIndex = 0; output.setAttribute('aria-label', '运行日志正文');
  logs.append(element('summary', '运行日志'), row(field('运行代次', logRun), logRefresh, logNext), logStatus, output);
  body.append(selection, details, runningLimits, statusControls, result, error, row(check, discard, raw, rawTask), resources.root, form, logs);
  section.append(heading, body); root.append(section);

  let providers = new Map(), catalog = new Map(), selected = '', editing = '', active = false, connected = false, verified = false;
  let busy = false, logBusy = false, logEpoch = 0, view = 0, cursor = null, lastFrame = null, lastTask = null;
  let pending = null, timer = 0, images = [], imagesLoading = false, bootId, runSelection, standard = true;
  const online = () => active && root.isConnected && connected && verified && providers.has(provider.value);
  const info = () => catalog.get(selected);
  const supports = (action) => providers.get(provider.value)?.actions.some((item) => item.name === action);
  const asyncAction = (action) => providers.get(provider.value)?.actions.some((item) => item.name === action && item.asynchronous);
  const streamReady = () => providers.get(provider.value)?.streamingMethods?.includes(ATTACH);
  const actualMode = (instance) => instance?.run?.mode ?? instance?.mode;
  const actionFrame = (action, input, requestId = crypto.randomUUID()) => frame(INVOKE, { requestId, pluginId:provider.value, action, input });
  function formatError(reply) { return explain(reply) || '未取得有效回执'; }
  async function invoke(action, input, inspectable = false) {
    const request = actionFrame(action, input);
    if (inspectable) lastFrame = request;
    const reply = await call('send', request);
    if (reply.code !== 'OK') throw new Error(formatError(reply) + (reply.outcomeUnknown ? '；结果未知，请先刷新核对。' : ''));
    return reply.response?.output;
  }

  function render() {
    section.hidden = !providers.size;
    const enabled = online(), item = info(), state = item?.state, hasRun = Boolean(item?.run?.runId);
    const stopped = ['stopped', 'exited'].includes(state);
    refresh.disabled = !enabled || busy;
    provider.disabled = busy;
    picker.disabled = !enabled || busy || !catalog.size;
    create.disabled = !enabled || busy;
    save.disabled = !enabled || busy;
    start.disabled = !enabled || busy || Boolean(pending) || !stopped;
    stop.disabled = restart.disabled = !enabled || busy || Boolean(pending) || state !== 'running' || !hasRun;
    remove.disabled = !enabled || busy || Boolean(pending) || !stopped;
    refreshImages.disabled = !enabled || imagesLoading || !supports('image.list');
    terminal.hidden = !streamReady() || !hasRun || !['pty', 'docker'].includes(actualMode(item));
    terminal.disabled = !enabled || state !== 'running';
    const target = resourceTarget(providers.get(provider.value), item, enabled && standard, bootId);
    const nextSelection = JSON.stringify([provider.value, selected, item?.run?.runId]);
    if (nextSelection !== runSelection) {
      runSelection = nextSelection;
      onRunSelection();
    }
    resources.update(target, provider.value === 'process.docker', standard && Boolean(item) && ['native', 'docker'].includes(actualMode(item)));
    logs.hidden = !item || !supports('instance.logs');
    logRefresh.disabled = !enabled || !logRun.value || logBusy;
    logNext.disabled = logRefresh.disabled || cursor === null;
    raw.disabled = !lastFrame;
    rawTask.disabled = !lastTask;
    check.hidden = !pending;
    check.disabled = !connected || pending?.checking || pending?.submitting;
    discard.hidden = !pending?.manual;
    details.textContent = item ? [states[state] ?? state ?? '状态未知', item.instanceId, item.revision !== undefined && `配置 #${item.revision}`,
      hasRun && `运行 ${item.run.runId}`, item.run?.pid && `PID ${item.run.pid}`,
      item.run?.exitCode != null && `退出码 ${item.run.exitCode}`, item.run?.signal != null && `信号 ${item.run.signal}`,
      item.problem?.message || item.run?.error || item.error,
    ].filter(Boolean).join(' · ') : '';
    runningLimits.textContent = provider.value === 'process.docker' && state === 'running'
      ? dockerRunningLimitSummary(item.runningLimits) : '';
  }
  function configureMode() {
    const docker = mode.value === 'docker', pty = mode.value === 'pty';
    nativeFields.hidden = docker; dockerFields.hidden = !docker; recordField.hidden = docker || pty; layout.hidden = !pty;
    program.disabled = cwd.disabled = docker;
    image.disabled = !docker; cols.disabled = rows.disabled = !pty;
    configureLimits();
    for (const input of dockerFields.querySelectorAll('input')) input.disabled = !docker;
  }
  function configureLimits() {
    limits.configure(mode.value !== 'pty' && (supports('instance.resources.get') ||
      providers.get(provider.value)?.streamingMethods?.includes(WATCH) || Boolean(editing && info()?.config?.limits)));
  }
  function renderImages(preferred) {
    image.replaceChildren(new Option(images.length ? '请选择节点已有镜像' : '没有可选镜像', ''), ...images.map(({id, tags}) =>
      new Option(`${Array.isArray(tags) && tags.length ? tags.join('、') : '未加标签'} · ${id}`, id)));
    if (preferred && !images.some(({id}) => id === preferred)) image.append(new Option(`已保存，当前未在镜像列表中 · ${preferred}`, preferred));
    image.value = preferred || '';
  }
  async function loadImages() {
    if (!online() || !supports('image.list') || imagesLoading) return;
    const token = view; imagesLoading = true; render();
    try {
      const output = await invoke('image.list', {});
      if (token !== view) return;
      if (!Array.isArray(output?.images)) throw new Error('节点未返回有效镜像列表。');
      images = output.images.filter(({id}) => typeof id === 'string' && id);
      renderImages(image.value);
    } catch (problem) { if (token === view) error.textContent = problem.message; }
    finally { if (token === view) { imagesLoading = false; render(); } }
  }
  function setModes(preferred) {
    const docker = provider.value === 'process.docker';
    mode.replaceChildren(...(docker ? [['Docker', 'docker']] : [['普通原生进程', 'native'], ...(streamReady() ? [['原生 PTY', 'pty']] : [])]).map(([label, value]) => new Option(label, value)));
    if ([...mode.options].some(({value}) => value === preferred)) mode.value = preferred;
    configureMode();
  }
  function loadForm(item) {
    editing = item?.instanceId || '';
    title.textContent = editing ? '编辑实例配置' : '新建实例';
    const config = item?.config || {};
    setModes(config.mode);
    name.value = item?.name ?? ''; program.value = config.program ?? ''; cwd.value = config.cwd ?? '';
    limits.load(config.limits);
    renderImages(config.image); record.checked = config.recordLogs !== false;
    cols.value = config.cols ?? 80; rows.value = config.rows ?? 24;
    args.replaceChildren(); ports.replaceChildren(); mounts.replaceChildren();
    for (const value of config.args ?? []) addArgument(value);
    for (const value of config.ports ?? []) inputRow(ports, portFields, value);
    for (const value of config.mounts ?? []) inputRow(mounts, mountFields, value);
    configureMode();
  }
  function readForm() {
    const input = {name:name.value};
    if (editing) input.instanceId = editing;
    const config = { mode:mode.value, args:[...args.children].map((item) => item.read().value) };
    if (mode.value === 'docker') {
      config.image = image.value;
      config.ports = [...ports.children].map((item) => {
        const {hostPort, containerPort, hostIp} = item.read();
        return {hostPort, containerPort, ...(hostIp ? {hostIp} : {})};
      });
      config.mounts = [...mounts.children].map((item) => item.read());
    } else {
      config.program = program.value;
      if (cwd.value) config.cwd = cwd.value;
      if (mode.value === 'pty') Object.assign(config, {cols:cols.valueAsNumber, rows:rows.valueAsNumber});
      else config.recordLogs = record.checked;
    }
    const requestedLimits = limits.read();
    if (requestedLimits) config.limits = requestedLimits;
    return { ...input, config };
  }
  function updatePicker() {
    picker.replaceChildren(new Option('请选择实例', ''), ...[...catalog.values()].map((item) =>
      new Option(`${item.name || item.instanceId} · ${states[item.state] || item.state || '状态未知'}`, item.instanceId)));
    picker.value = selected;
  }
  function choose(id, edit = true) {
    selected = id; ++logEpoch; logBusy = false; cursor = null;
    updatePicker();
    if (edit) loadForm(info());
    logRun.replaceChildren(); logStatus.textContent = ''; output.textContent = '';
    if (logs.open && info()) void loadLogRuns();
    render();
  }
  async function refreshList() {
    if (!online() || busy) return;
    const token = view; busy = true; render();
    try {
      const output = await invoke('instance.list', {});
      if (token !== view) return;
      if (!Array.isArray(output?.instances)) throw new Error('节点未返回有效实例列表。');
      catalog = new Map(output.instances.filter((item) => typeof item?.instanceId === 'string').map((item) => [item.instanceId, item]));
      if (selected && !catalog.has(selected)) choose('');
      else updatePicker();
      if (logs.open && info()) void loadLogRuns();
    } catch (problem) { if (token === view) error.textContent = problem.message; }
    finally { if (token === view) { busy = false; render(); } }
  }
  async function editInstance(action, input) {
    if (!online() || busy) return;
    const token = view; busy = true; error.textContent = ''; render();
    let refreshRunningLimits = false;
    try {
      const output = await invoke(action, input, true);
      if (token !== view) return;
      if (action === 'instance.delete') { catalog.delete(input.instanceId); choose(''); }
      else {
        if (!output?.instanceId || (input.instanceId && input.instanceId !== output.instanceId)) throw new Error('配置回执与所选实例不匹配；请刷新核对。');
        catalog.set(output.instanceId, output); choose(output.instanceId);
      }
      refreshRunningLimits = action === 'instance.save' && provider.value === 'process.docker' && output.state === 'running';
      result.textContent = action === 'instance.delete' ? '实例已删除' : refreshRunningLimits
        ? '实例配置已保存，当前容器不变。需要应用更改时，请重启实例。' : '实例配置已保存';
    } catch (problem) { if (token === view) error.textContent = problem.message || '未取得写操作回执，请刷新核对。'; }
    finally {
      if (token === view) {
        busy = false; render();
        if (refreshRunningLimits) void refreshList();
      }
    }
  }
  function schedule() {
    if (!active || !root.isConnected || !connected || !pending || pending.manual || pending.checking || pending.submitting || timer) return;
    timer = setTimeout(() => { timer = 0; void poll(); }, 800);
  }
  async function poll() {
    const record = pending;
    if (!active || !connected || !record || record.checking || record.submitting) return;
    record.checking = true; record.manual = false;
    const lookup = record.taskId ? {taskId:record.taskId} : {submissionKey:{pluginId:record.pluginId, action:record.action, requestId:record.requestId}};
    const request = frame(GET_TASK, lookup); lastTask = request; render();
    try {
      const reply = await call('send', request);
      if (pending !== record) return;
      if (reply.code !== 'OK') throw new Error(formatError(reply));
      const task = reply.response;
      if (!task?.taskId || task.requestId !== record.requestId || task.pluginId !== record.pluginId || task.action !== record.action || (record.taskId && task.taskId !== record.taskId)) {
        throw new Error('任务回执不匹配，未采用该结果。');
      }
      record.taskId = task.taskId;
      const state = task.state?.replace(/^TASK_STATE_/, '');
      result.textContent = `任务 ${taskStates[state] ?? '状态未知'} · ${task.taskId}`;
      if (state === 'QUEUED' || state === 'RUNNING') return;
      if (['SUCCEEDED', 'FAILED', 'CANCELLED'].includes(state)) {
        pending = null;
        error.textContent = task.error || '';
      } else {
        const knownProvider = providers.get(record.pluginId);
        if (state === 'OUTCOME_UNKNOWN' && knownProvider?.actions.some(({name}) => name === 'instance.operation')) {
          const lookup = frame(INVOKE, {pluginId:record.pluginId, requestId:crypto.randomUUID(), action:'instance.operation', input:{taskId:task.taskId}});
          const actual = await call('send', lookup);
          if (pending !== record) return;
          if (actual.code === 'OK' && actual.response?.output?.instanceId === record.instanceId) {
            pending = null; lastTask = lookup;
            result.textContent = `已核实原操作结果 · ${task.taskId}`;
            error.textContent = '';
            if (record.pluginId === provider.value) void refreshList();
            return;
          }
        }
        record.manual = true;
        error.textContent = `${task.error || '任务没有确定结果'}；请先核对实际实例状态，客户端没有重发。`;
      }
      if (record.pluginId === provider.value) void refreshList();
    } catch (problem) {
      if (pending === record) {
        record.manual = true;
        error.textContent = `${problem.message} · ${record.requestId}；未重新提交。`;
      }
    } finally { record.checking = false; render(); schedule(); }
  }
  async function transition(action) {
    if (!online() || busy || pending || (!lifecycle.has(action) && action !== 'instance.delete')) return;
    const item = info();
    const changesRun = action === 'instance.stop' || action === 'instance.restart';
    if (!item || (changesRun ? item.state !== 'running' || !item.run?.runId : !['exited','stopped'].includes(item.state))) return;
    if (changesRun && !window.confirm(`${action === 'instance.stop' ? '停止' : '重启'}此运行？\n${item.name}\n${item.run.runId}`)) return;
    const input = {instanceId:item.instanceId};
    if (changesRun) {
      input.runId = item.run.runId;
      resources.stop('已撤订阅原运行；不会自动跟随新运行。');
      onRunSelection();
    }
    const record = {requestId:crypto.randomUUID(), pluginId:provider.value, instanceId:item.instanceId, action, submitting:true};
    const request = actionFrame(action, input, record.requestId);
    pending = record; lastFrame = request; lastTask = null;
    result.textContent = `等待受理 · ${record.requestId}`; error.textContent = ''; render();
    try {
      const reply = await call('send', request);
      if (reply.code === 'OK') {
        record.taskId = reply.response?.task?.taskId || reply.response?.output?.taskId;
        result.textContent = record.taskId ? `已受理，等待实际结果 · ${record.taskId}` : `受理待核对 · ${record.requestId}`;
      } else if (!reply.outcomeUnknown && (reply.phase === 'not_sent' || ['INVALID_ARGUMENT','ALREADY_EXISTS','UNAUTHENTICATED','PERMISSION_DENIED','UNIMPLEMENTED'].includes(reply.code))) {
        pending = null; result.textContent = '节点未接受操作'; error.textContent = formatError(reply);
      } else { result.textContent = `结果待核对 · ${record.requestId}`; error.textContent = formatError(reply); }
    } catch { result.textContent = `连接中断，结果待核对 · ${record.requestId}`; }
    finally { record.submitting = false; render(); schedule(); }
  }

  async function loadLogRuns() {
    const instanceId = selected, token = logEpoch;
    if (!online() || !instanceId || !supports('instance.logs') || logBusy) return;
    logBusy = true; render();
    try {
      const response = await invoke('instance.logs', {instanceId});
      if (token !== logEpoch) return;
      if (!Array.isArray(response?.runs)) throw new Error('节点未返回有效运行日志列表。');
      const current = logRun.value;
      logRun.replaceChildren(...response.runs.filter((run) => run.mode === 'native').map((run) => new Option(
        [run.runId, states[run.state], run.recordLogs === false ? '未记录' : ''].filter(Boolean).join(' · '), run.runId)));
      if ([...logRun.options].some(({value}) => value === current)) logRun.value = current;
      if (logRun.value !== current) { cursor = null; output.textContent = ''; }
      if (!logRun.value) logStatus.textContent = '没有可查询的普通进程运行日志。';
    } catch (problem) { if (token === logEpoch) logStatus.textContent = problem.message; }
    finally { if (token === logEpoch) { logBusy = false; render(); } }
  }
  async function readLogs(next) {
    const input = {instanceId:selected, runId:logRun.value};
    if (!online() || !input.runId || logBusy) return;
    if (next && cursor !== null) input.afterSeq = cursor;
    const token = logEpoch; logBusy = true; render();
    try {
      const page = await invoke('instance.logs', input);
      if (token !== logEpoch || input.runId !== logRun.value) return;
      if (!Array.isArray(page?.chunks)) throw new Error('节点未返回有效运行日志。');
      const dates = new Intl.DateTimeFormat(undefined, {dateStyle:'short', timeStyle:'medium'});
      const decoders = {stdout:new TextDecoder(), stderr:new TextDecoder()};
      const lines = page.chunks.map((chunk) => {
        const bytes = Uint8Array.from(atob(chunk.dataBase64), (ch) => ch.charCodeAt(0));
        const time = new Date(chunk.capturedAtMs);
        const stamp = Number.isFinite(time.valueOf()) ? dates.format(time) : '';
        const decoder = Object.hasOwn(decoders, chunk.stream) ? decoders[chunk.stream] : new TextDecoder();
        const text = decoder.decode(bytes, {stream:true});
        return `${stamp} [${chunk.stream}] ${text}`;
      });
      for (const decoder of Object.values(decoders)) decoder.decode();
      output.textContent = lines.join('\n');
      cursor = page.hasMore && typeof page.nextAfterSequence === 'string' && /^\d+$/.test(page.nextAfterSequence) &&
        page.nextAfterSequence !== input.afterSeq ? page.nextAfterSequence : null;
      logStatus.textContent = [page.enabled === false && '此运行未开启记录', page.gap && '留存有缺口', page.unavailable && '留存不可用',
        page.firstAvailableSequence && `首条 #${page.firstAvailableSequence}`, page.lastAvailableSequence && `末条 #${page.lastAvailableSequence}`,
        Number(page.droppedChunks) > 0 && `丢失 ${page.droppedChunks} 个输出块`,
      ].filter(Boolean).join(' · ') || '本次查询无可读记录。';
    } catch (problem) { if (token === logEpoch) logStatus.textContent = problem.message; }
    finally { if (token === logEpoch) { logBusy = false; render(); } }
  }
  function changeProvider() {
    ++view; busy = false; imagesLoading = false; images = []; catalog.clear(); choose(''); error.textContent = '';
    void refreshList();
    void loadImages();
  }
  provider.addEventListener('change', changeProvider);
  picker.addEventListener('change', () => choose(picker.value));
  create.addEventListener('click', () => { choose(''); name.focus(); });
  mode.addEventListener('change', configureMode);
  refreshImages.addEventListener('click', () => void loadImages());
  refresh.addEventListener('click', () => { error.textContent = ''; void refreshList(); });
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    if (!form.reportValidity()) return;
    try { void editInstance('instance.save', readForm()); }
    catch (problem) { error.textContent = problem.message; }
  });
  start.addEventListener('click', () => void transition('instance.start'));
  stop.addEventListener('click', () => void transition('instance.stop'));
  restart.addEventListener('click', () => void transition('instance.restart'));
  remove.addEventListener('click', () => {
    if (!info() || !window.confirm(`删除已停止的实例 ${info().name}？`)) return;
    if (asyncAction('instance.delete')) void transition('instance.delete');
    else void editInstance('instance.delete', {instanceId:selected});
  });
  terminal.addEventListener('click', () => {
    const item = info();
    if (!online() || !item?.run?.runId || item.state !== 'running') return;
    openTerminal({program:item.name, state:item.state, cols:item.run.cols, rows:item.run.rows,
      run:{instanceId:`${provider.value}:${item.instanceId}`, runId:item.run.runId}});
  });
  check.addEventListener('click', () => void poll());
  discard.addEventListener('click', () => { if (pending?.manual && window.confirm('清除本页查询提示？这不会取消或重试原任务。')) { pending = null; render(); } });
  raw.addEventListener('click', () => lastFrame && inspect(lastFrame));
  rawTask.addEventListener('click', () => lastTask && inspect(lastTask));
  logs.addEventListener('toggle', () => { if (logs.open) void loadLogRuns(); });
  logRun.addEventListener('change', () => { cursor = null; output.textContent = ''; logStatus.textContent = ''; render(); });
  logRefresh.addEventListener('click', () => void readLogs(false));
  logNext.addEventListener('click', () => void readLogs(true));
  function deactivate() {
    active = false; clearTimeout(timer); timer = 0; ++view; ++logEpoch; busy = logBusy = imagesLoading = false;
    resources.update(null, false, false);
  }
  function update(snapshot) {
    const wasOnline = online(), prior = provider.value, hadStream = streamReady();
    const nextBoot = snapshot?.node?.bootId;
    const bootChanged = Boolean(bootId && nextBoot && bootId !== nextBoot);
    active = true; connected = Boolean(snapshot?.connected); bootId = nextBoot;
    verified = Array.isArray(snapshot?.capabilities?.plugins);
    if (verified) {
      providers = new Map(snapshot.capabilities.plugins.filter((plugin) => Object.hasOwn(labels, plugin.pluginId) &&
        plugin.actions?.some(({name}) => name === 'instance.list')).map((plugin) => [plugin.pluginId, plugin]));
      const ids = [...providers.keys()];
      if (JSON.stringify(ids) !== JSON.stringify([...provider.options].map(({value}) => value))) {
        provider.replaceChildren(...ids.map((id) => new Option(labels[id], id)));
        if (providers.has(prior)) provider.value = prior;
      }
    }
    if (prior !== provider.value) changeProvider();
    else {
      if (hadStream !== streamReady()) setModes(mode.value);
      if (online() && (!wasOnline || bootChanged)) { void refreshList(); void loadImages(); }
    }
    configureLimits(); render(); schedule();
  }
  return {
    update, deactivate, stopResources:resources.stop,
    showMode(mode) { standard = mode === 'standard'; render(); },
  };
}
