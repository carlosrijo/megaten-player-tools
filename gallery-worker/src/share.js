// "Open in browser": BABEL uploads one character's page data, locked (encrypted) in BABEL, and the website shows it.
// The key is only in the player's link (after the #, which browsers never send) and their browser: this service only
// ever holds locked bytes it can't read.
//
//   POST   /shares          body: the locked bytes         -> 201 { ok, id, secret }   (from BABEL: no browser Origin)
//   PUT    /shares/<id>     Authorization: Bearer <secret>  -> { ok, id }   (a new upload; the 30 days start again)
//   DELETE /shares/<id>     Authorization: Bearer <secret>  -> { ok }
//   GET    /shares/<id>                                    -> the locked bytes (anyone with the id; only the key opens them)
//
// Stored in Workers KV (binding SHARES) as "s:<id>", with the secret's SHA-256 in its metadata. Cloudflare deletes it
// SHARE_DAYS after the last upload. The locked bytes: 1 (format), a 12-byte IV, then AES-256-GCM of the gzipped JSON.
//
// KV's free plan is shared by the whole account (the feedback Worker's attachments too): 1,000 writes a day and 1 GB.
// So uploads are counted in D1 (share_writes): a few new shares and some updates per address a day (IPv6 by its /56),
// and a total a day for everyone. That keeps writes for the feedback Worker, and slows how fast storage can grow: at
// most CREATES_ALL x MAX_SHARE (25 MB) a day. It isn't a hard cap: an update restarts the 30 days, so links kept
// alive pile up past CREATES_ALL x SHARE_DAYS, and reaching 1 GB (with the feedback files) would take 40+ days of
// someone taking every day's new links and keeping them all updated.

import { newId, newSecret, sha256, reply, limited, addressHash } from './gallery.js';

export const MAX_SHARE = 512 * 1024;   // a real character is about 350 KB locked (pictures inside)
export const SHARE_DAYS = 30;
export const FORMAT = 1;
export const CREATES_PER_DAY = 3;      // new shares from one address in 24 hours (one per character, a new key now and then)
export const WRITES_PER_DAY = 30;      // uploads of any kind from one address in 24 hours
export const CREATES_ALL = 50;         // new shares from everyone in 24 hours
export const WRITES_ALL = 400;         // uploads from everyone in 24 hours (the feedback Worker needs the rest)
const MIN_SHARE = 1 + 12 + 16;         // format, IV, the GCM tag
const DAY = 24 * 3600 * 1000;

const key = (id) => `s:${id}`;
const busy = () => reply(429, { ok: false, error: 'That was a lot at once. Wait a minute, then try again.' });

export async function shares(request, env, path, fromApp) {
  if (!env.SHARES) return reply(503, { ok: false, error: 'Open in browser isn’t switched on yet.' });
  const m = request.method;
  if (path === '/shares') {
    if (m !== 'POST') return reply(405, { ok: false, error: 'Use POST.' });
    if (!fromApp) return reply(403, { ok: false, error: 'Characters are sent from BABEL.' });
    return create(request, env);
  }
  const mm = /^\/shares\/([A-Za-z0-9]{10})$/.exec(path);
  if (!mm) return reply(404, { ok: false, error: 'Not found.' });
  const id = mm[1];
  if (m === 'GET') return show(env, id);
  if (!fromApp) return reply(403, { ok: false, error: 'Characters are sent from BABEL.' });
  if (m === 'PUT') return update(request, env, id);
  if (m === 'DELETE') return remove(request, env, id);
  return reply(405, { ok: false, error: 'Use GET, PUT or DELETE.' });
}

// The body, counted as it arrives: never more than MAX_SHARE is read, with or without a Content-Length.
async function readBody(request) {
  const tooBig = { error: [413, 'That is too big to send.'] };
  if (Number(request.headers.get('Content-Length') || 0) > MAX_SHARE) return tooBig;
  if (!request.body) return { error: [400, 'That isn’t a character from BABEL.'] };
  const reader = request.body.getReader();
  const parts = [];
  let n = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    n += value.length;
    if (n > MAX_SHARE) { await reader.cancel(); return tooBig; }
    parts.push(value);
  }
  const b = new Uint8Array(n);
  let at = 0;
  for (const p of parts) { b.set(p, at); at += p.length; }
  if (b.length < MIN_SHARE || b[0] !== FORMAT) return { error: [400, 'That isn’t a character from BABEL.'] };
  return { bytes: b };
}

// The daily caps: null when this upload may go ahead (and it is counted), or the answer to give.
async function allowance(request, env, kind) {
  const now = Date.now();
  const who = await addressHash(request, env, true);   // IPv6 by its /56: one connection, one person
  await env.DB.prepare('DELETE FROM share_writes WHERE at < ?').bind(now - DAY).run();
  const mine = await env.DB.prepare("SELECT COUNT(*) AS n, SUM(kind = 'c') AS c FROM share_writes WHERE who = ?").bind(who).first();
  const all = await env.DB.prepare("SELECT COUNT(*) AS n, SUM(kind = 'c') AS c FROM share_writes").first();
  if (kind === 'c' && (mine.c || 0) >= CREATES_PER_DAY) return reply(429, { ok: false, error: 'That’s enough new links for today from here. Try again tomorrow.' });
  if (mine.n >= WRITES_PER_DAY) return reply(429, { ok: false, error: 'That’s a lot of updates today. Try again tomorrow.' });
  if ((kind === 'c' && (all.c || 0) >= CREATES_ALL) || all.n >= WRITES_ALL) return reply(503, { ok: false, error: 'Open in browser is full for today. Try again tomorrow.' });
  await env.DB.prepare('INSERT INTO share_writes (who, kind, at) VALUES (?, ?, ?)').bind(who, kind, now).run();
  return null;
}

async function put(env, id, bytes, hash) {
  await env.SHARES.put(key(id), bytes, { expirationTtl: SHARE_DAYS * 24 * 3600, metadata: { h: hash, u: Date.now() } });
}

async function create(request, env) {
  if (await limited(request, env)) return busy();
  const r = await readBody(request);
  if (r.error) return reply(r.error[0], { ok: false, error: r.error[1] });
  const no = await allowance(request, env, 'c');
  if (no) return no;
  const id = newId();
  const secret = newSecret();
  await put(env, id, r.bytes, await sha256(secret));
  return reply(201, { ok: true, id, secret });
}

// the stored entry's metadata when the request holds its secret: { meta } or { res } (the answer to give)
async function owned(request, env, id) {
  const got = await env.SHARES.getWithMetadata(key(id), 'stream');
  if (got.value) await got.value.cancel();
  if (!got.metadata) return { res: reply(404, { ok: false, error: 'Not found. It may have been more than 30 days since it was sent.' }) };
  const auth = /^Bearer ([A-Za-z0-9_-]{43})$/.exec(request.headers.get('Authorization') || '');
  if (!auth || (await sha256(auth[1])) !== got.metadata.h) return { res: reply(403, { ok: false, error: 'That isn’t yours to change.' }) };
  return { meta: got.metadata };
}

async function update(request, env, id) {
  if (await limited(request, env)) return busy();
  const o = await owned(request, env, id);
  if (o.res) return o.res;
  const r = await readBody(request);
  if (r.error) return reply(r.error[0], { ok: false, error: r.error[1] });
  const no = await allowance(request, env, 'u');
  if (no) return no;
  await put(env, id, r.bytes, o.meta.h);
  return reply(200, { ok: true, id });
}

async function remove(request, env, id) {
  if (await limited(request, env)) return busy();
  const o = await owned(request, env, id);
  if (o.res) return o.res;
  await env.SHARES.delete(key(id));
  return reply(200, { ok: true });
}

async function show(env, id) {
  const bytes = await env.SHARES.get(key(id), 'arrayBuffer');
  if (!bytes) return reply(404, { ok: false, error: 'Not found. It may have been more than 30 days since it was sent.' });
  return new Response(bytes, {
    headers: { 'Content-Type': 'application/octet-stream', 'Cache-Control': 'no-store', 'X-Robots-Tag': 'noindex, nofollow' },
  });
}
