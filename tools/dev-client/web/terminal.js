import { element } from './schema.js';

const PLUGIN = 'terminal.pty';
const ATTACH = '/gsm.agent.v1.TerminalService/Attach';
const INVOKE = '/gsm.agent.v1.PluginService/Invoke';
const GET_TASK = '/gsm.agent.v1.TaskService/GetTask';
const PROTOCOL = 'gsm-terminal-v1';
const MAX_COLS = 500;
const MAX_ROWS = 300;
const MAX_INPUT = 16 * 1024;
const FRAME_LIMIT = 64 * 1024;
const retryableStatus = new Set([1, 4, 8, 14, 'CANCELLED', 'DEADLINE_EXCEEDED', 'RESOURCE_EXHAUSTED', 'UNAVAILABLE']);
const QUEUE_LIMIT = 1024 * 1024;
const QUEUE_COUNT = 256;
const HISTORY_LIMIT = 30;
const PREVIEW_LIMIT = 12 * 1024;
const MAX_U64 = (1n << 64n) - 1n;
const textEncoder = new TextEncoder();
const states = { running:'运行中', stopping:'正在停止', stopped:'已停止', exited:'已退出' };
const taskStates = {
  TASK_STATE_QUEUED:'排队中', TASK_STATE_RUNNING:'执行中', TASK_STATE_SUCCEEDED:'成功',
  TASK_STATE_FAILED:'失败', TASK_STATE_OUTCOME_UNKNOWN:'结果未知', TASK_STATE_CANCELLED:'已取消',
};

function object(value) { return Boolean(value && typeof value === 'object' && !Array.isArray(value)); }
function runKey(run) {
  return object(run) && typeof run.instanceId === 'string' && run.instanceId
    && typeof run.runId === 'string' && run.runId ? JSON.stringify([run.instanceId, run.runId]) : '';
}
function u64(value) {
  if (typeof value !== 'string' || !/^\d{1,20}$/.test(value) || BigInt(value) > MAX_U64) {
    throw new Error('64 位无符号字段须使用十进制字符串。');
  }
  return BigInt(value);
}
function bytesFrom64(value) {
  if (typeof value !== 'string') throw new Error('字节字段须为 Base64 字符串。');
  const raw = atob(value.replace(/-/g, '+').replace(/_/g, '/'));
  return Uint8Array.from(raw, (ch) => ch.charCodeAt(0));
}
function bytesTo64(bytes) {
  let raw = '';
  for (const byte of bytes) raw += String.fromCharCode(byte);
  return btoa(raw);
}
function button(label, className) {
  const node = element('button', label);
  node.type = 'button';
  if (className) node.className = className;
  return node;
}
function field(label, control) {
  const node = element('label', label);
  node.append(control);
  return node;
}
function numberInput(value, max) {
  return Object.assign(element('input'), { type:'number', required:true, min:'1', max:String(max), step:'1', value:String(value) });
}
function row(...children) {
  const node = element('div');
  node.className = 'pty-actions';
  node.append(...children);
  return node;
}
function status(className, live = true) {
  const node = element('p');
  node.className = className;
  if (live) node.setAttribute('role', 'status');
  return node;
}

function buildPanel(root) {
  const section = element('section');
  section.className = 'pty-panel';
  section.hidden = true;
  section.setAttribute('aria-label', '终端');
  const heading = element('header');
  heading.className = 'pane-heading';
  const standard = button('标准模式');
  const advanced = button('高级模式');
  const modes = element('div');
  modes.className = 'switch';
  modes.setAttribute('role', 'group');
  modes.setAttribute('aria-label', '终端模式');
  modes.append(standard, advanced);
  heading.append(element('h2', '终端'), modes);

  const body = element('div');
  body.className = 'pty-body';
  const form = element('form');
  form.className = 'pty-create';
  const program = Object.assign(element('input'), { required:true, autocomplete:'off', spellcheck:false });
  const cwd = Object.assign(element('input'), { autocomplete:'off', spellcheck:false });
  const cols = numberInput(80, MAX_COLS);
  const rows = numberInput(24, MAX_ROWS);
  const args = element('div');
  args.className = 'pty-args';
  args.setAttribute('role', 'group');
  args.setAttribute('aria-label', '独立参数');
  const addArg = button('添加参数');
  const create = button('创建会话', 'primary');
  create.type = 'submit';
  const setup = element('div');
  setup.className = 'pty-setup';
  setup.append(field('程序', program), field('工作目录（可选）', cwd), field('初始列', cols), field('初始行', rows));
  form.append(setup, args, row(addArg, create));

  const picker = element('select');
  const refresh = button('刷新列表');
  const attach = button('打开 / 恢复', 'primary');
  const leave = button('离开终端');
  const stop = button('停止此会话', 'pty-stop');
  const fit = button('调整到视口');
  const check = button('查询原任务');
  const controls = row(field('会话', picker), refresh, attach, leave, fit, stop);
  controls.classList.add('pty-controls');
  const task = status('minor');
  const connection = status('pty-connection');
  const facts = status('pty-facts', false);
  const issue = status('problem');
  const streamIssue = status('problem');
  const receipt = status('minor');
  const screen = element('div');
  screen.className = 'pty-screen';
  const viewport = element('div');
  viewport.className = 'pty-viewport';
  screen.append(viewport);

  const raw = element('form');
  raw.className = 'pty-raw';
  const frame = Object.assign(element('textarea'), { rows:5, spellcheck:false, autocomplete:'off', maxLength:FRAME_LIMIT });
  const prepare = button('载入 Open 帧');
  const send = button('发送帧', 'primary');
  send.type = 'submit';
  const history = element('pre');
  history.className = 'pty-history';
  history.tabIndex = 0;
  history.setAttribute('aria-label', '最近收到的真实帧');
  raw.append(element('p', ATTACH), field('请求帧 · Protobuf JSON', frame), row(prepare, send), history);
  body.append(form, controls, row(check, task), issue, connection, facts, streamIssue, receipt, screen, raw);
  section.append(heading, body);
  root.append(section);
  return { section, standard, advanced, form, program, cwd, cols, rows, args, addArg, create,
    picker, refresh, attach, leave, stop, fit, check, task, connection, facts, issue, streamIssue, receipt,
    screen, viewport, raw, frame, prepare, send, history };
}

export function attachTerminal(root, { targetId, call, explain }) {
  const ui = buildPanel(root);
  const runs = new Map();
  const history = [];
  let providers = new Set(), verified = false, connected = false, active = false, advanced = false;
  let selected = '', listBusy = false, pending = null, pollTimer = 0;
  let term, fitAddon, observer, viewportSize, fitTimer = 0, display = null;
  let session = null, wantStream = false, retryTimer = 0, retryDelay = 400, openTimer = 0;
  let seekToken = 0;
  let queued = [], queueSize = 0, draining = false;
  const provider = (run) => typeof run?.instanceId === 'string' ? run.instanceId.split(':', 1)[0] : '';
  const available = (run) => providers.has(provider(run));
  const standalone = () => providers.has(PLUGIN);
  const ready = () => active && root.isConnected && connected && providers.size > 0 && verified;
  const selectedRun = () => runs.get(selected)?.run;
  const args = () => Array.from(ui.args.querySelectorAll('input'));
  const showIssue = (text) => { ui.issue.textContent = text || ''; };
  const showStreamIssue = (text) => { ui.streamIssue.textContent = text || ''; };
  const explainReply = (reply) => explain?.(reply) || reply?.reason || reply?.code || '未取得有效回执';

  function render() {
    ui.section.hidden = !providers.size;
    ui.standard.setAttribute('aria-pressed', String(!advanced));
    ui.advanced.setAttribute('aria-pressed', String(advanced));
    ui.form.hidden = advanced || !standalone();
    ui.raw.hidden = !advanced;
    const online = ready();
    const open = session?.state === 'attached';
    const canInteract = open && !display?.ended;
    ui.refresh.hidden = !standalone();
    ui.refresh.disabled = !online || listBusy;
    ui.create.disabled = !online || Boolean(pending);
    ui.picker.disabled = Boolean(session) || wantStream;
    ui.attach.disabled = !online || !available(selectedRun()) || Boolean(session) || wantStream;
    ui.leave.disabled = !session && !wantStream;
    ui.stop.hidden = !standalone() || provider(selectedRun()) !== PLUGIN;
    ui.stop.disabled = !online || !selected || Boolean(pending) || ['exited','stopped'].includes(runs.get(selected)?.state);
    ui.fit.disabled = !online || !canInteract || !term;
    ui.check.hidden = !pending;
    ui.check.disabled = !online || Boolean(pending?.checking) || Boolean(pending?.submitting);
    ui.send.disabled = !online;
    ui.prepare.disabled = !selected;
    ui.screen.hidden = !display;
    if (term) term.options.disableStdin = !online || !canInteract || advanced;
    ui.connection.textContent = !connected ? '节点未连接' : open ? display?.ended ? '终端已退出' : '终端已附着' :
      session ? '正在附着原运行' : wantStream ? '等待恢复原运行' : '未订阅终端';
    ui.facts.textContent = display ? [display.run.instanceId, display.run.runId,
      display.cols ? `${display.cols} 列 × ${display.rows} 行` : '实际尺寸未知',
      display.last === null ? '' : `已消费 #${display.last}`,
      display.ended ? display.exitCode == null ? '已退出，未返回退出码' : `退出码 ${display.exitCode}` : '',
    ].filter(Boolean).join(' · ') : '';
  }

  function updatePicker() {
    const options = [...runs].map(([key, info]) => new Option(
      `${info.program || info.run.instanceId} · ${states[info.state] || info.state || '状态未知'} · ${info.run.runId}`, key));
    ui.picker.replaceChildren(new Option('请选择会话', ''), ...options);
    ui.picker.value = selected;
    render();
  }

  function rememberRun(info, choose = false) {
    const key = runKey(info?.run);
    if (!key) return false;
    runs.set(key, info);
    if (choose && !session && !wantStream) selected = key;
    updatePicker();
    return true;
  }

  function rpc(method, message) {
    return call('send', { method, message:JSON.stringify(message), metadata:'{}', deadlineMs:10000 });
  }
  function invoke(action, input, requestId = crypto.randomUUID()) {
    return rpc(INVOKE, { requestId, pluginId:PLUGIN, action, input });
  }
  async function readAction(action, input) {
    if (!ready()) throw new Error('节点当前不可用。');
    let reply;
    try { reply = await invoke(action, input); }
    catch { throw new Error('本地连接中断，未取得回执。'); }
    if (reply.code !== 'OK') throw new Error(explainReply(reply));
    return reply.response?.output;
  }

  async function refreshList(report = true) {
    if (!ready() || !standalone() || listBusy) return;
    listBusy = true;
    render();
    try {
      const output = await readAction('list', {});
      if (!Array.isArray(output?.runs)) throw new Error('节点未返回有效会话列表。');
      const prior = runs.get(selected);
      for (const [key, item] of runs) if (provider(item.run) === PLUGIN) runs.delete(key);
      for (const info of output.runs) {
        const key = runKey(info?.run);
        if (key) runs.set(key, info);
      }
      if (prior && !runs.has(selected)) runs.set(selected, { ...prior, state:'未在当前列表中' });
      updatePicker();
      if (report) showIssue('');
    } catch (error) { if (report) showIssue(error.message); }
    finally { listBusy = false; render(); }
  }

  function scheduleTask(ms = 850) {
    if (pollTimer || !ready() || !pending || pending.submitting || pending.checking || pending.manual) return;
    pollTimer = setTimeout(() => { pollTimer = 0; void pollTask(); }, ms);
  }
  function finishTask(record, text) {
    if (pending !== record) return;
    pending = null;
    ui.task.textContent = text;
    render();
  }
  async function findCreatedRun(record) {
    try {
      const output = await readAction('list', {});
      const match = output?.runs?.find((info) => info.operationKey === record.requestId && runKey(info.run));
      if (!match || !ready()) return null;
      const actual = (await readAction('get', { run:match.run }))?.run;
      return actual?.operationKey === record.requestId && runKey(actual.run) === runKey(match.run) ? actual : null;
    } catch { return null; }
  }
  async function pollTask() {
    const record = pending;
    if (!ready() || !record || record.submitting || record.checking) return;
    if (pollTimer) clearTimeout(pollTimer);
    pollTimer = 0;
    record.checking = true;
    record.manual = false;
    render();
    try {
      const lookup = record.id ? { taskId:record.id } : {
        submissionKey:{ pluginId:PLUGIN, action:record.action, requestId:record.requestId },
      };
      const reply = await rpc(GET_TASK, lookup);
      if (reply.code !== 'OK') {
        record.manual = true;
        const recovered = !record.id && record.action === 'create' && await findCreatedRun(record);
        if (recovered) {
          rememberRun(recovered, true);
          finishTask(record, '通过原操作键核实了已有会话。');
        } else {
          ui.task.textContent = `未能核实原任务（${record.requestId}）；未重新提交。`;
          showIssue(explainReply(reply));
        }
        return;
      }
      const task = reply.response;
      if (!task?.taskId || task.requestId !== record.requestId || task.pluginId !== PLUGIN
        || task.action !== record.action || (record.id && task.taskId !== record.id)) {
        throw new Error('持久任务回执不匹配；未接受该回执，也未重新提交。');
      }
      record.id = task.taskId;
      const label = record.action === 'create' ? '创建' : '停止';
      const base = `${label}任务 · ${taskStates[task.state] || task.state || '状态未知'} · ${task.taskId}`;
      ui.task.textContent = base;
      if (task.state === 'TASK_STATE_QUEUED' || task.state === 'TASK_STATE_RUNNING') return;
      if (task.state === 'TASK_STATE_SUCCEEDED') {
        if (record.action === 'create') {
          const info = task.output?.run;
          if (info?.operationKey !== record.requestId || !rememberRun(info, true)) {
            throw new Error('创建任务未返回匹配原操作键的运行标识。');
          }
          finishTask(record, `${base}${task.output.replayed ? ' · 找回原会话' : ''}`);
        } else {
          if (runKey(task.output?.run) !== runKey(record.run) || typeof task.output?.stopped !== 'boolean') {
            throw new Error('停止任务回执与原运行不匹配。');
          }
          finishTask(record, `${base} · ${task.output.stopped ? 'Runner 确认停止' : '没有新停止的进程'}`);
        }
        showIssue('');
        void refreshList(false);
      } else if (task.state === 'TASK_STATE_FAILED' || task.state === 'TASK_STATE_CANCELLED') {
        finishTask(record, base);
        showIssue(task.error || '节点未返回进一步的任务说明。');
      } else {
        record.manual = true;
        const recovered = record.action === 'create' && await findCreatedRun(record);
        if (recovered) {
          rememberRun(recovered, true);
          finishTask(record, '通过原操作键核实了已有会话。');
          showIssue('');
        } else showIssue(`${task.error || '任务没有确定结果'}；请查询原任务，客户端不会重新提交。`);
      }
    } catch (error) {
      record.manual = true;
      showIssue(error.message || '未能查询原任务；未重新提交。');
    } finally {
      record.checking = false;
      render();
      scheduleTask();
    }
  }

  async function mutate(action, input) {
    if (!ready() || !standalone() || pending || (action === 'stop' && provider(input.run) !== PLUGIN)) return;
    const requestId = crypto.randomUUID();
    const record = { requestId, action, run:input.run, submitting:true };
    if (action === 'create') input.operationKey = requestId;
    pending = record;
    ui.task.textContent = `等待任务回执 · ${requestId}`;
    showIssue('');
    render();
    try {
      const reply = await invoke(action, input, requestId);
      if (reply.code === 'OK') {
        record.id = reply.response?.task?.taskId || reply.response?.output?.taskId;
      } else if (!reply.outcomeUnknown && (reply.phase === 'not_sent' || ['INVALID_ARGUMENT','ALREADY_EXISTS','UNAUTHENTICATED','PERMISSION_DENIED','UNIMPLEMENTED'].includes(reply.code))) {
        finishTask(record, '节点未接受本次操作。');
        showIssue(explainReply(reply));
      } else {
        ui.task.textContent = `没有确定回执，查询原操作 · ${requestId}`;
        showIssue(explainReply(reply));
      }
    } catch {
      ui.task.textContent = `本地连接中断，查询原操作 · ${requestId}`;
    } finally {
      record.submitting = false;
      scheduleTask(0);
      render();
    }
  }

  function recordFrame(frame) {
    const text = JSON.stringify(frame);
    history.unshift(text.length > PREVIEW_LIMIT ? `${text.slice(0, PREVIEW_LIMIT)} …（预览已截断）` : text);
    if (history.length > HISTORY_LIMIT) history.pop();
    if (advanced) ui.history.textContent = history.join('\n\n');
  }

  function ensureTerminal() {
    if (term) return;
    const Terminal = globalThis.Terminal;
    const FitAddon = globalThis.FitAddon?.FitAddon;
    if (typeof Terminal !== 'function' || typeof FitAddon !== 'function') throw new Error('缺少离线终端资源；请检查调试客户端发行包。');
    term = new Terminal({ cols:80, rows:24, scrollback:2000, disableStdin:true, allowProposedApi:true,
      windowOptions:{}, fontSize:14, fontFamily:"Consolas, 'Liberation Mono', 'Microsoft YaHei Mono', monospace",
      theme:{ background:'#14201b', foreground:'#ecf3ef', cursor:'#b7e7d3', selectionBackground:'#426c59' } });
    try {
      // 不允许远端终端控制序列触发链接、网页标题或剪贴板动作。
      for (const id of [0, 1, 2, 8, 52]) term.parser.registerOscHandler(id, () => true);
      fitAddon = new FitAddon();
      term.loadAddon(fitAddon);
      ui.screen.hidden = false;
      term.open(ui.viewport);
      term.onData((data) => sendBytes(textEncoder.encode(data)));
      term.onBinary((data) => sendBytes(Uint8Array.from(data, (ch) => ch.charCodeAt(0))));
    } catch (error) {
      term.dispose();
      term = null;
      throw error;
    }
  }
  function observeViewport() {
    if (!observer && term && active && typeof ResizeObserver === 'function') {
      viewportSize = undefined;
      observer = new ResizeObserver(([entry]) => {
        const { width, height } = entry.contentRect;
        if (!width || !height) return;
        const size = `${width}x${height}`;
        if (viewportSize && viewportSize !== size && ready() && session?.state === 'attached') scheduleFit();
        viewportSize = size;
      });
      observer.observe(ui.viewport);
    }
  }
  function scheduleFit() {
    clearTimeout(fitTimer);
    fitTimer = setTimeout(() => { fitTimer = 0; requestFit(); }, 180);
  }
  function applySize(view, cols, rows) {
    if (!Number.isInteger(cols) || !Number.isInteger(rows) || cols < 1 || cols > MAX_COLS || rows < 1 || rows > MAX_ROWS) return;
    view.cols = cols;
    view.rows = rows;
    if (term.cols !== cols || term.rows !== rows) term.resize(cols, rows);
  }
  function requestFit(explicit = false) {
    if (!ready() || !term || session?.state !== 'attached' || display?.ended || (advanced && !explicit)) return;
    const proposed = fitAddon.proposeDimensions();
    if (!proposed || !Number.isFinite(proposed.cols) || !Number.isFinite(proposed.rows)) return;
    const cols = Math.min(MAX_COLS, Math.max(1, proposed.cols));
    const rows = Math.min(MAX_ROWS, Math.max(1, proposed.rows));
    const key = `${cols}x${rows}`;
    if (!explicit && (session.fitKey === key || (cols === display.cols && rows === display.rows))) return;
    if (sendData('resize', { id:nextId(session), cols, rows })) session.fitKey = key;
  }

  function clearTimers() {
    clearTimeout(retryTimer); retryTimer = 0;
    clearTimeout(openTimer); openTimer = 0;
    clearTimeout(fitTimer); fitTimer = 0;
  }
  function retire(current) {
    if (session !== current || !current) return;
    session = null;
    clearTimers();
    current.ws.onopen = current.ws.onmessage = current.ws.onclose = current.ws.onerror = null;
    current.ws.close();
    render();
  }
  function scheduleReconnect() {
    if (session || retryTimer || !ready() || !wantStream || !available(display?.run) || display.ended || draining || queued.length) return;
    retryTimer = setTimeout(() => {
      retryTimer = 0;
      if (ready() && wantStream && !display.ended) startSocket({ open:makeOpen(display.run, display.last) });
    }, retryDelay);
    retryDelay = Math.min(5000, retryDelay * 2);
  }
  function stopStream() {
    ++seekToken;
    wantStream = false;
    clearTimers();
    retire(session);
    render();
  }
  function errorStream(current, text, retry = false) {
    if (session !== current) return;
    if (!retry) wantStream = false;
    showStreamIssue(text);
    retire(current);
    if (retry) scheduleReconnect();
  }
  function makeOpen(run, last) {
    return last === null ? { run } : { run, afterSeq:String(last) };
  }
  function selectDisplay(open) {
    if (draining || queued.length) throw new Error('正在消费原连接的数据，请稍后再打开。');
    const last = open.afterSeq === undefined || open.afterSeq === null ? null : u64(open.afterSeq);
    const same = runKey(display?.run) === runKey(open.run) && display.last === last;
    if (same) return;
    display = { run:open.run, last, ended:false };
    term.reset();
    const info = runs.get(runKey(open.run));
    if (info) applySize(display, info.cols, info.rows);
    ui.receipt.textContent = '';
  }
  function startSocket(frame) {
    if (!ready() || !available(frame.open?.run) || session) return false;
    let ws;
    try {
      ensureTerminal();
      selectDisplay(frame.open);
      const url = new URL(`/api/nodes/${encodeURIComponent(targetId)}/terminal`, window.location.href);
      url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
      ws = new WebSocket(url, PROTOCOL);
    } catch (error) {
      wantStream = false;
      showStreamIssue(error.message);
      render();
      return false;
    }
    const current = { ws, view:display, state:'connecting', lastSentId:0n, ids:new Map() };
    session = current;
    wantStream = true;
    ui.receipt.textContent = '';
    observeViewport();
    openTimer = setTimeout(() => errorStream(current, '等待附着回执超时；将尝试恢复原运行。', true), 12000);
    ws.onopen = () => {
      if (session !== current || !ready()) return;
      if (ws.protocol !== PROTOCOL) { errorStream(current, '本地桥接未确认终端子协议。'); return; }
      try { ws.send(JSON.stringify(frame)); current.state = 'opening'; }
      catch { errorStream(current, '未取得 Open 回执；将尝试恢复原运行。', true); }
    };
    ws.onmessage = (event) => enqueue(current, event.data);
    ws.onclose = () => {
      if (session !== current) return;
      if (!display.ended) showStreamIssue('终端连接已断开；未确认的输入与调整不会重发。');
      retire(current);
      scheduleReconnect();
    };
    render();
    return true;
  }

  function enqueue(current, text) {
    if (session !== current) return;
    if (typeof text !== 'string' || text.length > FRAME_LIMIT) {
      errorStream(current, '收到非文本或超长终端帧。');
      return;
    }
    if (queueSize + text.length * 2 > QUEUE_LIMIT || queued.length >= QUEUE_COUNT) {
      errorStream(current, '本页消费过慢，将从最后已消费的位置恢复；未确认输入不会重发。', true);
      return;
    }
    queued.push({ current, text });
    queueSize += text.length * 2;
    void drain();
  }
  async function drain() {
    if (draining) return;
    draining = true;
    try {
      while (queued.length) {
        const { current, text } = queued.shift();
        queueSize -= text.length * 2;
        if (display !== current.view) continue;
        try { await consume(current, text); }
        catch (error) {
          queued = queued.filter((item) => item.current !== current);
          queueSize = queued.reduce((sum, item) => sum + item.text.length * 2, 0);
          if (current === session) errorStream(current, error.message);
          else if (!session) { wantStream = false; showStreamIssue(error.message); }
        }
      }
    } finally {
      draining = false;
      render();
      scheduleReconnect();
    }
  }
  async function consume(current, text) {
    const packet = JSON.parse(text);
    if (!object(packet) || Object.keys(packet).length !== 1) throw new Error('无效的终端响应封装。');
    if (object(packet.status)) {
      recordFrame(packet);
      const { code, reason } = packet.status;
      const message = explainReply({ code, reason });
      if (current === session) errorStream(current, message, retryableStatus.has(code));
      else if (!session) {
        if (!retryableStatus.has(code)) wantStream = false;
        showStreamIssue(message);
      }
      return;
    }
    const event = packet.event;
    if (!object(event) || Object.keys(event).length !== 1) throw new Error('无效的终端事件。');
    recordFrame(packet);
    const view = current.view;
    if (event.attached) {
      if (current.state !== 'opening' || runKey(event.attached) !== runKey(view.run)) throw new Error('附着回执顺序或运行标识不匹配。');
      current.state = 'attached';
      if (current === session) {
        clearTimeout(openTimer); openTimer = 0;
        retryDelay = 400;
        showStreamIssue('');
        render();
      }
      return;
    }
    if (current.state !== 'attached') throw new Error('尚未收到附着回执，拒绝提前到达的终端事件。');
    if (event.output) {
      const seq = u64(event.output.seq);
      if (view.last !== null && seq <= view.last) return;
      await new Promise((resolve) => term.write(bytesFrom64(event.output.data), resolve));
      view.last = seq;
    } else if (event.gap) {
      const first = u64(event.gap.firstAvailableSeq);
      // 不跨越未消费的字节；首条可用输出由写入回调推进游标。
      ui.receipt.textContent = `历史输出有缺口；从 #${first} 起可用。`;
    } else if ('acceptedInputId' in event) {
      const id = u64(event.acceptedInputId);
      current.ids.delete(String(id));
      ui.receipt.textContent = `输入 #${id} 已接收（不代表程序已执行）。`;
    } else if (event.resized) {
      const { id, applied, cols, rows, error } = event.resized;
      const key = String(u64(id));
      current.ids.delete(key);
      applySize(view, cols, rows);
      ui.receipt.textContent = `尺寸 #${key} · ${applied ? `实际 ${cols} 列 × ${rows} 行` : error || '节点未应用尺寸'}`;
    } else if (event.exited) {
      view.ended = true;
      view.exitCode = event.exited.exitCode;
      wantStream = false;
      clearTimers();
      render();
      void refreshList(false);
    } else throw new Error('不认识的终端事件。');
  }

  function nextId(current) { return String(current.lastSentId + 1n); }
  function sendData(kind, payload) {
    const current = session;
    if (!ready() || current?.state !== 'attached' || current.ws.readyState !== WebSocket.OPEN || display.ended) {
      showStreamIssue('当前流未附着或已退出；未发送该帧。');
      return false;
    }
    const id = u64(payload.id);
    if (id === 0n || id <= current.lastSentId) throw new Error('本流输入及调整的 id 必须为递增的非零字符串。');
    const text = JSON.stringify({ [kind]:payload });
    const size = textEncoder.encode(text).length;
    if (size > FRAME_LIMIT || current.ws.bufferedAmount + size > QUEUE_LIMIT || current.ids.size >= QUEUE_COUNT) {
      showStreamIssue('等待发送或确认的帧已达上限；未发送该帧。');
      return false;
    }
    try { current.ws.send(text); }
    catch { errorStream(current, '连接中断，未取得帧回执；不会重发。', true); return false; }
    current.lastSentId = id;
    current.ids.set(String(id), kind);
    return true;
  }
  function sendBytes(bytes) {
    if (!ready() || session?.state !== 'attached' || advanced || display?.ended || !bytes.length) return;
    if (bytes.length > QUEUE_LIMIT / 2) { showStreamIssue('此次输入超过本页缓冲上限；未发送。'); return; }
    for (let at = 0; at < bytes.length; at += MAX_INPUT) {
      if (!sendData('input', { id:nextId(session), data:bytesTo64(bytes.subarray(at, at + MAX_INPUT)) })) {
        if (at) showStreamIssue('本次输入仅发送了部分字节，未发送余下部分，也不会重发。');
        break;
      }
    }
  }

  function setMode(value) {
    advanced = value;
    if (advanced) ui.history.textContent = history.join('\n\n');
    render();
  }
  function readRaw() {
    if (ui.frame.value.length > FRAME_LIMIT) throw new Error('请求帧过长。');
    const frame = JSON.parse(ui.frame.value);
    if (!object(frame) || Object.keys(frame).length !== 1) throw new Error('每帧必须且只能包含一个 open、input 或 resize。');
    const kind = Object.keys(frame)[0];
    const payload = frame[kind];
    if (!object(payload)) throw new Error('帧内容须为对象。');
    if (kind === 'open') {
      if (session || wantStream) throw new Error('当前已有 Open 或正在恢复；请先离开当前终端。未发送第二次 Open。');
      if (!runKey(payload.run)) throw new Error('Open 需要完整的 RunRef。');
      if (!available(payload.run)) throw new Error('该运行的终端提供方当前未就绪。');
      if (payload.afterSeq != null) u64(payload.afterSeq);
      const key = runKey(payload.run);
      if (!runs.has(key)) rememberRun({ run:payload.run });
      selected = key;
      updatePicker();
      startSocket(frame);
    } else if (kind === 'input' || kind === 'resize') {
      if (!session || session.state !== 'attached') throw new Error('先发送 Open 并等待 Attached，再发送输入或调整。');
      if (kind === 'input') bytesFrom64(payload.data);
      sendData(kind, payload);
    } else throw new Error('每帧必须且只能包含一个 open、input 或 resize。');
  }

  ui.standard.addEventListener('click', () => setMode(false));
  ui.advanced.addEventListener('click', () => setMode(true));
  ui.addArg.addEventListener('click', () => {
    const group = row();
    const input = Object.assign(element('input'), { autocomplete:'off', spellcheck:false });
    input.setAttribute('aria-label', '独立参数');
    const remove = button('移除参数');
    remove.addEventListener('click', () => { group.remove(); ui.addArg.focus(); });
    group.append(input, remove);
    ui.args.append(group);
    input.focus();
  });
  ui.form.addEventListener('submit', (event) => {
    event.preventDefault();
    if (!ui.form.reportValidity()) return;
    void mutate('create', { program:ui.program.value, args:args().map((field) => field.value), cwd:ui.cwd.value || null,
      cols:Number(ui.cols.value), rows:Number(ui.rows.value) });
  });
  ui.refresh.addEventListener('click', () => void refreshList());
  ui.picker.addEventListener('change', () => { selected = ui.picker.value; render(); });
  function attachRun(info) {
    retryDelay = 400;
    const { run } = info;
    const last = runKey(display?.run) === runKey(run) ? display.last : null;
    if (startSocket({ open:makeOpen(run, last) })) {
      applySize(display, info.cols, info.rows);
      if (!advanced) term.focus();
    }
  }
  function openInstance(info) {
    ui.section.scrollIntoView({block:'start'});
    if (!ready() || !available(info?.run)) { showStreamIssue('所选实例的终端提供方未就绪。'); return; }
    if (session || wantStream) { showStreamIssue('请先离开当前终端，再打开所选实例。'); return; }
    if (!rememberRun(info, true)) return;
    if (advanced) ui.frame.value = JSON.stringify({ open:makeOpen(info.run, runKey(display?.run) === selected ? display.last : null) }, null, 2);
    else attachRun(info);
  }
  ui.attach.addEventListener('click', async () => {
    if (!ready() || session || wantStream || !selected) return;
    const run = selectedRun();
    if (!available(run)) return;
    const token = ++seekToken;
    try {
      // 旧独立会话维持原查询；实例运行由提供方在 Attach 中重新核对完整运行标识。
      const info = provider(run) === PLUGIN ? (await readAction('get', { run }))?.run : runs.get(selected);
      if (token !== seekToken || !ready() || session || runKey(run) !== selected) return;
      if (runKey(info?.run) !== runKey(run)) throw new Error('查询回执与所选运行不匹配。');
      rememberRun(info);
      attachRun(info);
    } catch (error) { if (token === seekToken) showStreamIssue(error.message); }
  });
  ui.leave.addEventListener('click', () => { stopStream(); showStreamIssue(''); });
  ui.stop.addEventListener('click', () => {
    const run = selectedRun();
    if (run && ready() && !pending && window.confirm(`停止此会话？\n${run.instanceId}\n${run.runId}`)) void mutate('stop', { run });
  });
  ui.fit.addEventListener('click', () => requestFit(true));
  ui.check.addEventListener('click', () => void pollTask());
  ui.prepare.addEventListener('click', () => {
    const run = selectedRun();
    if (run) ui.frame.value = JSON.stringify({ open:makeOpen(run, runKey(display?.run) === runKey(run) ? display.last : null) }, null, 2);
  });
  ui.raw.addEventListener('submit', (event) => {
    event.preventDefault();
    if (!ready()) return;
    showStreamIssue('');
    try { readRaw(); }
    catch (error) { showStreamIssue(error instanceof SyntaxError ? '请求不是有效的 JSON；未发送。' : error.message); }
  });

  function deactivate() {
    active = false;
    stopStream();
    clearTimeout(pollTimer); pollTimer = 0;
    observer?.disconnect(); observer = null;
    window.removeEventListener('pagehide', deactivate);
    render();
  }
  function update(snapshot) {
    const wasReady = ready();
    active = true;
    window.addEventListener('pagehide', deactivate);
    connected = Boolean(snapshot?.connected);
    verified = Array.isArray(snapshot?.capabilities?.plugins);
    const hadStandalone = standalone();
    if (verified) {
      providers = new Set(snapshot.capabilities.plugins.filter((plugin) =>
        Array.isArray(plugin.streamingMethods) && plugin.streamingMethods.includes(ATTACH)).map((plugin) => plugin.pluginId));
    }
    if (!ready() || (session && !available(session.view.run))) {
      clearTimers();
      if (!ready()) { clearTimeout(pollTimer); pollTimer = 0; }
      retire(session);
      if (connected && !providers.size) {
        observer?.disconnect();
        observer = null;
      }
    }
    render();
    if (ready()) {
      if (!wasReady) {
        observeViewport();
        if (pending) pending.manual = false;
        scheduleTask(0);
      }
      if (!wasReady || (!hadStandalone && standalone())) void refreshList(false);
      scheduleReconnect();
    }
  }
  setMode(false);
  return { update, deactivate, openInstance, openAdvanced() { setMode(true); } };
}
