import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const code = readFileSync(new URL('./download-worker.js', import.meta.url), 'utf8');
const origin = 'http://127.0.0.1:3001';
const ticket = `https://agent.invalid/gsm/file-transfer/${'a'.repeat(32)}/${'b'.repeat(32)}`;
const id = '0fe152e6-0390-4039-a7ba-be0408907621';

function load(fetch) {
  const handlers = new Map();
  const messages = [];
  const port = {postMessage: (value) => messages.push(value), close() {}};
  runInNewContext(code, {
    self: {location:{origin}, addEventListener: (name, handler) => handlers.set(name, handler)},
    URL, Headers, Response, fetch, crypto:{randomUUID: () => id}, setTimeout() {},
  });
  return {
    messages,
    grant(url = ticket) { handlers.get('message')({data:{url,name:'fixture.bin'}, ports:[port], source:{url:`${origin}/`}}); },
    request(mode) {
      let response;
      handlers.get('fetch')({request:{url:`${origin}/direct-download/${id}`, method:'GET', mode}, respondWith: (value) => { response = value; }});
      return response;
    },
  };
}

test('only a same-origin navigation consumes the grant and returns the streaming attachment', async () => {
  let pulls = 0, calls = 0;
  const body = new ReadableStream({pull(controller) {
    pulls++;
    controller.enqueue(Uint8Array.of(1, 2, 3));
    controller.close();
  }}, {highWaterMark:0});
  const worker = load(async (url, options) => {
    calls++;
    assert.equal(url, ticket);
    assert.equal(options.redirect, 'error');
    assert.equal(options.credentials, 'omit');
    assert.equal(options.referrerPolicy, 'no-referrer');
    return new Response(body, {headers:{'Content-Length':'3'}});
  });
  worker.grant();
  assert.equal(worker.messages[0].id, id);
  assert.equal(worker.request('cors'), undefined);
  const attachment = await worker.request('navigate');
  assert.equal(attachment.headers.get('Content-Length'), '3');
  assert.match(attachment.headers.get('Content-Disposition'), /attachment;.*fixture\.bin/);
  assert.equal(pulls, 0);
  assert.deepEqual(new Uint8Array(await attachment.arrayBuffer()), Uint8Array.of(1, 2, 3));
  assert.equal(worker.messages.at(-1).started, true);
  assert.equal((await worker.request('navigate')).status, 204);
  assert.equal(calls, 1);
});

test('invalid tickets and failed HTTPS requests never replace the client page', async () => {
  const worker = load(async () => { throw new Error('certificate'); });
  worker.grant(`${ticket}?invalid=true`);
  assert.equal(worker.messages[0].problem, 'ticket');
  assert.equal((await worker.request('navigate')).status, 204);
  worker.grant();
  const response = await worker.request('navigate');
  assert.equal(worker.messages.at(-1).problem, 'network');
  assert.equal(response.status, 204);
  assert.equal(response.body, null);
});
