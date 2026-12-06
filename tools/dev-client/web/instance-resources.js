import {element} from './schema.js';
import {parseLimits, resourceFacts, resourceSubscription} from './resources.mjs';

export function dockerRunningLimitSummary(limits) {
  if (limits == null) return '当前 Docker 限额：实例详情未取得限额，可尝试在实时资源中查看。';
  const cpu = limits.cpuMillicores == null ? '未报告' : `${limits.cpuMillicores} 毫核`;
  let memory = '未报告';
  if (typeof limits.memoryBytes === 'string' && /^\d{1,20}$/.test(limits.memoryBytes)) {
    const bytes = BigInt(limits.memoryBytes), mib = 1048576n;
    memory = bytes % mib === 0n ? `${bytes / mib} MiB（${bytes} 字节）` : `${bytes} 字节`;
  }
  return `当前运行限额（Docker 最近报告） · CPU：${cpu} · 内存：${memory} · 任务数：${limits.taskLimit ?? '未报告'}`;
}

export function resourceLimitFields() {
  const root = element('fieldset'); root.className = 'instance-limits instance-grid';
  root.append(element('legend', '下次启动的资源限额（可选）'));
  const inputs = Object.fromEntries([
    ['cpuMillicores', 'CPU（毫核，1000 = 1 个逻辑核）'], ['memoryBytes', '内存（字节）'], ['taskLimit', '任务数（Windows 为进程数）'],
  ].map(([key, label]) => {
    const input = Object.assign(element('input'), {inputMode:'numeric', placeholder:'不设置'});
    const field = element('label', label); field.append(input); root.append(field);
    return [key, input];
  }));
  const hint = element('p', '留空不发送对应限额。配置在下一次启动时生效，节点会报告无法兑现的限额。');
  hint.className = 'minor'; root.append(hint);
  return {
    root,
    load(limits) { for (const [key, input] of Object.entries(inputs)) input.value = limits?.[key] ?? ''; },
    configure(visible) { root.hidden = root.disabled = !visible; },
    read() { return root.disabled ? undefined : parseLimits(Object.fromEntries(Object.entries(inputs).map(([key, input]) => [key, input.value]))); },
  };
}

export function resourcePanel({open, explain, inspect}) {
  const root = element('section'); root.className = 'instance-resources'; root.hidden = true;
  const heading = element('h3', '实时资源');
  const actions = element('div'); actions.className = 'actions';
  const button = (text) => Object.assign(element('button', text), {type:'button'});
  const start = button('开始资源订阅'), stop = button('停止资源订阅'), raw = button('查看原始资源请求');
  actions.append(start, stop, raw);
  const status = element('p'); status.setAttribute('role', 'status');
  const facts = element('dl'); facts.className = 'instance-resource-facts';
  root.append(heading, actions, status, facts);
  let target = null;
  const subscription = resourceSubscription(open, (event) => {
    switch (event.type) {
      case 'starting': status.textContent = '正在订阅…'; facts.replaceChildren(); break;
      case 'ready': status.textContent = '已订阅，等待资源样本。'; break;
      case 'reading':
        status.textContent = '正在接收资源样本。';
        facts.replaceChildren(...resourceFacts(event.reading, target?.docker).flatMap(([label, value]) => [element('dt', label), element('dd', value)]));
        break;
      case 'end': status.textContent = '节点已结束订阅；不会自动订阅其他运行。'; break;
      case 'stopped': status.textContent = event.text || '已取消订阅。'; break;
      case 'problem': status.textContent = explain(event.problem) || '节点未能继续资源订阅。'; break;
    }
    controls();
  });
  function controls() {
    start.disabled = !target || subscription.active();
    stop.disabled = !subscription.active();
    raw.disabled = !target;
  }
  start.addEventListener('click', () => { if (target) void subscription.start(target.frame); });
  stop.addEventListener('click', () => subscription.stop());
  raw.addEventListener('click', () => { if (target) inspect(target.frame); });
  return {
    root,
    update(next, docker, visible) {
      if (target?.key !== next?.key || !visible) {
        status.textContent = '';
        subscription.stop('原订阅已关闭；请手动开始订阅。');
        facts.replaceChildren();
      }
      target = next ? {...next, docker} : null;
      root.hidden = !visible;
      if (!target && visible) status.textContent = '仅可订阅运行中且提供资源流的普通进程或 Docker 实例。';
      controls();
    },
    stop(text) { subscription.stop(text); },
  };
}
