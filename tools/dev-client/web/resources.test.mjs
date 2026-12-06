import assert from 'node:assert/strict';
import test from 'node:test';
import {parseLimits, readResourceStream, resourceFacts, resourceSubscription, resourceTarget, WATCH} from './resources.mjs';

const empty = {cpuMillicores:'', memoryBytes:' ', taskLimit:''};
const maximum = '18446744073709551615';

test('optional limits preserve exact bytes and reject unsafe values', () => {
  assert.equal(parseLimits(empty), undefined);
  assert.deepEqual(parseLimits({...empty, cpuMillicores:' 0500 ', memoryBytes:maximum}), {cpuMillicores:500, memoryBytes:maximum});
  for (const patch of [{memoryBytes:'18446744073709551616'}, {memoryBytes:'1e3'}, {cpuMillicores:'4294967296'}, {cpuMillicores:'0'}, {taskLimit:'-1'}, {taskLimit:'1.5'}]) {
    assert.throws(() => parseLimits({...empty, ...patch}));
  }
});

test('ready capability and concrete generation required; PTY is not a target', () => {
  const plugin = {pluginId:'process.native', streamingMethods:[WATCH], generation:'12'};
  const instance = {instanceId:'instance', state:'running', run:{mode:'native', runId:'run-1'}};
  const first = resourceTarget(plugin, instance, true, 'boot');
  assert.deepEqual(JSON.parse(first.frame.message), {pluginId:plugin.pluginId, run:{instanceId:'instance', runId:'run-1'}});
  assert.equal(resourceTarget(plugin, instance, false, 'boot'), null);
  assert.equal(resourceTarget({...plugin, streamingMethods:[]}, instance, true, 'boot'), null);
  assert.equal(resourceTarget(plugin, {...instance, run:{...instance.run, mode:'pty'}}, true, 'boot'), null);
  assert.notEqual(resourceTarget(plugin, {...instance, run:{...instance.run, runId:'run-2'}}, true, 'boot').key, first.key);
  assert.notEqual(resourceTarget({...plugin, generation:'13'}, instance, true, 'boot').key, first.key);
  assert.notEqual(resourceTarget(plugin, instance, true, 'new-boot').key, first.key);
  const docker = resourceTarget({...plugin, pluginId:'process.docker'}, {...instance, run:{...instance.run, mode:'docker'}}, true, 'boot');
  assert.equal(JSON.parse(docker.frame.message).pluginId, 'process.docker');
});

test('missing measurements stay distinct from zero and 64-bit counters stay exact', () => {
  const display = Object.fromEntries(resourceFacts({cpuPercent:0, memoryBytes:maximum, taskCount:'0', memoryKind:'windows_job_member_private_commit', rxBytes:'0'}, true));
  assert.equal(display['CPU（100% = 1 个逻辑核）'], '0.0%');
  assert.equal(display['内存'], `${maximum} 字节`);
  assert.equal(display['内存口径'], 'Windows Job 成员私有提交内存');
  assert.equal(display['任务数'], '0');
  assert.equal(display['网络接收累计'], '0 字节');
  assert.equal(display['网络发送累计'], '不可用');
  assert.equal(Object.fromEntries(resourceFacts({}, false))['CPU（100% = 1 个逻辑核）'], '不可用');
});

function body(parts) {
  return {ok:true, body:new ReadableStream({start(controller) {
    for (const part of parts) controller.enqueue(new TextEncoder().encode(part));
    controller.close();
  }})};
}

test('one request consumes split pushed records and detects premature EOF', async () => {
  const chunks = ['{"type":"ready"}\n{"ty', `pe":"reading","reading":{"memoryBytes":"${maximum}"}}\n`, '{"type":"end"}\n'];
  let calls = 0;
  const events = [];
  await readResourceStream(async () => { ++calls; return body(chunks); }, {}, new AbortController().signal, (event) => events.push(event));
  assert.equal(calls, 1);
  assert.deepEqual(events.map(({type}) => type), ['ready', 'reading', 'end']);
  assert.equal(events[1].reading.memoryBytes, maximum);
  await assert.rejects(readResourceStream(async () => body(chunks.slice(0, -1)), {}, new AbortController().signal, () => {}), /连接已中断/);
});

test('stop aborts the selected request, ignores stale frames, and requires another explicit start', async () => {
  const seen = [], requests = [];
  const subscription = resourceSubscription((frame, signal) => {
    requests.push({frame, signal});
    return new Promise((resolve, reject) => signal.addEventListener('abort', () => reject(signal.reason), {once:true}));
  }, (event) => seen.push(event.type));
  const first = subscription.start({run:'old'});
  await subscription.start({run:'duplicate'});
  subscription.stop();
  await first;
  assert.equal(requests.length, 1);
  assert.equal(requests[0].signal.aborted, true);
  const second = subscription.start({run:'new'});
  subscription.stop();
  await second;
  assert.deepEqual(seen, ['starting', 'stopped', 'starting', 'stopped']);
});
