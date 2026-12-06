import { element } from './schema.js';
import {
  PLUGIN, CREATE, TRANSFER_STATUS, GET_TASK, CANCEL_TASK, OFFLINE_SUBMIT, PAGE_SIZE,
  request, invocation, safeDraft, rateBytes, ticketUrl, httpSource, joinPath, baseName,
  parentPath, editedText, terminalTask, terminalTransfer, progressText,
} from './file-protocol.mjs';

const actions = {
  list:'file.list', stat:'file.stat', create:'file.create', read:'file.readText', write:'file.writeText',
  move:'file.move', copy:'file.copy.submit', remove:'file.delete', tree:'file.removeTree.submit',
  pack:'file.archive.create.submit', unpack:'file.archive.extract.submit', offline:OFFLINE_SUBMIT,
};
const states = { QUEUED:'排队中', RUNNING:'执行中', SUCCEEDED:'已完成', FAILED:'失败', CANCELLED:'已取消', OUTCOME_UNKNOWN:'结果未知', READY:'等待传输', IN_PROGRESS:'正在传输', COMPLETE:'传输结束', EXPIRED:'票据已过期' };
const formats = ['zip','7z','tar','tar.gz'];
const extraction = ['', ...formats, 'tar.xz','tar.bz2','gz','rar'];
const networkProblem = '浏览器无法连接 Agent 的文件直连入口。请检查当前 HTTP(S) 传输模式、证书信任、主机名、地址可达性和跨域配置。调试客户端中的指纹不替浏览器授信；不会自动降级或中转。';
const removalLabel = '删除';

function button(text, act, primary = false) {
  const node = element('button', text); node.type = 'button';
  if (primary) node.className = 'primary';
  if (act) node.addEventListener('click', act);
  return node;
}
function field(form, label, {value = '', type = 'text', values, required = true} = {}) {
  const wrap = element('label', label);
  const input = element(values ? 'select' : type === 'textarea' ? 'textarea' : 'input');
  if (values) input.append(...values.map((item) => new Option(item || '根据扩展名识别', item)));
  else if (type !== 'textarea') input.type = type;
  else input.rows = 10;
  if (type !== 'file') input.value = value;
  input.required = required; input.autocomplete = 'off'; input.spellcheck = false;
  wrap.append(input); form.append(wrap);
  return input;
}

export function attachFiles(root, {call, explain, inspect}) {
  const panel = root.querySelector('[data-files]');
  const find = (name) => panel.querySelector(`[data-file-${name}]`);
  const commands = Object.fromEntries([...panel.querySelectorAll('[data-file-action]')].map((node) => [node.dataset.fileAction, node]));
  const directory = find('directory');
  const rows = find('rows');
  const operation = find('operation');
  const jobs = find('jobs');
  const status = find('notice');
  const transportWarning = find('transport-warning');
  const records = new Map();
  let connected = false, ready = false, direct = false, allowHttp = false, busy = false, mode = 'standard';
  let available = new Map(), generation, displayed, cursor, latest, activeSecret, timer;

  function note(value, error = false) {
    status.textContent = value; status.hidden = !value; status.classList.toggle('problem', error);
  }
  function controls() {
    panel.hidden = mode !== 'standard' || (!ready && !records.size);
    find('controls').disabled = !ready || !connected || busy;
    find('task-query').querySelector('button').disabled = !connected;
    directory.placeholder = '留空打开 Linux 授权根；Windows 输入盘符或 UNC 绝对路径';
    const parent = parentPath(displayed ?? directory.value);
    commands.parent.disabled = parent === undefined;
    commands.next.hidden = !cursor;
    commands.upload.disabled = !direct;
    commands.upload.title = direct ? '' : '节点尚未发布文件直连能力。';
    commands.offline.disabled = !available.has(actions.offline);
    commands.create.disabled = !available.has(actions.create);
    commands.inspect.disabled = !latest;
    transportWarning.hidden = !connected || !allowHttp;
    transportWarning.textContent = allowHttp ? '当前节点使用明文 HTTP；管理请求和浏览器直传文件均未加密。' : '';
  }
  function remember(frame) { latest = safeDraft(frame); controls(); }
  async function rpc(frame, ticket = false) {
    try { return await call('send', frame, ticket ? {'X-GSM-Direct-Transfer':'1'} : undefined); }
    catch { return {phase:'local', reason:'未收到调试客户端回执', outcomeUnknown:frame.method !== GET_TASK && frame.method !== TRANSFER_STATUS}; }
  }
  async function invoke(action, input, {id, rememberFrame = true} = {}) {
    const frame = invocation(action, input, id);
    if (rememberFrame) remember(frame);
    return rpc(frame);
  }
  function problem(reply) {
    const message = explain(reply) || '未收到节点回执';
    return reply?.outcomeUnknown ? `${message}。结果未知，未自动重发。` : message;
  }
  async function run(work) {
    if (busy || !ready || !connected || !root.isConnected || mode !== 'standard') return;
    busy = true; note(''); controls();
    try { await work(); }
    catch (error) { note(error.message || '操作未完成', true); }
    finally { busy = false; controls(); }
  }
  function openOperation() {
    if (activeSecret) activeSecret.value = '';
    activeSecret = null;
    operation.replaceChildren(); operation.hidden = true;
  }
  function form(title, submitLabel, build, submit) {
    openOperation();
    const form = element('form'); form.autocomplete = 'off';
    const data = build(form);
    const toolbar = element('div'); toolbar.className = 'file-toolbar';
    const send = button(submitLabel, null, true); send.type = 'submit';
    toolbar.append(send, button('关闭', openOperation)); form.append(toolbar);
    form.addEventListener('submit', (event) => { event.preventDefault(); void run(() => submit(data)); });
    operation.append(element('h2', title), form); operation.hidden = false;
    form.querySelector('input, textarea, select')?.focus();
    return form;
  }

  async function list(path, pageCursor, rememberFrame = true) {
    const input = {limit:PAGE_SIZE};
    if (path !== '') input.path = path;
    if (pageCursor) input.cursor = pageCursor;
    const reply = await invoke(actions.list, input, {rememberFrame});
    if (reply.code !== 'OK') { note(problem(reply), true); return false; }
    const output = reply.response?.output;
    if (!Array.isArray(output?.entries)) { note('节点未返回有效目录列表。', true); return false; }
    displayed = output?.path ?? (path || '/'); directory.value = displayed;
    cursor = output?.nextCursor;
    renderRows(output?.entries ?? []); controls();
    return true;
  }
  function reload() { return list(displayed ?? directory.value, undefined, false); }
  function selectedPath() { return displayed ?? directory.value; }

  function renderRows(entries) {
    const nodes = entries.filter((entry) => typeof entry?.name === 'string' && typeof entry.path === 'string').map((entry) => {
      const row = element('tr');
      const name = element('th'); name.scope = 'row';
      if (entry.kind === 'directory') name.append(button(entry.name, () => void run(async () => { if (await list(entry.path)) openOperation(); })));
      else name.textContent = entry.name;
      const tools = element('td');
      const menu = element('select'); menu.setAttribute('aria-label', `${entry.name} 的操作`);
      menu.append(new Option('选择操作', ''));
      const options = [
        ['属性', actions.stat, () => void run(() => properties(entry))],
        ['编辑文本', entry.kind === 'file' && actions.read, () => void run(() => editText(entry))],
        ['改名 / 移动', actions.move, () => targetForm(entry, '改名 / 移动', actions.move)],
        ['复制', actions.copy, () => targetForm(entry, '复制', actions.copy)],
        [removalLabel, actions.remove, () => remove(entry, false)],
        ['递归删除', entry.kind === 'directory' && actions.tree, () => remove(entry, true)],
        ['压缩', actions.pack, () => archive(entry, false)],
        ['解压', entry.kind === 'file' && actions.unpack, () => archive(entry, true)],
        ['下载', entry.kind === 'file' && direct, () => downloadForm(entry)],
      ].filter(([, action]) => action === true || available.has(action));
      options.forEach(([label], index) => menu.append(new Option(label, String(index))));
      menu.addEventListener('change', () => { const index = menu.value; menu.value = ''; if (index !== '') options[Number(index)]?.[2](); });
      tools.append(menu);
      row.append(name, element('td', {file:'文件',directory:'目录',other:'其他'}[entry.kind] || '其他'), element('td', entry.size == null ? '—' : `${entry.size} B`), tools);
      return row;
    });
    if (!nodes.length) {
      const empty = element('tr'); const cell = element('td', '此页没有条目'); cell.colSpan = 4; empty.append(cell); nodes.push(empty);
    }
    rows.replaceChildren(...nodes);
  }
  async function properties(entry) {
    const reply = await invoke(actions.stat, {path:entry.path});
    if (reply.code !== 'OK') return note(problem(reply), true);
    const value = reply.response?.output || {};
    openOperation();
    const info = element('dl');
    for (const [label, value] of [['路径',value.path],['类型',{file:'文件',directory:'目录',other:'其他'}[value.kind]],['字节数',value.size],['修改时间',value.modifiedAt],['版本',value.revision]]) {
      info.append(element('dt', label), element('dd', value ?? '—'));
    }
    operation.append(element('h2', '属性'), info, button('关闭', openOperation)); operation.hidden = false;
  }
  async function editText(entry) {
    const reply = await invoke(actions.read, {path:entry.path});
    if (reply.code !== 'OK') return note(problem(reply), true);
    const value = reply.response?.output;
    if (typeof value?.text !== 'string' || typeof value?.revision !== 'string') return note('节点没有返回文本及版本，不能保存。', true);
    let revision = value.revision;
    let original = value.text;
    form(`编辑文本：${entry.name}`, '保存', (form) => field(form, 'UTF-8 正文', {value:original, type:'textarea', required:false}), async (text) => {
      const content = editedText(original, text.value);
      const write = await invoke(actions.write, {path:entry.path, text:content, revision});
      if (write.code !== 'OK') return note(problem(write), true);
      original = content;
      const next = write.response?.output?.revision;
      if (typeof next === 'string') revision = next;
      else openOperation();
      if (await reload()) note(typeof next === 'string' ? '文本已保存。' : '文本已保存；再次修改前请重新打开文件。');
    });
  }
  async function mutate(action, input, label) {
    const id = `r-${crypto.randomUUID()}`;
    const reply = await invoke(action, input, {id});
    if (action.endsWith('.submit')) {
      const task = recordTask(reply, action.slice(0, -7), id, label);
      if (task) { openOperation(); note('任务已受理；离开页面不会取消。'); return; }
    }
    if (reply.code !== 'OK') return note(problem(reply), true);
    if (action.endsWith('.submit')) return note('节点未返回任务 ID；请按原请求号查询，未重提。', true);
    openOperation();
    if (await reload()) note(`${label}完成。`);
  }
  function createForm() {
    form('新建文件或目录', '新建', (form) => [field(form, '完整目标路径', {value:joinPath(selectedPath(), '')}), field(form, '类型', {values:['文件','目录']})], ([path, kind]) =>
      mutate(actions.create, {path:path.value, kind:kind.value === '目录' ? 'directory' : 'file'}, '新建'));
  }
  function targetForm(entry, title, action) {
    form(`${title}：${entry.name}`, title, (form) => field(form, '完整目标路径', {value:entry.path}), (target) => mutate(action, {source:entry.path, target:target.value}, title));
  }
  function remove(entry, recursive) {
    if (!window.confirm(`${recursive ? '递归删除目录及其内容' : removalLabel}「${entry.path}」？`)) return;
    void run(() => mutate(recursive ? actions.tree : actions.remove, recursive ? {path:entry.path, confirm:true} : {path:entry.path}, removalLabel));
  }
  function archive(entry, extract) {
    const label = extract ? '解压' : '压缩';
    form(`${label}：${entry.name}`, label, (form) => [
      field(form, extract ? '完整目标目录' : '完整输出文件路径', {value:extract ? selectedPath() : `${entry.path}.zip`}),
      field(form, '归档格式', {values:extract ? extraction : formats, value:extract ? '' : 'zip', required:!extract}),
    ], ([target, format]) => mutate(extract ? actions.unpack : actions.pack, {source:entry.path, target:target.value, ...(format.value ? {format:format.value} : {})}, label));
  }

  function offlineForm() {
    form('离线下载', '提交任务', (form) => {
      const url = field(form, 'HTTP(S) 来源 URL', {type:'password'}); activeSecret = url;
      return [url, field(form, '完整目标文件路径', {value:joinPath(selectedPath(), '')}), field(form, '覆盖已有文件', {type:'checkbox', required:false}), field(form, 'SHA-256（可选）', {required:false})];
    }, async ([url, path, overwrite, digest]) => {
      const source = url.value;
      const sha256 = digest.value.trim();
      if (!httpSource(source)) return note('仅支持有效的 HTTP(S) 直链。', true);
      if (sha256 && !/^[0-9a-f]{64}$/i.test(sha256)) return note('SHA-256 须为 64 位十六进制字符。', true);
      url.value = '';
      await mutate(actions.offline, {url:source, path:path.value, overwrite:overwrite.checked, ...(sha256 && {sha256})}, '离线下载');
    });
  }

  async function transfer(direction, input) {
    const frame = request(CREATE, {requestId:`r-${crypto.randomUUID()}`, direction:`TRANSFER_DIRECTION_${direction}`, ...input});
    remember(frame);
    const reply = await rpc(frame, true);
    if (reply.code !== 'OK') { note(problem(reply), true); return; }
    const value = reply.response;
    if (!value?.transferId) throw new Error('节点未返回传输 ID。');
    const url = ticketUrl(value.httpsUrl, allowHttp);
    delete value.httpsUrl;
    const item = {key:`transfer:${value.transferId}`, id:value.transferId, kind:'transfer', label:direction === 'UPLOAD' ? '上传' : '下载', direction, state:'READY'};
    records.set(item.key, item); renderJobs(); schedule();
    return {url, item};
  }
  function uploadForm() {
    form('上传文件', '上传', (form) => {
      const local = field(form, '本机文件', {type:'file'});
      const path = field(form, '完整目标文件路径', {value:joinPath(selectedPath(), '')});
      const overwrite = field(form, '覆盖已有文件', {type:'checkbox', required:false});
      local.addEventListener('change', () => { if (local.files[0]) path.value = joinPath(selectedPath(), local.files[0].name); });
      return [local, path, overwrite];
    }, async ([local, path, overwrite]) => {
      const file = local.files[0];
      if (!file || !path.value) return;
      const created = await transfer('UPLOAD', {path:path.value, overwrite:overwrite.checked});
      if (!created) return;
      openOperation();
      // File 的字节从浏览器直达节点，不进入本地 RPC 请求。
      void fetch(created.url, {method:'PUT', body:file, credentials:'omit', redirect:'error', cache:'no-store', referrerPolicy:'no-referrer'}).then((response) => {
        void response.body?.cancel();
        if (!response.ok) indicate(created.item, `HTTP(S) 上传返回 HTTP ${response.status}，请核对节点传输状态。`);
      }).catch(() => indicate(created.item, networkProblem));
    });
  }
  function downloadForm(entry) {
    form(`下载：${entry.name}`, '下载', (form) => [field(form, '本次限速（留空不限速）', {required:false}), field(form, '单位', {values:['B/s','KiB/s','MiB/s'], value:'KiB/s'})], async ([rate, unit]) => {
      const maxBytesPerSecond = rateBytes(rate.value, unit.value);
      if (typeof window.showSaveFilePicker === 'function') {
        let handle;
        try { handle = await window.showSaveFilePicker({suggestedName:baseName(entry.path)}); }
        catch (error) { if (error.name === 'AbortError') return; throw new Error('浏览器无法打开保存对话框；请检查浏览器的文件保存权限。'); }
        if (!root.isConnected || !ready || !connected || mode !== 'standard') return;
        const created = await transfer('DOWNLOAD', {path:entry.path, ...(maxBytesPerSecond !== undefined && {maxBytesPerSecond})});
        if (!created) return;
        openOperation(); void downloadToFile(created, handle);
      } else {
        const worker = await downloadWorker();
        if (!root.isConnected || !ready || !connected || mode !== 'standard') return;
        const created = await transfer('DOWNLOAD', {path:entry.path, ...(maxBytesPerSecond !== undefined && {maxBytesPerSecond})});
        if (!created) return;
        openOperation(); void browserDownload(worker, created, baseName(entry.path), allowHttp);
      }
    });
  }
  async function downloadToFile({url, item}, handle) {
    const stop = new AbortController(); item.stop = () => stop.abort(); renderJobs();
    try {
      let response;
      try { response = await fetch(url, {mode:'cors', signal:stop.signal, credentials:'omit', redirect:'error', cache:'no-store', referrerPolicy:'no-referrer'}); }
      catch { if (!stop.signal.aborted) indicate(item, networkProblem); return; }
      if (response.status !== 200 || !response.body) {
        void response.body?.cancel(); indicate(item, `HTTP(S) 下载返回 HTTP ${response.status}，请核对节点传输状态。`); return;
      }
      try {
        await response.body.pipeTo(await handle.createWritable(), {signal:stop.signal});
        item.browserSaved = true;
      } catch { stop.abort(); indicate(item, '浏览器未完成写盘：传输中断、磁盘或本地文件权限异常。'); }
    } finally {
      if (stop.signal.aborted && !item.error) item.error = '已停止本地下载，请核对节点状态。';
      delete item.stop; renderJobs();
    }
  }
  function indicate(item, message) { item.error = message; renderJobs(); }
  async function browserDownload(worker, {url, item}, name, allowHttp) {
    const channel = new MessageChannel();
    const timeout = setTimeout(() => { indicate(item, '未收到浏览器下载回执，请核对浏览器下载列表和节点状态。'); channel.port1.close(); }, 30000);
    channel.port1.onmessage = ({data}) => {
      if (data.id) {
        // Chromium 的 download 属性绕过导航拦截；由 Worker 的附件响应触发保存。
        window.location.assign(`/direct-download/${encodeURIComponent(data.id)}`);
      } else {
        clearTimeout(timeout); channel.port1.close();
        if (data.problem) indicate(item, data.problem === 'network' ? networkProblem : data.problem === 'http' ? `HTTP(S) 下载返回 HTTP ${data.status}。` : '浏览器拒绝了这个下载票据。');
      }
    };
    try { worker.postMessage({url, name, allowHttp}, [channel.port2]); }
    catch { clearTimeout(timeout); channel.port1.close(); indicate(item, '浏览器无法启动直接下载。'); }
  }

  function recordTask(reply, action, id, label) {
    const value = reply.response?.task ?? reply.response?.output;
    const received = value?.taskId;
    if (!received && !reply.outcomeUnknown && reply.code !== 'OK') return;
    const key = `submission:${id}`;
    const item = {kind:'task', key, id:received, submission:{pluginId:PLUGIN, action, requestId:id}, label, state:value?.state, manual:!received};
    if (!received) item.error = '尚未取得任务 ID；按原请求号查询，不自动重提。';
    records.set(key, item); renderJobs(); schedule();
    return received ? item : undefined;
  }
  const stateName = (value) => String(value || '').replace(/^(TASK|TRANSFER)_STATE_/, '');
  const pending = (item) => !item.manual && (item.kind === 'transfer' ? !terminalTransfer(item.state) : !terminalTask(item.state));
  async function updateJob(item, cancel = false) {
    if (item.reading || !connected || !root.isConnected) return;
    item.reading = true; renderJobs();
    const method = item.kind === 'transfer' ? TRANSFER_STATUS : cancel ? CANCEL_TASK : GET_TASK;
    const frame = request(method, item.kind === 'transfer' ? {transferId:item.id} : item.id ? {taskId:item.id} : {submissionKey:item.submission});
    if (cancel) remember(frame);
    const reply = await rpc(frame);
    item.reading = false;
    if (reply.code !== 'OK') {
      item.queryError = problem(reply);
      if (reply.code === 'NOT_FOUND' && item.id) item.manual = true;
    } else {
      const result = reply.response || {};
      if (item.kind === 'task' && result.pluginId !== PLUGIN) {
        item.manual = true; item.queryError = '此任务不属于当前节点的文件管理插件。';
      } else {
        const prior = item.state;
        item.id = result.taskId || item.id;
        item.action = result.action ?? item.action;
        item.state = result.state;
        item.progress = item.kind === 'task' ? result.progress : result;
        item.cancelRequested = result.cancellationRequested;
        item.resultError = result.error;
        item.queryError = ''; item.manual = false;
        if (pending({kind:item.kind, state:prior}) && (stateName(item.state) === 'SUCCEEDED' || (stateName(item.state) === 'COMPLETE' && item.direction === 'UPLOAD')) && !busy && displayed !== undefined && ready && panel.open && mode === 'standard') {
          void run(() => reload());
        }
      }
    }
    renderJobs(); schedule();
  }
  function schedule() {
    if (timer || !connected || !root.isConnected || !panel.open || mode !== 'standard' || ![...records.values()].some(pending)) return;
    timer = setTimeout(async () => {
      timer = undefined;
      if (!root.isConnected || !connected || !panel.open || mode !== 'standard') return;
      await Promise.all([...records.values()].filter(pending).map((item) => updateJob(item)));
      schedule();
    }, 1200);
  }
  function renderJobs() {
    jobs.replaceChildren(...[...records.values()].reverse().map((item) => {
      const row = element('li'); const info = element('div');
      const state = stateName(item.state);
      const detail = item.browserSaved ? '浏览器已保存' : item.kind === 'transfer' && state === 'COMPLETE' ? (item.direction === 'UPLOAD' ? '节点已提交文件' : '节点已发送，浏览器写盘状态未知') : states[state] || '等待查询';
      info.append(element('strong', `${item.label} · ${detail}${item.cancelRequested && !terminalTask(item.state) ? ' · 已请求取消，等待节点确认' : ''}`));
      info.append(element('code', item.id || `原请求号 ${item.submission.requestId}`));
      const progress = progressText(item.progress);
      if (progress) info.append(element('span', progress));
      const error = [item.error, item.queryError, item.resultError].filter(Boolean).join(' ');
      if (error) { const warning = element('p', error); warning.className = 'problem'; info.append(warning); }
      const tools = element('div'); tools.className = 'file-job-tools';
      const query = button('查询', () => void updateJob(item)); query.disabled = !connected || item.reading; tools.append(query);
      if (item.stop) tools.append(button('停止本地下载', item.stop));
      const taskAction = item.action || item.submission?.action;
      const cooperates = item.cancelRequested !== undefined || available.get(taskAction)?.cooperativeCancel === true;
      if (item.kind === 'task' && item.id && !terminalTask(item.state) && (state === 'QUEUED' || cooperates)) {
        const cancel = button('取消任务', () => void updateJob(item, true)); cancel.disabled = !connected || item.reading || item.cancelRequested; tools.append(cancel);
      }
      row.append(info, tools); return row;
    }));
  }

  find('browse').addEventListener('submit', (event) => { event.preventDefault(); void run(async () => { if (await list(directory.value)) openOperation(); }); });
  find('task-query').addEventListener('submit', (event) => {
    event.preventDefault();
    const id = find('task-id').value.trim();
    if (!connected || !id || !root.isConnected) return;
    const current = [...records.values()].find((item) => item.kind === 'task' && item.id === id);
    const item = current ?? {key:`task:${id}`, kind:'task', id, label:'文件任务', manual:true};
    records.set(item.key, item); void updateJob(item);
  });
  commands.parent.addEventListener('click', () => void run(async () => { const parent = parentPath(selectedPath()); if (parent !== undefined && await list(parent)) openOperation(); }));
  commands.refresh.addEventListener('click', () => void run(reload));
  commands.next.addEventListener('click', () => void run(() => list(displayed, cursor)));
  commands.create.addEventListener('click', createForm);
  commands.upload.addEventListener('click', uploadForm);
  commands.offline.addEventListener('click', offlineForm);
  commands.inspect.addEventListener('click', () => { if (latest) inspect(latest); });
  panel.addEventListener('toggle', () => { if (panel.open) schedule(); else if (activeSecret) activeSecret.value = ''; });

  return {
    update(snapshot) {
      const plugin = snapshot.capabilities?.plugins?.find((plugin) => plugin.pluginId === PLUGIN);
      const wasConnected = connected;
      connected = Boolean(snapshot.connected);
      allowHttp = Boolean(connected && snapshot.fileTransferHttp);
      ready = Boolean(connected && plugin?.actions?.some((action) => action.name === actions.list));
      direct = ready && plugin.streamingMethods?.includes('/gsm.agent.v1.FileTransferService');
      available = new Map((plugin?.actions || []).map((action) => [action.name, action]));
      const stamp = plugin && `${snapshot.node?.bootId}:${plugin.generation}`;
      if (connected && stamp !== generation) {
        generation = stamp; cursor = undefined; rows.replaceChildren(); openOperation();
        note('');
      }
      if (!connected && records.size) note('节点未连接；已发出的任务不受页面断线影响。');
      if (!ready && connected && records.size) note('文件插件尚未就绪；可查询既有任务。');
      controls(); if (wasConnected !== connected) renderJobs(); schedule();
    },
    show(next) { mode = next; controls(); if (mode !== 'standard' && activeSecret) activeSecret.value = ''; schedule(); },
    deactivate() { clearTimeout(timer); timer = undefined; if (activeSecret) activeSecret.value = ''; },
  };
}

async function downloadWorker() {
  if (!navigator.serviceWorker) throw new Error('浏览器不支持流式保存，且未启用同源下载 Service Worker。请使用支持这些能力的浏览器连接本机回环客户端。');
  const service = navigator.serviceWorker;
  let timer;
  let onChange;
  try {
    await service.register('/download-worker.js');
    if (service.controller) return service.controller;
    return await new Promise((resolve, reject) => {
      onChange = () => { if (service.controller) resolve(service.controller); };
      service.addEventListener('controllerchange', onChange);
      timer = setTimeout(reject, 8000);
      onChange();
    });
  } catch { throw new Error('同源下载 Service Worker 未能接管页面，未向节点申请票据。'); }
  finally {
    clearTimeout(timer);
    if (onChange) service.removeEventListener('controllerchange', onChange);
  }
}
