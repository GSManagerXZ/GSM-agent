import {GET_TASK, request, terminalTask, terminalTransfer} from './file-protocol.mjs';

const service = '/gsm.agent.v1.PackageService/';
export const POLICY = `${service}GetPolicy`;
export const BEGIN = `${service}BeginUpload`;
export const UPLOAD = `${service}GetUpload`;
export const PREPARE = `${service}Prepare`;
export const APPLY = `${service}Apply`;
export const OWNER = '@package-maintenance';
export const AGENT = 'gsm-agent';
export const isMutation = (method) => [BEGIN, PREPARE, APPLY].includes(method);
export const digest = (value) => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);
export const uploadId = (value) => typeof value === 'string' && /^[a-f0-9]{32}$/.test(value);
export const taskId = (value) => typeof value === 'string' && /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(value);
export const state = (value) => typeof value === 'string' ? value.replace(/^(TASK|TRANSFER)_STATE_/, '') : '';
export const taskDone = (value) => terminalTask(state(value));
export const uploadDone = (value) => terminalTransfer(state(value));
export const newRequestId = () => `package-${crypto.randomUUID()}`;
export const nameOfAction = (method) => method === PREPARE ? 'package.prepare' : 'package.apply';

export function beginFrame(file, policy, sha256, requestId = newRequestId()) {
  const size = file?.size;
  const maximum = policy?.maxArchiveBytes;
  if (!Number.isSafeInteger(size) || size < 1) throw new Error('请选择非空的发行包。');
  if (typeof maximum !== 'string' || !/^\d{1,20}$/.test(maximum) || BigInt(size) > BigInt(maximum)) throw new Error('发行包超过节点允许的大小，或节点未提供有效上限。');
  const checksum = sha256.trim().toLowerCase();
  if (checksum && !digest(checksum)) throw new Error('SHA-256 必须是 64 位十六进制字符，留空由节点计算。');
  return request(BEGIN, {requestId, size:String(size), ...(checksum && {archiveSha256:checksum})});
}

export function grantUrl(grant, allowHttp) {
  const {httpsUrl:raw, directOrigin:origin, transferId:id} = grant ?? {};
  try {
    if (!uploadId(id) || typeof raw !== 'string' || typeof origin !== 'string') throw new Error();
    const url = new URL(raw);
    const expected = new URL(origin);
    if (expected.origin !== url.origin || expected.pathname !== '/' || expected.username || expected.password || expected.search || expected.hash ||
        url.protocol !== (allowHttp ? 'http:' : 'https:') || url.username || url.password || url.hash || url.search ||
        !new RegExp(`^/gsm/package-upload/${id}/[a-f0-9]{32}$`).test(url.pathname)) throw new Error();
    return url.href;
  } catch { throw new Error('节点未提供与已鉴权端点和传输 ID 匹配的包直传票据；未上传文件。'); }
}

export async function sendArchive(url, file, signal, transport = fetch) {
  // File 由浏览器自行流式读取，保留 Content-Length；不读取整个包，不使用本地中转或请求凭据。
  const response = await transport(url, {method:'PUT', body:file, signal, mode:'cors', credentials:'omit', redirect:'error', cache:'no-store', referrerPolicy:'no-referrer'});
  void response.body?.cancel().catch(() => {});
  return response.status;
}

export function taskLookup(record) {
  return request(GET_TASK, record.taskId ? {taskId:record.taskId} : {submissionKey:{pluginId:OWNER, action:record.action, requestId:record.requestId}});
}

export function verifyTask(record, result) {
  if (!taskId(result?.taskId) || (record.taskId && record.taskId !== result.taskId) || result.pluginId !== OWNER ||
      result.action !== record.action || (record.requestId && result.requestId !== record.requestId) || !['QUEUED','RUNNING','SUCCEEDED','FAILED','CANCELLED','OUTCOME_UNKNOWN'].includes(state(result.state))) {
    throw new Error('任务回执与原节点的包维护请求不匹配；未采用此结果。');
  }
  return result;
}

export function signingPolicy(policy) {
  const value = policy?.pluginSigning;
  if (value?.version !== 1 || !digest(value.trustedKeyId)) return null;
  return {...value, allowUnsigned:value.allowUnsigned === true && value.unsignedLocked !== true};
}

export function canUsePreview(value, policy) {
  const signing = signingPolicy(policy);
  return Boolean(signing && ((value?.signatureStatus === 'verified' && value.publisherKeyId === signing.trustedKeyId) ||
    (value?.signatureStatus === 'absent' && !value.publisherKeyId && signing.allowUnsigned)));
}

export function parsePreview(result, upload, policy) {
  if (state(result.state) !== 'SUCCEEDED') return null;
  const value = result.output;
  if (!uploadId(value?.uploadId) || !digest(value.archiveSha256) || !Array.isArray(value.components) ||
      (upload && (upload.id !== value.uploadId || upload.sha256 !== value.archiveSha256))) {
    throw new Error('包预览回执与原上传不匹配。');
  }
  if (signingPolicy(policy) && !canUsePreview(value, policy)) {
    throw new Error('包预览缺少当前节点认可的签名判定；不可应用，可重新预览。');
  }
  const ids = new Set();
  for (const row of value.components) {
    if (typeof row?.id !== 'string' || !/^[a-zA-Z0-9_.:-]{1,128}$/.test(row.id) || ids.has(row.id) || typeof row.kind !== 'string' || typeof row.version !== 'string' || typeof row.selectable !== 'boolean') {
      throw new Error('包预览组件列表无效。');
    }
    ids.add(row.id);
  }
  const components = value.signatureStatus === 'absent'
    ? value.components.map((row) => row.kind === 'plugin' ? row : {...row, selectable:false})
    : value.components;
  return {...value, components, taskId:result.taskId};
}

/**
 * 查看原任务时的只读预览：保留原任务状态展示，但预览不可用时返回 null/problem，
 * 不改变 parsePreview 的验签判定，也不让调用方取得可应用的预览。
 */
export function viewPreview(result, upload, policy) {
  try {
    return {preview:parsePreview(result, upload, policy), problem:''};
  } catch (error) {
    return {preview:null, problem:error instanceof Error ? error.message : String(error)};
  }
}

export function toggleComponent(selected, component, checked) {
  const next = new Set(selected);
  if (!checked) { next.delete(component.id); return next; }
  if (!component.selectable || !['agent','plugin'].includes(component.kind) || (component.id === AGENT) !== (component.kind === 'agent')) return next;
  if (component.id === AGENT) next.clear();
  else next.delete(AGENT);
  next.add(component.id);
  return next;
}

// 完整包先处理 Agent，再用同一已封存归档在新框架上重新核对插件。
export function directSelection(preview, afterAgent = false) {
  const hasAgent = preview.components.some((row) => row.id === AGENT && row.kind === 'agent');
  const available = preview.components.filter((row) => toggleComponent([], row, true).has(row.id));
  if (!afterAgent && available.some((row) => row.id === AGENT)) {
    return {ids:[AGENT], continueWithPlugins:preview.components.some((row) => row.kind === 'plugin'), skipped:[]};
  }
  return {
    ids:available.filter((row) => row.kind === 'plugin').map((row) => row.id),
    continueWithPlugins:false,
    skipped:preview.components.filter((row) => !row.selectable && (row.kind === 'plugin' || (!afterAgent && hasAgent && row.id === AGENT))),
  };
}

export function applyFrame(preview, selected, requestId = newRequestId()) {
  const componentIds = [...selected].sort();
  if (!taskId(preview?.taskId) || !digest(preview.archiveSha256) || !componentIds.length || componentIds.length > 64 || (componentIds.includes(AGENT) && componentIds.length !== 1) ||
      !componentIds.every((id) => preview.components.some((row) => row.id === id && toggleComponent([], row, true).has(id)))) {
    throw new Error('请先核对预览并选择允许应用的组件；Agent 本体只能单独更新。');
  }
  return request(APPLY, {requestId, preparationTaskId:preview.taskId, archiveSha256:preview.archiveSha256, componentIds});
}
