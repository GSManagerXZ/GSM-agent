import {element} from './schema.js';
import {GET_TASK, request, progressText} from './file-protocol.mjs';
import {AGENT, OWNER, POLICY, BEGIN, UPLOAD, PREPARE, APPLY, applyFrame, beginFrame, digest, directSelection, grantUrl, nameOfAction,
  canUsePreview, signingPolicy, newRequestId, sendArchive, state, taskDone, taskId, taskLookup, toggleComponent, uploadDone, uploadId, verifyTask, viewPreview} from './package-protocol.mjs';

const states = {READY:'票据已签发', IN_PROGRESS:'正在接收', COMPLETE:'归档已收齐', EXPIRED:'票据已过期', QUEUED:'排队中', RUNNING:'执行中',
  SUCCEEDED:'成功', FAILED:'失败', CANCELLED:'已取消', OUTCOME_UNKNOWN:'结果待核对'};
const labels = new Map([['agent','Agent 本体'], ['plugin','插件'], ['fileExecutor','文件执行器']]);
const displayState = (value) => states[value] || '待核对';

export function attachPackageMaintenance(root, {call, explain, inspect, targetName, refreshCapabilities, rawBusy, onControls}) {
  const pane = root.querySelector('[data-package]');
  const parts = Object.fromEntries(['policy','refresh','file','digest','upload','upload-only','cancel','transport','transfer','prepare','recheck','preview',
    'apply','apply-result','status','inspect','lookup-id','lookup-upload','lookup-task'].map((key) => [key, pane.querySelector(`[data-package-${key}]`)]));
  let snapshot, boot, policy, active = false, busy = false, reading = false, policyBusy = false, retryAt = 0, timer = 0, epoch = 0;
  let upload, preparation, application, preview, stopUpload, lastFrame, directUpdate, selected = new Set();
  const usable = () => active && root.isConnected && snapshot?.connected;
  const uploadAllowed = () => Boolean(signingPolicy(policy));
  const coreAllowed = () => signingPolicy(policy)?.coreUpdateSupported === true;
  const pending = (record) => record && (!taskDone(record.state) || record.state === 'OUTCOME_UNKNOWN');
  const canApply = () => usable() && canUsePreview(preview, policy) && !directUpdate && !busy && !rawBusy() && !pending(preparation) && !pending(application);
  const status = (text) => { parts.status.textContent = text; };
  const failure = (reply) => explain(reply) || '未取得有效回执。';
  const haveOriginal = () => Boolean(upload || preparation || application);
  const lockNew = () => Boolean(stopUpload || directUpdate || pending(preparation) || pending(application));

  async function rpc(frame, grant = false) {
    try { return await call('send', frame, grant ? {'X-GSM-Package-Upload':'1'} : undefined); }
    catch { return {phase:'local', reason:'本地连接中断，未取得节点回执。', outcomeUnknown:grant || [PREPARE, APPLY].includes(frame.method)}; }
  }

  function render() {
    const ready = usable(), enabled = ready && uploadAllowed() && !busy && !rawBusy();
    parts.refresh.disabled = !ready || policyBusy;
    parts.file.disabled = parts.digest.disabled = !enabled || lockNew();
    parts.upload.disabled = parts['upload-only'].disabled = !enabled || reading || lockNew() || !parts.file.files.length;
    parts.cancel.disabled = !stopUpload || stopUpload.signal.aborted;
    parts.prepare.disabled = !enabled || Boolean(directUpdate) || upload?.state !== 'COMPLETE' || pending(preparation) || pending(application) || Boolean(preview);
    parts.recheck.disabled = !ready || !haveOriginal() || reading || busy;
    parts.apply.disabled = !canApply() || !selected.size || (selected.has(AGENT) && !coreAllowed());
    parts.inspect.disabled = !lastFrame;
    parts['lookup-task'].disabled = !ready || busy || reading || lockNew() || !taskId(parts['lookup-id'].value.trim());
    parts['lookup-upload'].disabled = !ready || busy || reading || lockNew() || !uploadId(parts['lookup-id'].value.trim());
    const signing = signingPolicy(policy);
    parts.policy.textContent = signing
      ? `包大小上限：${policy.maxArchiveBytes} B · Agent 本体更新：${coreAllowed() ? '可用' : '未部署兼容的本机更新执行器'} · 受信所有者：${signing.trustedKeyId} · ${signing.allowUnsigned ? '本机允许完全无签名的普通插件' : '只接受受信签名的包'}`
      : policy ? '节点未报告可核实的强制签名能力；请先用同批离线入口升级。旧任务仍可查询。' : '请先读取当前节点的包上传策略。';
    parts.transport.textContent = snapshot?.fileTransferHttp
      ? '此节点明确启用了 HTTP；浏览器将明文直传包。'
      : '浏览器将通过 HTTPS 直传；若浏览器不信任节点证书，节点指纹不能替代浏览器授信。';
    parts.transfer.textContent = [upload && `上传 ${upload.id} · ${displayState(upload.state)}`,
      upload?.progress, upload?.sha256 && `SHA-256 ${upload.sha256}`, upload?.problem,
      preparation && `预览任务 ${preparation.taskId || `请求 ${preparation.requestId}`} · ${displayState(preparation.state)}`,
      preparation?.problem].filter(Boolean).join('\n');
    parts['apply-result'].textContent = application ? [
      `应用任务 ${application.taskId || `请求 ${application.requestId}`} · ${displayState(application.state)}`, application.problem,
      application.result && `已应用组件：${application.result.applied?.join('、') || '无'}`,
      application.result?.agentRestarted === true && 'Agent 已重启并收到确认。',
      application.result?.rolledBack === true && '本次更新失败，节点报告已回退。',
      application.result?.archiveSha256 && `SHA-256 ${application.result.archiveSha256}`,
    ].filter(Boolean).join('\n') : '';
    for (const input of parts.preview.querySelectorAll('input')) {
      input.checked = selected.has(input.value);
      input.disabled = !canApply() || input.dataset.selectable !== '1' || (input.value === AGENT && !coreAllowed());
    }
    onControls();
  }

  function showPreview(value, expected = null) {
    if (value && preview?.taskId === value.taskId && preview.archiveSha256 === value.archiveSha256) return;
    preview = value; selected = new Set(); parts.preview.replaceChildren();
    if (!value) return;
    const headline = element('p', `归档 SHA-256：${value.archiveSha256}`);
    headline.className = 'minor'; parts.preview.append(headline);
    for (const component of value.components) {
      const row = element('article');
      const input = Object.assign(element('input'), {type:'checkbox', value:component.id});
      input.dataset.selectable = toggleComponent([], component, true).has(component.id) ? '1' : '0';
      const label = element('label'); label.append(input, element('strong', `${component.id} · ${labels.get(component.kind) ?? component.kind}`));
      row.append(label, element('p', `当前版本：${component.currentVersion || '未安装'} → 包版本：${component.version} · ${input.dataset.selectable === '1' ? '可选' : '不可选'}`));
      if (component.problem) row.append(element('p', component.problem));
      input.addEventListener('change', () => { selected = toggleComponent(selected, component, input.checked); render(); });
      parts.preview.append(row);
    }
    if (expected) status(expected);
  }

  async function loadPolicy(show = true) {
    if (!usable() || policyBusy) return;
    const token = epoch;
    policyBusy = true; render();
    const frame = request(POLICY, {});
    const reply = await rpc(frame);
    policyBusy = false;
    if (epoch !== token || !usable()) {
      if (usable() && pane.open && !policy) void loadPolicy(false);
      else render();
      return;
    }
    lastFrame ??= frame;
    if (reply.code === 'OK' && typeof reply.response?.maxArchiveBytes === 'string' && /^\d{1,20}$/.test(reply.response.maxArchiveBytes) &&
        (reply.response.trustedKeyIds === undefined || (Array.isArray(reply.response.trustedKeyIds) && reply.response.trustedKeyIds.every((key) => typeof key === 'string')))) {
      policy = reply.response;
      if (show) status('已读取当前节点的包维护策略。');
    } else {
      policy = undefined;
      if (show || !haveOriginal()) status(reply.code === 'UNIMPLEMENTED' ? '当前节点不支持远程包维护。' : failure(reply));
    }
    render(); schedule();
  }

  async function startUpload(rawFrame, autoApply = false) {
    if (!usable() || !uploadAllowed() || busy || reading || rawBusy() || lockNew()) return;
    const file = parts.file.files[0];
    let frame;
    try {
      frame = rawFrame || beginFrame(file, policy, parts.digest.value);
      if (rawFrame) {
        const raw = JSON.parse(frame.message);
        const requestId = raw.requestId ?? raw.request_id;
        if (typeof requestId !== 'string' || !requestId || String(raw.size) !== String(file?.size)) throw new Error('原始请求的 requestId 和 size 必须明确且与已选文件一致。');
        beginFrame(file, policy, raw.archiveSha256 ?? raw.archive_sha256 ?? '', requestId);
      }
    } catch (error) { status(error.message); return; }
    const token = epoch, mode = snapshot?.fileTransferHttp === true;
    const fields = JSON.parse(frame.message);
    const checksum = (fields.archiveSha256 ?? fields.archive_sha256)?.trim().toLowerCase();
    const controller = new AbortController(); stopUpload = controller; busy = true; lastFrame = frame; render();
    status('正在申请直传票据…');
    try {
      const reply = await rpc(frame, true);
      const grant = reply.response;
      if (uploadId(grant?.transferId)) {
        upload = {id:grant.transferId, size:String(file.size), expected:checksum, state:'READY'};
        preparation = application = undefined; showPreview(null);
        schedule();
      }
      if (reply.code !== 'OK') { status(`${failure(reply)}${reply.outcomeUnknown ? ' 未重发申请；如已取得传输 ID，可查询原上传。' : ''}`); return; }
      if (controller.signal.aborted || epoch !== token || !usable()) { status('已离开原节点或取消；未发送文件，可查询原上传。'); return; }
      const url = grantUrl(grant, mode);
      delete grant.httpsUrl; delete grant.directOrigin;
      status(autoApply ? '正在直传发行包，节点确认收齐后自动更新。' : '正在直传发行包；本次只上传，不自动应用。');
      let http;
      try { http = await sendArchive(url, file, controller.signal); }
      catch {
        status(controller.signal.aborted ? '已停止浏览器直传；请核对节点是否收齐。' : '浏览器直传失败或回执丢失，请检查浏览器的证书信任和网络，再查询原上传；未自动重试。');
        return;
      }
      if (autoApply && http >= 200 && http < 300 && !controller.signal.aborted && token === epoch && usable()) {
        directUpdate = {upload, step:'received', applied:[], restarted:false};
      }
      status(http >= 200 && http < 300 ? '浏览器收到上传回执，正在核对节点是否收齐。' : `直传返回 HTTP ${http}；请查询原上传状态，未自动重试。`);
    } catch (error) { status(error.message); }
    finally {
      busy = false; stopUpload = undefined;
      render(); if (usable()) void check();
    }
  }

  async function checkUpload(record) {
    const frame = request(UPLOAD, {transferId:record.id});
    const reply = await rpc(frame);
    if (upload !== record) return;
    if (reply.code !== 'OK') throw new Error(failure(reply));
    const transfer = reply.response?.transfer;
    const next = state(transfer?.state), sha256 = reply.response?.archiveSha256;
    if (transfer?.transferId !== record.id || !['READY','IN_PROGRESS','COMPLETE','FAILED','EXPIRED','OUTCOME_UNKNOWN'].includes(next)) {
      throw new Error('上传回执不属于原传输，或传输状态无效。');
    }
    if (next === 'COMPLETE' && (!digest(sha256) || (record.size && transfer.bytesTransferred !== record.size) ||
        (record.expected && record.expected !== sha256))) {
      record.state = 'FAILED';
      record.problem = '节点的归档大小或摘要与原上传不匹配；未提交更新。';
      throw new Error(record.problem);
    }
    record.state = next; record.sha256 = sha256; record.progress = progressText(transfer);
    record.problem = transfer.error;
    if (next === 'COMPLETE' && !preparation) status(directUpdate ? '节点已收齐发行包，正在准备更新。' : '节点已收齐发行包，未在此操作中提交更新。');
  }

  function takeTask(record, response) {
    const result = verifyTask(record, response);
    const next = state(result.state);
    record.taskId = result.taskId; record.requestId = result.requestId;
    const previous = record.state;
    let previewProblem = '';
    if (record.action === 'package.prepare' && next === 'SUCCEEDED') {
      // 先落下原任务状态，旧预览缺少签名字段时仍可按编号查看/对账；
      // 但 viewPreview 不会返回可应用的预览，canApply/submit 仍会拒绝。
      record.state = next;
      const viewed = viewPreview(result, record.upload, policy);
      if (viewed.preview) {
        showPreview(viewed.preview, directUpdate ? null : '可在分步维护中手动选择要应用的组件。');
      } else {
        showPreview(null);
        previewProblem = viewed.problem;
      }
    }
    if (record.action === 'package.apply' && taskDone(next)) {
      const output = result.output;
      if (output && (!Array.isArray(output.applied) || output.applied.some((id) => typeof id !== 'string' || (record.componentIds && !record.componentIds.includes(id))) || (output.archiveSha256 && record.sha256 && output.archiveSha256 !== record.sha256))) {
        throw new Error('应用任务结果与原选择不匹配；请查询原任务。');
      }
      const unchangedAgent = output?.alreadyCurrent === true && output.agentRestarted === false && output.applied?.length === 0 &&
        (!record.componentIds || (record.componentIds.length === 1 && record.componentIds[0] === AGENT));
      if (next === 'SUCCEEDED' && (!output || (!unchangedAgent && record.componentIds && (record.componentIds.length !== output.applied.length || new Set(output.applied).size !== output.applied.length)))) {
        throw new Error('应用任务没有确认完整的原选择；请查询原任务。');
      }
      record.result = output;
      if (next === 'SUCCEEDED' && previous !== 'SUCCEEDED') {
        status('已确认原应用任务成功，未重发维护操作。');
        if (usable()) void refreshCapabilities();
      }
    }
    record.state = next;
    record.problem = [result.error, previewProblem, next === 'OUTCOME_UNKNOWN' && '原任务还没有确定结果；客户端不会重新提交。'].filter(Boolean).join(' ');
  }

  async function checkTask(record) {
    const frame = taskLookup(record);
    const reply = await rpc(frame);
    if (reply.code !== 'OK') throw new Error(failure(reply));
    try { takeTask(record, reply.response); }
    catch (error) { record.problem = error.message; throw error; }
  }

  async function check(manual = false) {
    if (!usable() || reading || (busy && !stopUpload)) return;
    const token = epoch;
    reading = true; render();
    if (manual) lastFrame = application ? taskLookup(application) : preparation ? taskLookup(preparation) : upload ? request(UPLOAD, {transferId:upload.id}) : lastFrame;
    const problems = [];
    try {
      // 某个暂存包过期或查询失败，不能阻挡已提交的持久应用任务查询。
      for (const [record, lookup, eligible] of [[upload, checkUpload, upload && (manual || !uploadDone(upload.state))],
        [preparation, checkTask, preparation && (manual || pending(preparation))],
        [application, checkTask, application && (manual || pending(application))]]) {
        if (!usable() || token !== epoch) return;
        if (eligible) {
          try { await lookup(record); }
          catch (error) { problems.push(error.message); }
        }
      }
      retryAt = problems.length ? Date.now() + 4000 : 0;
      if (problems.length && token === epoch) status(`${problems.join(' ')} 客户端只查询原记录，不会重发维护操作。`);
    } finally { reading = false; render(); advanceDirectUpdate(); schedule(); }
  }

  function advanceDirectUpdate() {
    const flow = directUpdate;
    if (!flow || !usable() || !policy || busy || rawBusy() || upload !== flow.upload) return;
    const finish = (message) => {
      directUpdate = undefined;
      const prior = flow.applied.length ? ` 已完成：${flow.applied.join('、')}。` : '';
      status(message + prior);
      render();
    };
    const prepare = (step) => {
      flow.step = step;
      showPreview(null);
      void submit(PREPARE, request(PREPARE, {requestId:newRequestId(), uploadId:upload.id}));
    };
    if (flow.step === 'received') {
      if (!uploadAllowed()) return finish('节点签名能力当前不可确认；未提交预览。');
      if (upload.state === 'COMPLETE') prepare('first-plan');
      else if (uploadDone(upload.state)) finish('归档未成功封存；未更新。');
      return;
    }
    if (flow.step === 'first-plan' || flow.step === 'plugin-plan') {
      if (pending(preparation)) return;
      if (preparation?.state !== 'SUCCEEDED' || !canUsePreview(preview, policy)) {
        finish('包核验未通过，未应用当前阶段。');
        return;
      }
      const next = directSelection(preview, flow.step === 'plugin-plan');
      flow.skipped = next.skipped;
      if (!next.ids.length) {
        finish(next.skipped.length ? `未应用：${next.skipped.map((row) => `${row.id}（${row.problem || '不可应用'}）`).join('、')}。` : '包中没有可更新的节点组件。');
        return;
      }
      try {
        const frame = applyFrame(preview, next.ids);
        flow.step = next.continueWithPlugins ? 'agent-then-plugins' : 'last-apply';
        void submit(APPLY, frame);
      } catch (error) { finish(error.message); }
      return;
    }
    if (pending(application)) return;
    if (application?.state !== 'SUCCEEDED') {
      finish('更新未完成；请查看原任务，不会自动重发。');
      return;
    }
    flow.applied.push(...application.result.applied);
    flow.restarted ||= application.result.agentRestarted === true;
    if (flow.step === 'agent-then-plugins') {
      prepare('plugin-plan');
    } else {
      const skipped = flow.skipped?.map((row) => `${row.id}（${row.problem || '不可应用'}）`).join('、');
      const done = flow.applied.length ? (flow.restarted ? '更新完成，Agent 已重新连接。' : '更新完成。') : '已是当前构建。';
      finish(skipped ? `${done} 未应用：${skipped}。` : done);
    }
  }

  async function submit(method, frame) {
    if (!usable() || busy || rawBusy()) return;
    const input = JSON.parse(frame.message);
    if (!uploadAllowed() || (method === APPLY && (!canUsePreview(preview, policy) || (input.componentIds?.includes(AGENT) && !coreAllowed())))) {
      status('当前节点的签名能力或原预览不可用；未提交任何变更。');
      return;
    }
    const record = {action:nameOfAction(method), requestId:input.requestId, state:'WAITING',
      ...(method === PREPARE ? {upload:{id:upload.id, sha256:upload.sha256}} : {sha256:input.archiveSha256, componentIds:input.componentIds})};
    if (method === PREPARE) preparation = record;
    else { application = record; selected.clear(); }
    busy = true; lastFrame = frame; render();
    status(method === PREPARE ? '正在核验归档和组件兼容性。' : '正在应用组件。若 Agent 重启断线，重连只查询本次任务，不会重发。');
    try {
      const reply = await rpc(frame);
      if (reply.code === 'OK') takeTask(record, reply.response);
      else {
        record.problem = failure(reply);
        if (!reply.outcomeUnknown) record.state = 'FAILED';
        else record.problem += ' 提交回执不确定；按原提交键查询，不重发。';
      }
    } catch (error) { record.problem = error.message; }
    finally { busy = false; render(); schedule(); }
  }

  function schedule() {
    if (timer || reading || !usable() || (busy && !stopUpload) || !(directUpdate || upload && !uploadDone(upload.state) || pending(preparation) || pending(application))) return;
    const interval = [preparation, application].some((record) => record?.state === 'OUTCOME_UNKNOWN') ? 5000 : 1200;
    timer = setTimeout(() => { timer = 0; void check(); }, Math.max(interval, retryAt - Date.now()));
  }

  async function recoverTask() {
    if (!usable() || busy || reading || lockNew()) return;
    const id = parts['lookup-id'].value.trim();
    if (!taskId(id)) return;
    const token = epoch;
    busy = true; render();
    lastFrame = request(GET_TASK, {taskId:id});
    try {
      const reply = await rpc(lastFrame);
      if (token !== epoch || !usable()) return;
      if (reply.code !== 'OK') throw new Error(failure(reply));
      const {action, pluginId} = reply.response ?? {};
      if (pluginId !== OWNER || !['package.prepare','package.apply'].includes(action)) throw new Error('该任务不是当前节点的包维护任务。');
      const record = {taskId:id, action};
      takeTask(record, reply.response);
      if (action === 'package.apply') application = record;
      else { upload = undefined; preparation = record; if (record.state !== 'SUCCEEDED') showPreview(null); }
    } catch (error) { status(error.message); }
    finally { busy = false; render(); schedule(); }
  }

  parts.refresh.addEventListener('click', () => { lastFrame = request(POLICY, {}); void loadPolicy(); });
  parts.file.addEventListener('change', render);
  parts.upload.addEventListener('click', () => void startUpload(undefined, true));
  parts['upload-only'].addEventListener('click', () => void startUpload());
  parts.cancel.addEventListener('click', () => { stopUpload?.abort(); render(); });
  parts.recheck.addEventListener('click', () => void check(true));
  parts['lookup-id'].addEventListener('input', render);
  parts['lookup-upload'].addEventListener('click', () => {
    const id = parts['lookup-id'].value.trim();
    if (!usable() || busy || reading || lockNew() || !uploadId(id)) return;
    upload = {id}; preparation = application = undefined; showPreview(null); void check(true);
  });
  parts['lookup-task'].addEventListener('click', () => void recoverTask());
  parts.prepare.addEventListener('click', () => {
    if (parts.prepare.disabled) return;
    void submit(PREPARE, request(PREPARE, {requestId:newRequestId(), uploadId:upload.id}));
  });
  parts.apply.addEventListener('click', () => {
    if (parts.apply.disabled) return;
    try {
      const frame = applyFrame(preview, selected);
      const ids = JSON.parse(frame.message).componentIds;
      const note = ids.includes(AGENT) ? 'Agent 本体会重启，管理连接可能暂时断开。' : '只会应用这些插件，不会同时更新 Agent 本体或未选组件。';
      if (window.confirm(`应用到「${targetName}」？\n${ids.join('、')}\n${note}`)) void submit(APPLY, frame);
    } catch (error) { status(error.message); }
  });
  parts.inspect.addEventListener('click', () => { if (lastFrame) inspect(lastFrame); });
  pane.addEventListener('toggle', () => { if (pane.open && !policy) void loadPolicy(false); });
  render();
  return {
    update(next) {
      const recovered = !usable();
      const nextBoot = next?.node?.bootId;
      const newBoot = Boolean(boot && nextBoot && boot !== nextBoot);
      if (newBoot || (snapshot?.connected && !next?.connected)) ++epoch;
      snapshot = next; active = true;
      if (nextBoot) boot = nextBoot;
      if (!usable() || newBoot) {
        if (!usable()) stopUpload?.abort();
        if (newBoot) { policy = undefined; stopUpload?.abort(); }
        clearTimeout(timer); timer = 0;
      }
      if (usable() && pane.open && (recovered || newBoot) && !policy) void loadPolicy(false);
      render(); schedule();
    },
    deactivate() { active = false; ++epoch; clearTimeout(timer); timer = 0; stopUpload?.abort(); render(); },
    render,
    canDirect:() => usable() && uploadAllowed() && !busy && !reading && !rawBusy() && !lockNew() && Boolean(parts.file.files.length),
    canAdvanced:() => !busy && !lockNew(),
    direct(frame) { void startUpload(frame); },
    trackAdvanced(frame, reply) {
      if (![BEGIN, PREPARE, APPLY].includes(frame.method) || (reply.code !== 'OK' && !reply.outcomeUnknown)) return;
      let body;
      try { body = JSON.parse(frame.message); } catch { return; }
      const requestId = body?.requestId ?? body?.request_id;
      if (typeof requestId !== 'string' || !requestId) return;
      lastFrame = frame;
      if (frame.method === BEGIN) {
        const id = reply.response?.transferId;
        if (uploadId(id)) {
          upload = {id, size:String(body.size), expected:(body.archiveSha256 ?? body.archive_sha256)?.toLowerCase(), state:'READY'};
          preparation = application = undefined; showPreview(null);
          status('已取得原传输 ID，但高级普通回执不显示票据，也未上传。可用“用原始请求直传所选包”继续同一个未消费请求。');
        }
      } else {
        const id = body.uploadId ?? body.upload_id;
        const record = {requestId, action:nameOfAction(frame.method), state:'WAITING'};
        if (frame.method === PREPARE) {
          if (upload?.id === id && upload.sha256) record.upload = {id, sha256:upload.sha256};
          preparation = record; showPreview(null);
        } else {
          record.sha256 = body.archiveSha256 ?? body.archive_sha256;
          record.componentIds = body.componentIds ?? body.component_ids;
          application = record; selected.clear();
        }
        try {
          if (reply.code === 'OK') takeTask(record, reply.response);
          else record.problem = `${failure(reply)} 按原提交键查询，不重发。`;
        } catch (error) { record.problem = error.message; }
      }
      render(); schedule();
    },
  };
}
