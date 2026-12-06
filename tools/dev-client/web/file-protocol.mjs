export const PLUGIN = 'file.manager';
export const INVOKE = '/gsm.agent.v1.PluginService/Invoke';
export const CREATE = '/gsm.agent.v1.FileTransferService/CreateTransfer';
export const TRANSFER_STATUS = '/gsm.agent.v1.FileTransferService/GetTransferStatus';
export const GET_TASK = '/gsm.agent.v1.TaskService/GetTask';
export const CANCEL_TASK = '/gsm.agent.v1.TaskService/CancelTask';
export const OFFLINE_SUBMIT = 'file.offline.submit';
export const OFFLINE_TASK = 'file.offline.download';
export const PAGE_SIZE = 100;
const U64_MAX = (1n << 64n) - 1n;
const units = new Map([['B/s', 1n], ['KiB/s', 1024n], ['MiB/s', 1048576n]]);

export function rateBytes(text, unit) {
  const value = text.trim();
  if (!value) return undefined;
  const match = /^(\d+)(?:\.(\d+))?$/.exec(value);
  if (!match || value.length > 64 || !units.has(unit)) throw new Error('限速必须是非负十进制数，换算后须为整数 B/s。');
  const fraction = match[2] || '';
  const denominator = 10n ** BigInt(fraction.length);
  const numerator = BigInt(match[1] + fraction) * units.get(unit);
  if (numerator % denominator !== 0n) throw new Error('选择的数值无法精确换算为整数 B/s。');
  const bytes = numerator / denominator;
  if (bytes > U64_MAX) throw new Error('限速超出 uint64 范围。');
  return String(bytes);
}

export function request(method, input) {
  return { method, message:JSON.stringify(input, null, 2), metadata:'{}', deadlineMs:10000 };
}

export function invocation(action, input, requestId = `r-${crypto.randomUUID()}`) {
  return request(INVOKE, {requestId, pluginId:PLUGIN, action, input});
}

export function safeDraft(frame) {
  if (frame.method !== INVOKE) return frame;
  let message;
  try { message = JSON.parse(frame.message); }
  catch {
    return frame.message.includes(OFFLINE_SUBMIT) ? {...frame, message:'{}', metadata:'{}'} : frame;
  }
  if (message?.action !== OFFLINE_SUBMIT) return frame;
  if (message.input && typeof message.input === 'object') delete message.input.url;
  return {...frame, message:JSON.stringify(message, null, 2), metadata:'{}'};
}

export function ticketUrl(raw, allowHttp = false) {
  if (typeof raw !== 'string' || raw.includes('[已隐藏]')) throw new Error('节点未返回有效文件传输票据。');
  let url;
  try { url = new URL(raw); } catch { throw new Error('节点返回的传输地址无法解析。'); }
  const validScheme = url.protocol === 'https:' || (allowHttp && url.protocol === 'http:');
  if (!validScheme || url.username || url.password || url.hash || url.search || !/^\/gsm\/file-transfer\/[a-f0-9]{32}\/[a-f0-9]{32}$/.test(url.pathname)) throw new Error('节点没有提供符合当前连接模式的文件传输票据；不会自动降级为 HTTP。');
  return url.href;
}

export function httpSource(raw) {
  try {
    const url = new URL(raw);
    return url.protocol === 'https:' || url.protocol === 'http:';
  } catch { return false; }
}

export function joinPath(directory, name) {
  if (!directory) return name;
  const windows = /^(?:[a-z]:|\\\\|\/\/)/i.test(directory);
  const endsWithSeparator = windows ? /[\\/]$/.test(directory) : directory.endsWith('/');
  return (endsWithSeparator ? directory : directory + (windows && !directory.includes('/') ? '\\' : '/')) + name;
}

export function baseName(path) {
  return path.replace(/^(?:[a-z]:[\\/]|\\\\|\/\/)/i, '').split(/^(?:[a-z]:|\\\\|\/\/)/i.test(path) ? /[\\/]/ : '/').filter(Boolean).at(-1) || 'download';
}

export function parentPath(path) {
  if (!path || path === '/') return undefined;
  const drive = /^[a-z]:([\\/])/i.exec(path);
  const unc = /^(?:\\\\|\/\/)[^\\/]+[\\/][^\\/]+/i.exec(path);
  const root = unc?.[0] || (drive ? path.slice(0, 3) : path.startsWith('/') ? '/' : '');
  const windows = Boolean(unc || drive);
  const clean = path.replace(windows ? /[\\/]+$/ : /\/+$/, '');
  if (clean.length <= root.replace(/[\\/]$/, '').length) return undefined;
  const split = Math.max(clean.lastIndexOf('/'), windows ? clean.lastIndexOf('\\') : -1);
  return split < root.length ? root || undefined : clean.slice(0, split);
}

export function editedText(original, editorValue) {
  const normalized = original.replace(/\r\n?/g, '\n');
  if (normalized === editorValue) return original;
  if (original.includes('\r\n') && !/[\r\n]/.test(original.replaceAll('\r\n', ''))) return editorValue.replaceAll('\n', '\r\n');
  if (original.includes('\r') && !original.includes('\n')) return editorValue.replaceAll('\n', '\r');
  return editorValue;
}

export const terminalTask = (state) => ['SUCCEEDED','FAILED','CANCELLED','OUTCOME_UNKNOWN'].includes(String(state).replace(/^TASK_STATE_/, ''));
export const terminalTransfer = (state) => ['COMPLETE','FAILED','EXPIRED','OUTCOME_UNKNOWN'].includes(String(state).replace(/^TRANSFER_STATE_/, ''));

export function progressText(progress) {
  if (!progress) return '';
  const count = String(progress.bytesTransferred ?? '0');
  const total = progress.totalBytes ?? progress.totalSize;
  const speed = progress.bytesPerSecond;
  const percent = /^\d+$/.test(count) && /^\d+$/.test(String(total)) && BigInt(total) > 0n
    ? ` · ${BigInt(count) * 100n / BigInt(total)}%` : '';
  return `${count} B${total == null ? ' · 总量未知' : ` / ${total} B`}${percent}${speed == null ? '' : ` · ${speed} B/s`}`;
}
