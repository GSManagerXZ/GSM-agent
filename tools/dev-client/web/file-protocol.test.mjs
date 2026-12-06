import test from 'node:test';
import assert from 'node:assert/strict';
import { CREATE, OFFLINE_SUBMIT, baseName, editedText, invocation, joinPath, parentPath, progressText, rateBytes, safeDraft, ticketUrl, request, terminalTransfer } from './file-protocol.mjs';

test('传输限速按 64 位整数精确转换，不四舍五入', () => {
  assert.equal(rateBytes('', 'KiB/s'), undefined);
  assert.equal(rateBytes('0', 'MiB/s'), '0');
  assert.equal(rateBytes('1.5', 'MiB/s'), '1572864');
  assert.equal(rateBytes('0.0009765625', 'KiB/s'), '1');
  assert.equal(rateBytes('18446744073709551615', 'B/s'), '18446744073709551615');
  for (const input of ['1e3', '-1', '18446744073709551616', '0.1', '0.0009765626']) assert.throws(() => rateBytes(input, 'B/s'));
  assert.match(request(CREATE, {maxBytesPerSecond:rateBytes('9007199254740993', 'B/s')}).message, /"9007199254740993"/);
});

test('离线签名 URL 只随实际调用发送，不进入原始请求草稿', () => {
  const source = 'https://example.net/package.zip?sig=example';
  const frame = invocation(OFFLINE_SUBMIT, {url:source, path:'/store/package.zip', overwrite:false}, 'r-1');
  assert.match(frame.message, /sig=example/);
  const draft = safeDraft({...frame, metadata:JSON.stringify({source})});
  assert.equal(draft.metadata, '{}');
  assert.deepEqual(JSON.parse(draft.message).input, {path:'/store/package.zip', overwrite:false});
  assert.equal(JSON.parse(draft.message).requestId, 'r-1');
  assert.equal(safeDraft({...frame, message:`{"action":"${OFFLINE_SUBMIT}","input":"${source}"`}).message, '{}');
});

test('仅接受符合节点传输模式的一次性票据路径', () => {
  const path = `/gsm/file-transfer/${'b'.repeat(32)}/${'a'.repeat(32)}`;
  const valid = `https://example.net:4941${path}`;
  const plain = `http://example.net:4941${path}`;
  assert.equal(ticketUrl(valid), valid);
  assert.throws(() => ticketUrl(plain));
  assert.equal(ticketUrl(plain, true), plain);
  for (const candidate of [`${valid}?secret=x`, `${valid}#secret`, 'javascript:alert(1)', `https://user@example.net${path}`, 'https://example.net/other']) assert.throws(() => ticketUrl(candidate));
});

test('节点路径保留 Unix 文件名、Windows 盘符和 UNC 语义', () => {
  assert.equal(joinPath('/', '旧 存档.zip'), '/旧 存档.zip');
  assert.equal(joinPath('D:\\Games', '进度.txt'), 'D:\\Games\\进度.txt');
  assert.equal(joinPath('/home/end\\', 'name'), '/home/end\\/name');
  assert.equal(parentPath('D:\\Games'), 'D:\\');
  assert.equal(parentPath('D:\\'), undefined);
  assert.equal(parentPath('\\\\host\\share\\folder'), '\\\\host\\share');
  assert.equal(parentPath('\\\\host\\share'), undefined);
  assert.equal(parentPath('/root/a\\b'), '/root');
  assert.equal(baseName('/root/a\\b'), 'a\\b');
});

test('编辑保留 Windows 换行和未改动内容', () => {
  assert.equal(editedText('a\r\nb\r\n', 'a\nb\nc\n'), 'a\r\nb\r\nc\r\n');
  assert.equal(editedText('a\r\nb\nc\r', 'a\nb\nc\n'), 'a\r\nb\nc\r');
  assert.equal(editedText('a\nb', 'a\nx'), 'a\nx');
});

test('未知长度不产生百分比，状态与进度不丢精度', () => {
  assert.equal(progressText({bytesTransferred:'9007199254740993', bytesPerSecond:'1'}), '9007199254740993 B · 总量未知 · 1 B/s');
  assert.match(progressText({bytesTransferred:'9223372036854775808', totalBytes:'18446744073709551615'}), /50%$/);
  assert.equal(terminalTransfer('TRANSFER_STATE_OUTCOME_UNKNOWN'), true);
  assert.equal(terminalTransfer('TRANSFER_STATE_READY'), false);
});
