import {configError, configValue, objectFields, plaintextConfigWarning, replaceConfigFields, responseFields} from './plugin-config.mjs';

const knownFields = {
  'demo.identity': [['label', '节点标签', 'string']],
  'process.native': [
    ['instanceLogLimitMiB', '单实例日志上限（MiB）', 'limit', '6'],
    ['nodeLogLimitMiB', '节点日志总上限（MiB）', 'limit', '512'],
  ],
  'process.docker': [['socketPath', 'Docker 套接字路径', 'string']],
};
const modes = {
  PLUGIN_CONFIG_MODE_IN_PLACE: ['保存并重载', '当前 Worker 会原位应用配置，不替换 Worker。'],
  PLUGIN_CONFIG_MODE_RESTART_WORKER: ['保存并重载', '节点会停止并重新启动此插件的 Worker；插件可能暂不可用。'],
  PLUGIN_CONFIG_MODE_SAVE_ONLY: ['保存', '插件已禁用：只保存配置，不启动 Worker。'],
};
const successes = {
  PLUGIN_CONFIG_OUTCOME_RELOADED: '配置已保存并重载。',
  PLUGIN_CONFIG_OUTCOME_SAVED: '配置已保存，插件未启用。',
  PLUGIN_CONFIG_OUTCOME_UNCHANGED: '配置未变更。',
};

export function pluginConfigEditor({root, request, add, action, refresh}) {
  let current, snapshot;
  const live = (editor) => current === editor && root.isConnected && snapshot?.connected;
  const close = () => {
    if (!current) return;
    // 请求尚未返回时也释放编辑器中的原文与控件值。
    for (const input of current.box.querySelectorAll('textarea,input')) input.value = '';
    current.fields.replaceChildren();
    current.reviewPane.replaceChildren();
    current.config = current.read = undefined;
    current.box.replaceChildren();
    current.box.remove();
    current = undefined;
  };
  const update = (next) => {
    snapshot = next;
    if (current) current.warning.hidden = !next?.fileTransferHttp;
  };

  function installDraft(editor, text, spans) {
    const {fields, controls, id} = editor;
    fields.replaceChildren();
    editor.raw = !spans;
    if (!spans) {
      const label = add(fields, 'label', '原始 JSON');
      const input = add(label, 'textarea', '');
      input.rows = 10;
      input.spellcheck = false;
      input.autocomplete = 'off';
      input.value = text;
      const baseline = input.value;
      editor.read = () => input.value === baseline ? text : input.value;
    } else {
      const preferred = Object.hasOwn(knownFields, id) ? knownFields[id] : [];
      const definitions = [...preferred, ...[...spans.keys()].filter((key) => !preferred.some(([k]) => k === key)).map((key) => [key, key || '空字段名'])];
      const checks = [];
      for (const [key, name, preferredKind, fallback] of definitions) {
        const raw = spans.get(key)?.jsonValue;
        const inferred = raw === undefined ? preferredKind : raw[0] === '"' ? 'string' : /^(true|false)$/.test(raw) ? 'boolean' : /^-?[0-9]/.test(raw) ? 'number' : 'json';
        const kind = preferredKind === 'limit' && inferred === 'number' ? 'limit' : inferred;
        const label = add(fields, 'label', name);
        const input = add(label, kind === 'json' || kind === 'string' ? 'textarea' : 'input', '');
        input.autocomplete = 'off';
        input.spellcheck = false;
        if (kind === 'boolean') { input.type = 'checkbox'; input.checked = raw === 'true'; }
        else if (kind === 'json' || kind === 'string') {
          input.rows = kind === 'json' ? 3 : 1;
          input.value = kind === 'string' && raw !== undefined ? JSON.parse(raw) : (raw ?? '');
        } else {
          input.type = 'text';
          if (kind === 'limit') input.inputMode = 'numeric';
          input.value = raw ?? '';
        }
        if (fallback) {
          input.placeholder = fallback;
          add(label, 'span', `默认 ${fallback} MiB；0 不限。`).className = 'minor';
        } else if (kind === 'json') add(label, 'span', 'JSON 值').className = 'minor';
        const read = () => kind === 'boolean' ? input.checked : input.value;
        checks.push([key, name, kind, read(), read]);
      }
      if (!definitions.length) add(fields, 'p', '配置没有顶层字段，可在原始 JSON 中添加。').className = 'minor';
      editor.read = () => replaceConfigFields(text, spans, new Map(checks.flatMap(([key, name, kind, initial, read]) => {
        const value = read();
        return value === initial ? [] : [[key, configValue(kind, value, name)]];
      })));
    }
    controls.raw.setAttribute('aria-pressed', String(editor.raw));
    controls.form.setAttribute('aria-pressed', String(!editor.raw));
    controls.form.disabled = !editor.canForm;
  }

  function draft(editor) {
    try {
      const text = editor.read();
      const problem = configError(text, editor.raw);
      if (problem) throw new Error(problem);
      return text;
    } catch (error) { status(editor, error.message, true); return undefined; }
  }

  function status(editor, message, problem = false) {
    editor.status.textContent = message;
    editor.status.className = problem ? 'problem' : 'minor';
  }

  function busy(editor, waiting) {
    editor.waiting = waiting;
    editor.inputs.disabled = waiting;
    editor.save.disabled = waiting || !editor.config || editor.reviewRequired || !modes[editor.config.mode];
    editor.review.disabled = waiting;
    editor.review.hidden = Boolean(editor.config) && !editor.reviewRequired;
    editor.box.setAttribute('aria-busy', String(waiting));
  }

  function apply(editor, config) {
    editor.config = config;
    editor.reviewRequired = false;
    const spans = responseFields(config);
    editor.canForm = spans !== null;
    installDraft(editor, config.jsonText, spans);
    editor.tabs.hidden = !editor.canForm;
    editor.reviewPane.replaceChildren();
    editor.inputs.hidden = false;
    editor.save.hidden = false;
    const mode = modes[config.mode];
    editor.save.textContent = mode?.[0] || '保存';
    editor.mode.textContent = mode?.[1] || '节点返回了无法识别的保存方式；请更新调试客户端后重试。';
    if (!spans) editor.mode.textContent += ' 此配置无法用表单无损表示，已显示原始 JSON。';
  }

  async function get(editor) {
    const result = await request('GetPluginConfig', {pluginId:editor.id});
    if (!live(editor)) return undefined;
    const config = result.response;
    if (result.code === 'OK' && config?.pluginId === editor.id && typeof config.jsonText === 'string' && config.revision) return config;
    status(editor, result.code === 'UNIMPLEMENTED' ? '当前 Agent 不支持配置编辑。' : [
      `无法读取插件配置${result.code && result.code !== 'OK' ? `（${result.code}）` : ''}。`, result.reason, '请检查节点和插件状态后重试。'
    ].filter(Boolean).join(' '), true);
    return undefined;
  }

  async function load(editor, success = '') {
    if (!live(editor) || editor.waiting) return;
    busy(editor, true);
    editor.reviewPane.replaceChildren();
    status(editor, success ? `${success} 正在读取节点当前配置…` : '正在读取节点配置…');
    const config = await get(editor);
    if (!live(editor)) return;
    if (config && (!editor.config || success)) {
      apply(editor, config);
      status(editor, success || '');
    } else if (config) {
      const label = add(editor.reviewPane, 'label', '节点当前配置');
      const value = add(label, 'textarea', '');
      value.rows = 7;
      value.readOnly = true;
      value.spellcheck = false;
      value.value = config.jsonText;
      action(editor.reviewPane, '采用节点配置（放弃草稿）', () => {
        if (!live(editor) || editor.waiting) return;
        apply(editor, config);
        busy(editor, false);
        status(editor, '已载入节点当前配置。');
        editor.heading.focus();
      });
      status(editor, '已读取节点现值。草稿仍保留在上方；确认后可采用节点配置。');
    } else if (success) {
      status(editor, `${success} 但回读失败；保留已提交内容，请重新读取节点配置。`, true);
    }
    busy(editor, false);
  }

  async function save(editor) {
    if (!live(editor) || editor.waiting || editor.save.disabled) return;
    const jsonText = draft(editor);
    if (jsonText === undefined) return;
    busy(editor, true);
    status(editor, '正在等待保存回执…');
    const requestId = `config-${crypto.randomUUID()}`;
    const outcome = await request('SavePluginConfig', {requestId, pluginId:editor.id, expectedRevision:editor.config.revision, jsonText}, true);
    if (!live(editor)) return;
    const result = outcome.response;
    const matched = outcome.code === 'OK' && result?.requestId === requestId;
    const confirmed = matched && Object.hasOwn(successes, result.outcome);
    if (confirmed) {
      editor.reviewRequired = true;
      busy(editor, false);
      await load(editor, successes[result.outcome]);
      if (live(editor)) await refresh();
      return;
    }
    editor.reviewRequired = Boolean(outcome.outcomeUnknown || ['ABORTED', 'FAILED_PRECONDITION'].includes(outcome.code) ||
      (outcome.code === 'OK' && (!matched || result.outcome !== 'PLUGIN_CONFIG_OUTCOME_RESTORED')));
    const restored = matched && result.outcome === 'PLUGIN_CONFIG_OUTCOME_RESTORED';
    if (restored) {
      if (result.revision && result.installed?.enabled === (editor.config.mode !== 'PLUGIN_CONFIG_MODE_SAVE_ONLY')) {
        editor.config.revision = result.revision;
        if (result.installed?.workerGeneration && !result.installed?.generation) editor.reviewRequired = true;
      } else editor.reviewRequired = true;
    }
    const detail = matched ? result.message : outcome.reason;
    status(editor, [restored ? '本次配置未生效，节点已恢复旧配置。' : editor.reviewRequired ?
      '未确认保存成功；请读取节点当前配置后再处理。' : `未能保存配置${outcome.code ? `（${outcome.code}）` : ''}；请核对后重试。`,
      detail, '草稿已保留。'].filter(Boolean).join(' '), true);
    busy(editor, false);
  }

  function open(id, row, opener) {
    if (!root.isConnected || !snapshot?.connected) return;
    if (current?.id === id) { current.heading.focus(); return; }
    close();
    const box = add(row, 'section', ''); box.className = 'config-editor';
    const heading = add(box, 'h3', `编辑配置 · ${id}`); heading.tabIndex = -1;
    const warning = add(box, 'p', plaintextConfigWarning); warning.className = 'problem';
    const mode = add(box, 'p', ''); mode.className = 'minor';
    const inputs = add(box, 'fieldset', ''); inputs.hidden = true;
    const tabs = add(inputs, 'div', ''); tabs.className = 'switch config-modes';
    tabs.setAttribute('role', 'group'); tabs.setAttribute('aria-label', '配置编辑方式');
    const fields = add(inputs, 'div', ''); fields.className = 'config-fields';
    const feedback = add(box, 'p', ''); feedback.setAttribute('role', 'status');
    const buttons = add(box, 'div', ''); buttons.className = 'node-actions';
    const reviewPane = add(box, 'div', ''); reviewPane.className = 'config-review';
    const editor = current = {id, box, heading, warning, mode, inputs, tabs, fields, status:feedback, reviewPane};
    editor.controls = {
      form:action(tabs, '字段表单', () => {
        if (!editor.raw) return;
        const text = editor.read();
        const fields = objectFields(text);
        if (!fields) { status(editor, '此草稿无法无损表示为表单，请继续编辑原始 JSON。', true); return; }
        installDraft(editor, text, fields);
      }),
      raw:action(tabs, '原始 JSON', () => {
        if (editor.raw) return;
        const text = draft(editor);
        if (text !== undefined) installDraft(editor, text, null);
      }),
    };
    editor.save = action(buttons, '保存', () => void save(editor));
    editor.save.hidden = true; editor.save.className = 'primary';
    editor.review = action(buttons, '读取节点当前配置', () => void load(editor));
    action(buttons, '关闭', () => { close(); if (opener.isConnected) opener.focus(); });
    update(snapshot);
    heading.focus();
    void load(editor);
  }

  return {close, open, update, current:() => current};
}
