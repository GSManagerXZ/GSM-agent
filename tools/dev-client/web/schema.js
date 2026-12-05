const types = { string: '文本', boolean: '布尔值', integer: '整数', number: '数字', array: '数组', object: '对象', null: '空值' };
let nextField = 0;

export function element(tag, text) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  return node;
}

export function buildFields(container, schema) {
  container.replaceChildren();
  const spec = schema && typeof schema === 'object' ? schema : {};
  if (!spec.properties && spec.additionalProperties !== false) {
    return Object.keys(spec).length ? buildField(container, 'input', { title: '参数', type: 'object', ...spec }, true, {}) : () => ({});
  }
  return objectFields(container, spec, undefined);
}

function objectFields(container, schema, defaultValue) {
  const fields = Object.entries(schema.properties || {}).map(([key, spec]) => {
    const required = Array.isArray(schema.required) && schema.required.includes(key);
    const preset = defaultValue && Object.hasOwn(defaultValue, key) ? defaultValue[key] : undefined;
    return [key, buildField(container, key, spec, required, preset)];
  });
  return () => Object.fromEntries(fields.flatMap(([key, read]) => {
    const value = read();
    return value === undefined ? [] : [[key, value]];
  }));
}

function buildField(container, key, input, required, inherited) {
  const spec = input && typeof input === 'object' ? input : {};
  const id = `param-${++nextField}`;
  const title = typeof spec.title === 'string' && spec.title ? spec.title : key;
  const type = typeof spec.type === 'string' ? spec.type : spec.properties ? 'object' : '';
  const defaultValue = inherited === undefined ? spec.default : inherited;
  const field = element('div'); field.className = 'field';
  const label = element('label', title); label.htmlFor = id;
  const meta = element('span', [types[type] || 'JSON', required ? '必填' : '可选', defaultValue === undefined ? '' : `默认：${JSON.stringify(defaultValue)}`].filter(Boolean).join(' · '));
  meta.className = 'field-meta'; label.append(meta); field.append(label); container.append(field);
  let control, read;
  if (Object.hasOwn(spec, 'const') || Array.isArray(spec.enum)) {
    const options = Object.hasOwn(spec, 'const') ? [spec.const] : spec.enum;
    control = element('select'); control.append(new Option('请选择', ''));
    options.forEach((value, index) => control.append(new Option(typeof value === 'string' ? value : JSON.stringify(value), String(index))));
    const match = options.findIndex((item) => JSON.stringify(item) === JSON.stringify(defaultValue));
    if (match >= 0) control.value = String(match);
    else if (options.length === 1 && Object.hasOwn(spec, 'const')) control.value = '0';
    control.required = required;
    read = () => control.value === '' ? undefined : options[Number(control.value)];
  } else if (type === 'boolean') {
    if (required && defaultValue !== undefined) {
      control = element('input'); control.type = 'checkbox'; control.checked = defaultValue === true;
      read = () => control.checked;
    } else {
      control = element('select'); control.append(new Option('未指定', ''), new Option('是', 'true'), new Option('否', 'false'));
      control.value = typeof defaultValue === 'boolean' ? String(defaultValue) : '';
      control.required = required;
      read = () => control.value === '' ? undefined : control.value === 'true';
    }
  } else if (type === 'object' && spec.properties && (required || defaultValue !== undefined)) {
    control = element('fieldset'); read = objectFields(control, spec, defaultValue);
  } else if (type === 'string') {
    control = element('input'); control.type = 'text'; control.autocomplete = 'off';
    if (typeof defaultValue === 'string') control.value = defaultValue;
    if (Number.isInteger(spec.minLength) && spec.minLength >= 0) control.minLength = spec.minLength;
    if (Number.isInteger(spec.maxLength) && spec.maxLength >= 0) control.maxLength = spec.maxLength;
    control.required = required && spec.minLength > 0;
    let touched = false;
    control.addEventListener('input', () => { touched = true; });
    read = () => control.value !== '' || required || touched || defaultValue === '' ? control.value : undefined;
  } else if (type === 'integer' || type === 'number') {
    control = element('input'); control.type = 'number'; control.step = type === 'integer' ? '1' : 'any'; control.required = required;
    if (typeof defaultValue === 'number') control.value = String(defaultValue);
    if (Number.isFinite(spec.minimum)) control.min = String(spec.minimum);
    if (Number.isFinite(spec.maximum)) control.max = String(spec.maximum);
    read = () => {
      if (control.value === '') return undefined;
      if (type === 'integer' && !Number.isSafeInteger(control.valueAsNumber)) throw new Error(`${title}超出安全整数范围；64 位标识应由节点 schema 定义为文本`);
      if (!Number.isFinite(control.valueAsNumber)) throw new Error(`${title}需要有效数字`);
      return control.valueAsNumber;
    };
  } else {
    control = element('textarea'); control.rows = 3; control.spellcheck = false; control.required = required;
    if (defaultValue !== undefined) control.value = JSON.stringify(defaultValue, null, 2);
    if (type === 'array') control.placeholder = '[]';
    else if (type === 'object') control.placeholder = '{}';
    read = () => {
      if (control.value.trim() === '') return undefined;
      let value;
      try { value = JSON.parse(control.value); } catch { throw new Error(`${title}不是有效 JSON`); }
      if (type === 'array' && !Array.isArray(value)) throw new Error(`${title}需要数组`);
      if (type === 'object' && (value === null || typeof value !== 'object' || Array.isArray(value))) throw new Error(`${title}需要对象`);
      if (type === 'null' && value !== null) throw new Error(`${title}需要空值 null`);
      return value;
    };
  }
  control.id = id;
  if (typeof spec.description === 'string' && spec.description) {
    const description = element('p', spec.description); description.className = 'minor'; description.id = `${id}-desc`;
    control.setAttribute('aria-describedby', description.id);
    field.append(control, description);
  } else { field.append(control); }
  return read;
}
