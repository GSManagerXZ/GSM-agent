const pending = new Map();
const ttl = 15000;

self.addEventListener('install', (event) => event.waitUntil(self.skipWaiting()));
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()));

self.addEventListener('message', (event) => {
  const {url, name, allowHttp} = event.data || {};
  const port = event.ports[0];
  if (!port || !event.source || !event.source.url.startsWith(`${self.location.origin}/`) || typeof url !== 'string') return;
  try {
    const parsed = new URL(url);
    const validScheme = parsed.protocol === 'https:' || (allowHttp === true && parsed.protocol === 'http:');
    if (!validScheme || parsed.username || parsed.password || parsed.hash || parsed.search || !/^\/gsm\/file-transfer\/[a-f0-9]{32}\/[a-f0-9]{32}$/.test(parsed.pathname)) throw new Error();
    const id = crypto.randomUUID();
    pending.set(id, {url:parsed.href, name:String(name || 'download'), port, expires:Date.now() + ttl});
    setTimeout(() => pending.delete(id), ttl);
    port.postMessage({id});
  } catch { port.postMessage({problem:'ticket'}); }
});

self.addEventListener('fetch', (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== 'GET' || event.request.mode !== 'navigate' || url.origin !== self.location.origin || url.search) return;
  const id = /^\/direct-download\/([0-9a-f-]{36})$/.exec(url.pathname)?.[1];
  if (!id) return;
  const entry = pending.get(id);
  pending.delete(id);
  event.respondWith(entry && entry.expires >= Date.now() ? download(entry) : new Response(null, {status:204}));
});

async function download({url, name, port}) {
  try {
    const response = await fetch(url, {mode:'cors', credentials:'omit', cache:'no-store', redirect:'error', referrerPolicy:'no-referrer'});
    if (!response.ok || response.status !== 200 || !response.body) {
      void response.body?.cancel();
      port.postMessage({problem:'http', status:response.status});
      return new Response(null, {status:204});
    }
    const encoded = encodeURIComponent(name).replace(/['()*]/g, (ch) => `%${ch.charCodeAt(0).toString(16)}`);
    const headers = new Headers({
      'Content-Type':'application/octet-stream',
      'Content-Disposition':`attachment; filename="download"; filename*=UTF-8''${encoded}`,
      'Cache-Control':'no-store',
      'Referrer-Policy':'no-referrer',
      'X-Content-Type-Options':'nosniff',
    });
    const size = response.headers.get('Content-Length');
    if (size && /^\d+$/.test(size)) headers.set('Content-Length', size);
    const attachment = new Response(response.body, {headers});
    port.postMessage({started:true});
    return attachment;
  } catch {
    port.postMessage({problem:'network'});
    return new Response(null, {status:204});
  } finally { port.close(); }
}
