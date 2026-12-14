import assert from 'node:assert/strict';
import test from 'node:test';
import {AGENT, OWNER, BEGIN, PREPARE, APPLY, applyFrame, beginFrame, directSelection, grantUrl, isMutation, parsePreview, sendArchive, taskLookup, toggleComponent, verifyTask, viewPreview} from './package-protocol.mjs';

const id = 'a'.repeat(32), secret = 'b'.repeat(32), sha = 'c'.repeat(64), key = 'f'.repeat(64);
const policy = {pluginSigning:{version:1, trustedKeyId:key, coreUpdateSupported:true}};
const taskId = '87d35002-67d6-4813-9e50-0d87647a21b4';
const rows = [
  {id:AGENT, kind:'agent', version:'2', currentVersion:'1', selectable:true},
  {id:'example.a', kind:'plugin', version:'2', selectable:true},
  {id:'example.b', kind:'plugin', version:'3', selectable:true},
  {id:'example.executor', kind:'fileExecutor', version:'1', selectable:false, problem:'本机安装器管理'},
];
const preview = {taskId, pluginId:OWNER, action:'package.prepare', requestId:'prepare-1', state:'TASK_STATE_SUCCEEDED',
  output:{uploadId:id, archiveSha256:sha, signatureStatus:'verified', publisherKeyId:key, components:rows}};

test('optional SHA and bytes are encoded without reading the archive', () => {
  const file = {size:9007199254740991, arrayBuffer(){throw new Error('must not read whole archive');}};
  const policy = {maxArchiveBytes:'18446744073709551615'};
  assert.deepEqual(JSON.parse(beginFrame(file, policy, '', 'start').message), {requestId:'start', size:'9007199254740991'});
  assert.deepEqual(JSON.parse(beginFrame(file, policy, sha.toUpperCase(), 'start').message), {requestId:'start', size:'9007199254740991', archiveSha256:sha});
  assert.throws(() => beginFrame(file, {maxArchiveBytes:'8'}, '', 'start'));
  assert.throws(() => beginFrame(file, policy, 'short-checksum', 'start'));
  assert.throws(() => beginFrame({size:9007199254740992}, policy, '', 'start'));
  assert.ok([BEGIN, PREPARE, APPLY].every(isMutation));
});

test('browser accepts only scoped tickets at the verified explicit transport endpoint', () => {
  const path = `/gsm/package-upload/${id}/${secret}`;
  const origin = 'https://node.test:4941';
  const grant = {httpsUrl:origin + path, directOrigin:origin, transferId:id};
  assert.equal(grantUrl(grant, false), grant.httpsUrl);
  for (const url of [
    `http://node.test:4941${path}`, `https://node.test:4942${path}`, `https://node.test.other.test:4941${path}`,
    `${origin}${path}?x=1`, `${origin}${path}#x`, `https://user@node.test:4941${path}`, `${origin}${path}/more`,
    `${origin}${path.replace(id, 'd'.repeat(32))}`, `${origin}${path.replace('package-upload', 'file-transfer')}`,
  ]) assert.throws(() => grantUrl({...grant, httpsUrl:url}, false), /未上传文件/);
  const plain = 'http://node.test:4941';
  assert.equal(grantUrl({...grant, httpsUrl:plain + path, directOrigin:plain}, true), plain + path);
  assert.throws(() => grantUrl(grant, true));
});

test('direct PUT gives native File to the browser once, without credentials or redirects', async () => {
  const file = new File(['mock'], 'candidate.zip');
  file.arrayBuffer = () => assert.fail('must not load whole package');
  const {signal} = new AbortController();
  const endpoint = `https://node.test/gsm/package-upload/${id}/${secret}`;
  let calls = 0;
  const transport = async (url, options) => {
    calls++;
    assert.equal(url, endpoint);
    assert.equal(options.body, file);
    assert.equal(options.method, 'PUT');
    assert.equal(options.mode, 'cors');
    assert.equal(options.credentials, 'omit');
    assert.equal(options.redirect, 'error');
    assert.equal(options.referrerPolicy, 'no-referrer');
    assert.equal(options.signal, signal);
    assert.equal(options.headers, undefined);
    return new Response(null, {status:204});
  };
  assert.equal(await sendArchive(endpoint, file, signal, transport), 204);
  await assert.rejects(sendArchive(endpoint, file, signal, async () => {calls++; throw new Error('network');}));
  assert.equal(calls, 2);
});

test('preview is bound to the received digest and exact task; components must be selected explicitly', () => {
  assert.equal(verifyTask({requestId:'prepare-1', action:'package.prepare'}, preview), preview);
  assert.throws(() => verifyTask({requestId:'apply-1', action:'package.apply'}, preview));
  assert.throws(() => verifyTask({requestId:'prepare-1', action:'package.prepare'}, {...preview, pluginId:'random'}));
  assert.throws(() => parsePreview(preview, {id, sha256:'d'.repeat(64)}, policy));
  assert.throws(() => parsePreview({...preview, output:{...preview.output, publisherKeyId:sha}}, {id, sha256:sha}, policy));
  const current = parsePreview(preview, {id, sha256:sha}, policy);
  assert.throws(() => applyFrame(current, [], 'apply'));
  let picked = toggleComponent([], rows[1], true);
  picked = toggleComponent(picked, rows[2], true);
  assert.deepEqual(JSON.parse(applyFrame(current, picked, 'apply').message), {requestId:'apply', preparationTaskId:taskId, archiveSha256:sha, componentIds:['example.a','example.b']});
  picked = toggleComponent(picked, rows[0], true);
  assert.deepEqual([...picked], [AGENT]);
  picked = toggleComponent(picked, rows[3], true);
  assert.deepEqual([...picked], [AGENT]);
  assert.throws(() => applyFrame(current, [AGENT, 'example.a'], 'apply'));
  assert.deepEqual([...toggleComponent(picked, rows[2], true)], ['example.b']);
});

test('unsigned requires current unlocked v1 exception and cannot select Agent', () => {
  const allow = {pluginSigning:{...policy.pluginSigning, allowUnsigned:true}};
  const locked = {pluginSigning:{...allow.pluginSigning, unsignedLocked:true}};
  const unsigned = {...preview, output:{uploadId:id, archiveSha256:sha, signatureStatus:'absent', components:rows}};
  assert.throws(() => parsePreview(unsigned, {id, sha256:sha}, locked));
  assert.throws(() => parsePreview(unsigned, {id, sha256:sha}, policy));
  assert.throws(() => parsePreview(unsigned, {id, sha256:'d'.repeat(64)}, allow));
  const parsed = parsePreview(unsigned, {id, sha256:sha}, allow);
  assert.deepEqual(directSelection(parsed, true).ids, ['example.a','example.b']);
  assert.deepEqual(directSelection(parsed).ids, ['example.a','example.b']);
  assert.throws(() => applyFrame(parsed, [AGENT], 'apply'));
  assert.deepEqual(directSelection(parsePreview(preview, {id, sha256:sha}, policy)), {ids:[AGENT], continueWithPlugins:true, skipped:[]});
});

test('old prepare tasks remain readable but previews without current signature proof cannot apply', () => {
  const old = {...preview, output:{uploadId:id, archiveSha256:sha, components:rows}};
  // 查看路径不得改写原验签判定：旧预览仍被拒绝，只把原因留给任务展示。
  assert.throws(() => parsePreview(old, {id, sha256:sha}, policy), /签名判定/);
  const oldView = viewPreview(old, {id, sha256:sha}, policy);
  assert.equal(oldView.preview, null);
  assert.match(oldView.problem, /签名判定/);
  // 旧节点没有 v1 策略时仍允许查看旧预览；应用入口仍由 canUsePreview 关闭。
  assert.equal(viewPreview(old, {id, sha256:sha}, undefined).preview?.taskId, taskId);

  const valid = viewPreview(preview, {id, sha256:sha}, policy);
  assert.equal(valid.problem, '');
  assert.equal(valid.preview?.taskId, taskId);
  assert.equal(valid.preview?.signatureStatus, 'verified');

  const mismatched = viewPreview({...preview, output:{...preview.output, publisherKeyId:sha}}, {id, sha256:sha}, policy);
  assert.equal(mismatched.preview, null);
  assert.match(mismatched.problem, /签名判定/);

  const unsigned = {...preview, output:{uploadId:id, archiveSha256:sha, signatureStatus:'absent', components:rows}};
  assert.equal(viewPreview(unsigned, {id, sha256:sha}, policy).preview, null);
});

test('lost submission replies query the original key or task ID instead of applying again', () => {
  const record = {action:'package.apply', requestId:'apply-uncertain'};
  const lookup = taskLookup(record);
  assert.match(lookup.method, /GetTask$/);
  assert.deepEqual(JSON.parse(lookup.message), {submissionKey:{pluginId:OWNER, action:'package.apply', requestId:'apply-uncertain'}});
  assert.deepEqual(JSON.parse(taskLookup({...record, taskId}).message), {taskId});
});
