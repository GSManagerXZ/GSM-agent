export const WATCH = '/gsm.agent.v1.ResourceService/Watch';
const U32_MAX = 4294967295n, U64_MAX = 18446744073709551615n;
const labels = {
  cpuMillicores:'CPU 限额（毫核）', memoryBytes:'内存限额（字节）', taskLimit:'任务数限额',
};
const kinds = new Map([
  ['linux_cgroup_v2_memory_current', 'Linux cgroup v2 当前内存'],
  ['linux_cgroup_v2_tasks', 'Linux cgroup v2 任务（含线程）'],
  ['windows_job_member_private_commit', 'Windows Job 成员私有提交内存'],
  ['windows_job_active_processes', 'Windows Job 活动进程'],
  ['cgroup_usage', 'Docker Engine 报告的 cgroup 内存用量'],
  ['cgroup_tasks', 'Docker Engine 报告的 cgroup 任务（含线程）'],
]);

export function parseLimits(fields) {
  const result = {};
  for (const [key, label] of Object.entries(labels)) {
    const raw = fields[key].trim();
    if (!raw) continue;
    const maximum = key === 'memoryBytes' ? U64_MAX : U32_MAX;
    if (!/^\d{1,20}$/.test(raw) || BigInt(raw) === 0n || BigInt(raw) > maximum) {
      throw new Error(`${label}须为 1 至 ${maximum} 的整数；留空表示不设置上限。`);
    }
    const value = BigInt(raw);
    result[key] = key === 'memoryBytes' ? value.toString() : Number(value);
  }
  return Object.keys(result).length ? result : undefined;
}

export function resourceFrame(pluginId, instanceId, runId) {
  return {method:WATCH, message:JSON.stringify({pluginId, run:{instanceId, runId}}, null, 2), metadata:'{}', deadlineMs:0};
}

export function resourceTarget(plugin, item, enabled, bootId) {
  if (!enabled || !plugin?.streamingMethods?.includes(WATCH) || !item?.instanceId || !item?.run?.runId || item.state !== 'running') return null;
  const mode = item.run.mode ?? item.mode ?? item.config?.mode;
  if (!((plugin.pluginId === 'process.native' && mode === 'native') || (plugin.pluginId === 'process.docker' && mode === 'docker'))) return null;
  const frame = resourceFrame(plugin.pluginId, item.instanceId, item.run.runId);
  return {frame, key:JSON.stringify([bootId, plugin.generation, frame.message])};
}

export function resourceFacts(sample, docker) {
  const missing = '不可用';
  const display = (value, unit) => value == null ? missing : `${value}${unit ? ` ${unit}` : ''}`;
  const kind = (value) => kinds.get(value) ?? value ?? '节点未提供';
  const time = Number(sample.sampledAtUnixMs);
  const date = new Date(time);
  return [
    ['采样时间', sample.sampledAtUnixMs != null && Number.isFinite(date.valueOf()) ? date.toLocaleString() : missing],
    ['CPU（100% = 1 个逻辑核）', Number.isFinite(sample.cpuPercent) ? `${sample.cpuPercent.toFixed(1)}%` : missing],
    ['内存', display(sample.memoryBytes, '字节')],
    ['内存口径', kind(sample.memoryKind)],
    ['任务数', display(sample.taskCount, '')],
    ['任务数口径', kind(sample.taskKind)],
    ...(docker ? [['网络接收累计', display(sample.rxBytes, '字节')], ['网络发送累计', display(sample.txBytes, '字节')],
      ['磁盘读取累计', display(sample.readBytes, '字节')], ['磁盘写入累计', display(sample.writeBytes, '字节')]] : []),
    ...Object.entries(labels).map(([key, label]) => [label, sample.limits?.[key] == null ? '未报告' : String(sample.limits[key])]),
  ];
}

// 逐行消费 HTTP 响应；同时保留停止挂起读取的能力。没有缓存历史或自动重连。
export async function readResourceStream(open, frame, signal, onFrame) {
  const response = await open(frame, signal);
  if (!response.ok || !response.body) throw new Error('本地客户端拒绝资源订阅或连接已中断。');
  const reader = response.body.getReader();
  const decoder = new TextDecoder('utf-8', {fatal:true});
  let buffered = '', ready = false;
  try {
    while (!signal.aborted) {
      const {done, value} = await reader.read();
      if (done) break;
      buffered += decoder.decode(value, {stream:true});
      let newline;
      while (!signal.aborted && (newline = buffered.indexOf('\n')) !== -1) {
        if (newline > 65536) throw new Error('本地客户端返回了过大的资源帧。');
        const event = JSON.parse(buffered.slice(0, newline));
        buffered = buffered.slice(newline + 1);
        switch (event?.type) {
          case 'ready': if (ready) throw new Error('收到重复的资源订阅回执。'); ready = true; break;
          case 'reading': if (ready && event.reading) break; throw new Error('资源订阅回执顺序无效。');
          case 'end': if (ready) return onFrame(event); throw new Error('资源订阅回执顺序无效。');
          case 'problem': if (event.problem) return onFrame(event); throw new Error('资源订阅错误回执无效。');
          default: throw new Error('本地客户端返回了未知的资源帧。');
        }
        onFrame(event);
      }
      if (buffered.length > 65536) throw new Error('本地客户端返回了过大的资源帧。');
    }
    if (!signal.aborted) throw new Error('资源订阅连接已中断。');
  } finally { void reader.cancel().catch(() => {}); }
}

export function resourceSubscription(open, onState) {
  let controller = null;
  function stop(text) {
    if (!controller) return;
    controller.abort(); controller = null;
    onState({type:'stopped', text});
  }
  async function start(frame) {
    if (controller) return;
    const current = new AbortController(); controller = current;
    onState({type:'starting'});
    try { await readResourceStream(open, frame, current.signal, (event) => { if (controller === current) onState(event); }); }
    catch (error) { if (controller === current) onState({type:'stopped', text:error instanceof Error ? error.message : '资源订阅连接已中断。'}); }
    finally {
      if (controller === current) { controller = null; onState({type:'idle'}); }
    }
  }
  return {start, stop, active:() => Boolean(controller)};
}
