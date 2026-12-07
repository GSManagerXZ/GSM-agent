import test from 'node:test';
import assert from 'node:assert/strict';
import {configError, configValue, GET_CONFIG, isConfigMethod, objectFields, replaceConfigFields, responseFields, SAVE_CONFIG} from './plugin-config.mjs';

test('仅替换已修改字段，精确保留其它值和文件空白', () => {
  const text = ' {\r\n  "label": "old", "big": 90071992547409931, "literal": "\\u5b57", "array": [1e+99, {"same":1,"same":2}], "__proto__": -0\r\n}\r\n';
  const fields = objectFields(text);
  assert.equal(fields.get('big').jsonValue, '90071992547409931');
  assert.equal(fields.get('__proto__').jsonValue, '-0');
  assert.equal(replaceConfigFields(text, fields, new Map()), text);
  assert.equal(replaceConfigFields(text, fields, new Map([['label', configValue('string', '新配置', '标签')]])), text.replace('"old"', '"新配置"'));
  assert.equal(replaceConfigFields(text, fields, new Map([['big', '123456789012345678901']])), text.replace('90071992547409931', '123456789012345678901'));
});

test('重复、损坏、非对象或不匹配的投影只能用原始 JSON', () => {
  for (const text of ['{"x":1,"\\u0078":2}', '{"a":[1,]}', '{"a": 1,}', '{"a": [2}}', '[]', '42', '{  }foo']) {
    assert.equal(objectFields(text), null, text);
  }
  assert.equal(configError('{"x":1,"x":2}', true), '');
  assert.equal(configError('[]', true), '');
  assert.match(configError('{a}', true), /不是有效/);
  assert.equal(responseFields({formAvailable:false, jsonText:'{}'}), null);
  assert.equal(responseFields({formAvailable:true, jsonText:'{"a":1}', fields:[{key:'a', jsonValue:'2'}]}), null);
  assert.equal(responseFields({formAvailable:true, jsonText:'{"":1}', fields:[{jsonValue:'1'}]}).get('').jsonValue, '1');
});

test('默认值不被自动写入，字段新增和数字校验不损失精度', () => {
  const text = '{"unrelated": 1e9999}\n';
  const fields = objectFields(text);
  assert.equal(replaceConfigFields(text, fields, new Map()), text);
  const withLimit = replaceConfigFields(text, fields, new Map([['instanceLogLimitMiB', configValue('limit', '0', '日志上限')]]));
  assert.equal(objectFields(withLimit).get('unrelated').jsonValue, '1e9999');
  assert.equal(objectFields(withLimit).get('instanceLogLimitMiB').jsonValue, '0');
  assert.equal(objectFields(replaceConfigFields(' {} ', objectFields(' {} '), new Map([['a', 'true']]))).get('a').jsonValue, 'true');
  assert.throws(() => configValue('limit', '1.2', '日志上限'), /非负整数/);
  assert.equal(configValue('number', '90071992547409931', '大数'), '90071992547409931');
  assert.match(configError('"' + '字'.repeat(256 * 1024 / 3) + '"', true), /超过/);
});

test('只有两个明确的 gRPC 方法标为配置敏感请求', () => {
  assert.ok(isConfigMethod(GET_CONFIG) && isConfigMethod(SAVE_CONFIG));
  assert.equal(isConfigMethod(GET_CONFIG.replace('GetPluginConfig', 'ListPlugins')), false);
});
