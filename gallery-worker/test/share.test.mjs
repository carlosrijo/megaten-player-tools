// Open in browser (src/share.js), with Workers KV stood in for by a Map.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import worker from '../src/index.js';
import { MAX_SHARE, SHARE_DAYS, CREATES_PER_DAY, WRITES_PER_DAY, CREATES_ALL } from '../src/share.js';
import { fakeD1 } from './fake-d1.mjs';

function fakeKV() {
  const m = new Map();
  const out = (v, type) => (type === 'stream' ? new Blob([v]).stream() : type === 'arrayBuffer' ? v.buffer.slice(v.byteOffset, v.byteOffset + v.byteLength) : v);
  return {
    m,
    async put(k, v, opts = {}) { m.set(k, { v: new Uint8Array(v), meta: opts.metadata ?? null, ttl: opts.expirationTtl }); },
    async get(k, type) { const e = m.get(k); return e ? out(e.v, type) : null; },
    async getWithMetadata(k, type) { const e = m.get(k); return e ? { value: out(e.v, type), metadata: e.meta } : { value: null, metadata: null }; },
    async delete(k) { m.delete(k); },
  };
}

function service(withKV = true) {
  const env = { DB: fakeD1(), SHARES: withKV ? fakeKV() : undefined, IP_SALT: 'salt' };
  const call = async (method, path, { body, secret, origin, ip = '1.2.3.4', stream } = {}) => {
    const headers = { 'CF-Connecting-IP': ip };
    if (secret) headers.Authorization = `Bearer ${secret}`;
    if (origin) headers.Origin = origin;
    const res = await worker.fetch(new Request(`https://gallery.test${path}`, stream ? { method, headers, body: new Blob([body]).stream(), duplex: 'half' } : { method, headers, body }), env);
    const isJson = res.headers.get('Content-Type')?.includes('json');
    return { status: res.status, headers: res.headers, data: isJson ? await res.json() : new Uint8Array(await res.arrayBuffer()) };
  };
  return { env, call };
}

const locked = (n = 200, fill = 7) => { const b = new Uint8Array(n).fill(fill); b[0] = 1; return b; };

test('send, read, send again, take down', async () => {
  const { env, call } = service();
  const made = await call('POST', '/shares', { body: locked() });
  assert.equal(made.status, 201, JSON.stringify(made.data));
  const { id, secret } = made.data;
  assert.match(id, /^[A-Za-z0-9]{10}$/);
  assert.match(secret, /^[A-Za-z0-9_-]{43}$/);
  const stored = env.SHARES.m.get(`s:${id}`);
  assert.equal(stored.ttl, SHARE_DAYS * 86400);
  assert.ok(!JSON.stringify(stored.meta).includes(secret), 'only the hash is kept');

  const got = await call('GET', `/shares/${id}`, { origin: 'https://shinbabel.pages.dev' });
  assert.equal(got.status, 200);
  assert.equal(got.headers.get('Access-Control-Allow-Origin'), '*');
  assert.deepEqual(got.data, locked());

  assert.equal((await call('PUT', `/shares/${id}`, { body: locked(300, 9) })).status, 403, 'no secret');
  assert.equal((await call('PUT', `/shares/${id}`, { body: locked(300, 9), secret: 'x'.repeat(43) })).status, 403);
  assert.equal((await call('PUT', `/shares/${id}`, { body: locked(300, 9), secret })).status, 200);
  assert.deepEqual((await call('GET', `/shares/${id}`)).data, locked(300, 9));

  assert.equal((await call('DELETE', `/shares/${id}`, { secret })).status, 200);
  assert.equal((await call('GET', `/shares/${id}`)).status, 404);
  assert.equal((await call('PUT', `/shares/${id}`, { body: locked(), secret })).status, 404);
});

test('only BABEL sends; only locked bytes of a sane size', async () => {
  const { call } = service();
  assert.equal((await call('POST', '/shares', { body: locked(), origin: 'https://shinbabel.pages.dev' })).status, 403);
  assert.equal((await call('POST', '/shares', { body: locked(), origin: 'https://imagine.app' })).status, 403);
  assert.equal((await call('POST', '/shares', { body: locked(10) })).status, 400, 'too short');
  const wrong = locked(); wrong[0] = 2;
  assert.equal((await call('POST', '/shares', { body: wrong })).status, 400, 'unknown format');
  assert.equal((await call('POST', '/shares', { body: locked(MAX_SHARE + 1) })).status, 413);
  assert.equal((await call('GET', '/shares/short')).status, 404);
  assert.equal((await call('GET', '/shares')).status, 405);
  const { id, secret } = (await call('POST', '/shares', { body: locked() })).data;
  assert.equal((await call('PUT', `/shares/${id}`, { body: locked(), secret, origin: 'https://shinbabel.pages.dev' })).status, 403);
  assert.equal((await call('DELETE', `/shares/${id}`, { secret, origin: 'https://shinbabel.pages.dev' })).status, 403);
});

test('a body with no length is still counted, and stops at the limit', async () => {
  const { call } = service();
  assert.equal((await call('POST', '/shares', { body: locked(MAX_SHARE + 1), stream: true })).status, 413);
  assert.equal((await call('POST', '/shares', { body: locked(), stream: true })).status, 201);
});

test('pages on this PC may not send either', async () => {
  const { call } = service();
  assert.equal((await call('POST', '/shares', { body: locked(), origin: 'http://localhost:18850' })).status, 403);
});

test('daily caps: new links and updates per address, new links for everyone', async () => {
  const { call } = service();
  let last;
  for (let i = 0; i < CREATES_PER_DAY; i++) last = await call('POST', '/shares', { body: locked() });
  assert.equal(last.status, 201);
  assert.equal((await call('POST', '/shares', { body: locked() })).status, 429, 'too many new links from here');
  const { id, secret } = last.data;
  for (let i = CREATES_PER_DAY; i < WRITES_PER_DAY; i++) assert.equal((await call('PUT', '/shares/' + id, { body: locked(), secret })).status, 200);
  assert.equal((await call('PUT', '/shares/' + id, { body: locked(), secret })).status, 429, 'too many updates from here');
  assert.equal((await call('POST', '/shares', { body: locked(), ip: '5.6.7.8' })).status, 201, 'another address still may');

  const everyone = service();
  for (let i = 0; i < CREATES_ALL; i++) assert.equal((await everyone.call('POST', '/shares', { body: locked(), ip: '10.0.' + (i >> 8) + '.' + (i & 255) })).status, 201);
  assert.equal((await everyone.call('POST', '/shares', { body: locked(), ip: '9.9.9.9' })).status, 503, 'full for today');
});

test('without the KV binding it says so', async () => {
  const { call } = service(false);
  assert.equal((await call('POST', '/shares', { body: locked() })).status, 503);
});

test('IPv6: the caps count a whole /56 as one connection', async () => {
  const { call } = service();
  // 3 different /64s inside one /56 (2001:db8:1:ab00::/56)
  for (const ip of ['2001:db8:1:ab00::1', '2001:db8:1:ab01::1', '2001:db8:1:abff::1']) assert.equal((await call('POST', '/shares', { body: locked(), ip })).status, 201);
  assert.equal((await call('POST', '/shares', { body: locked(), ip: '2001:db8:1:ab42::9' })).status, 429, 'the same /56');
  assert.equal((await call('POST', '/shares', { body: locked(), ip: '2001:db8:1:ac00::1' })).status, 201, 'the next /56');
});
