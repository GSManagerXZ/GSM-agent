const service = '/gsm.agent.v1.PluginManagementService/';
export const GET_CONFIG = service + 'GetPluginConfig';
export const SAVE_CONFIG = service + 'SavePluginConfig';
export const isConfigMethod = (method) => method === GET_CONFIG || method === SAVE_CONFIG;
const number = /^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$/;
const byteLimit = 256 * 1024;

// 只提取顶层值的原文区间；从不把配置对象转换成 JavaScript 数值或对象。
export function objectFields(text) {
  const token = /[ \t\r\n]*(?:([{}\[\]:,])|("(?:[^"\\\u0000-\u001f]|\\(?:["\\/bfnrt]|u[\da-fA-F]{4}))*")|(-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?|true|false|null))/y;
  const next = () => {
    const part = token.exec(text);
    if (!part) throw new Error();
    const raw = part[1] || part[2] || part[3];
    return {raw, start:token.lastIndex - raw.length, end:token.lastIndex, string:Boolean(part[2])};
  };
  const expect = (raw) => { if (next().raw !== raw) throw new Error(); };
  try {
    expect('{');
    const fields = new Map();
    let keyToken = next();
    if (keyToken.raw === '}') return /^[ \t\r\n]*$/.test(text.slice(keyToken.end)) ? fields : null;
    while (true) {
      if (!keyToken.string) return null;
      const key = JSON.parse(keyToken.raw);
      if (fields.has(key)) return null;
      expect(':');
      const value = next();
      let end = value.end;
      if (value.raw === '{' || value.raw === '[') {
        let depth = 1;
        while (depth) {
          const part = next();
          if (part.raw === '{' || part.raw === '[') depth++;
          if (part.raw === '}' || part.raw === ']') depth--;
          end = part.end;
        }
      }
      const jsonValue = text.slice(value.start, end);
      JSON.parse(jsonValue);
      fields.set(key, {start:value.start, end, jsonValue});
      const separator = next();
      if (separator.raw === '}') return /^[ \t\r\n]*$/.test(text.slice(separator.end)) ? fields : null;
      if (separator.raw !== ',') return null;
      keyToken = next();
    }
  } catch { return null; }
}

export function responseFields(config) {
  if (!config.formAvailable) return null;
  const spans = objectFields(config.jsonText);
  const fields = config.fields ?? [];
  // Protobuf JSON 可能省略空字符串键；只有区间与节点字段对应时才显示表单。
  if (!spans || !Array.isArray(fields) || spans.size !== fields.length ||
      new Set(fields.map(({key}) => key ?? '')).size !== spans.size ||
      fields.some(({key, jsonValue}) => spans.get(key ?? '')?.jsonValue !== jsonValue)) return null;
  return spans;
}

export function replaceConfigFields(text, fields, changes) {
  let cursor = 0;
  let result = '';
  for (const [key, {start, end}] of fields) {
    if (!changes.has(key)) continue;
    result += text.slice(cursor, start) + changes.get(key);
    cursor = end;
  }
  const missing = [...changes].filter(([key]) => !fields.has(key));
  if (!missing.length) return result + text.slice(cursor);
  const close = text.lastIndexOf('}');
  return result + text.slice(cursor, close) + (fields.size ? ',' : '') + '\n  ' +
    missing.map(([key, value]) => `${JSON.stringify(key)}: ${value}`).join(',\n  ') + '\n' + text.slice(close);
}

export function configValue(kind, value, label) {
  if (kind === 'string') return JSON.stringify(value);
  if (kind === 'boolean') return String(value);
  if (kind === 'limit') {
    if (!/^(?:0|[1-9][0-9]*)$/.test(value)) throw new Error(`「${label}」须为非负整数，0 表示不限。`);
    return value;
  }
  if (kind === 'number' && !number.test(value)) throw new Error(`「${label}」须为有效的 JSON 数字。`);
  try { JSON.parse(value); } catch { throw new Error(`「${label}」不是有效的 JSON 值。`); }
  return value;
}

export function configError(text, raw) {
  if (new TextEncoder().encode(text).length > byteLimit) return '配置超过 256 KiB；请缩小后再保存。';
  if (raw) {
    try { JSON.parse(text); } catch { return '配置不是有效的 JSON；请修正后再保存。'; }
  }
  return '';
}

export const plaintextConfigWarning = '当前节点使用明文 HTTP/2，配置内容不会加密传输；请仅在可信网络或加密隧道内继续。';
