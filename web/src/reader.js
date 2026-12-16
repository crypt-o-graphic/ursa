// The web reader: opens an Ursa share link in the browser (docs/design.md, "Links for people
// without Ursa").
//
// The link's secret is the URL fragment, which never leaves this page. The wasm core
// (crates/ursa-web, the apps' own share code) derives the keys from it, signs the gateway's
// challenge, opens the file list and decrypts each chunk. This script talks to the gateway: it
// makes a session key in WebCrypto that can't be exported, opens a session with it, and signs
// every chunk request with a DPoP proof (RFC 9449).

import init, { Link, open_chunk } from './pkg/ursa_web.js';

const PARALLEL = 3; // chunk requests in flight per download
const RETRIES = 4; // for a gateway that can't reach the files for a moment
const BLOB_LIMIT = 512 * 1024 * 1024; // above this, save straight to disk where the browser can
const PREVIEW_LIMIT = 64 * 1024 * 1024;
const THUMBS_PARALLEL = 4;

const $ = (id) => document.getElementById(id);
const utf8 = (s) => new TextEncoder().encode(s);

function b64(bytes) {
  let s = '';
  for (let i = 0; i < bytes.length; i++) s += String.fromCharCode(bytes[i]);
  return btoa(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function unb64(s) {
  s = s.replace(/-/g, '+').replace(/_/g, '/');
  while (s.length % 4) s += '=';
  const bin = atob(s);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

const hex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// Lets the page paint before a slow synchronous step (the passphrase stretch).
const paint = () => new Promise((r) => requestAnimationFrame(() => setTimeout(r, 0)));

function size(n) {
  if (n < 1024) return `${n} B`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let v = n / 1024;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u++;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[u]}`;
}

function day(ms) {
  return new Date(ms).toLocaleDateString(undefined, { day: 'numeric', month: 'long', year: 'numeric' });
}

class GatewayError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}

// What the gateway's refusals mean to someone holding the link.
function explain(e) {
  if (!(e instanceof GatewayError)) {
    return navigator.onLine === false ? "You're offline." : 'The share server could not be reached. Try again in a moment.';
  }
  const m = e.message || '';
  if (e.status === 404) return "This link doesn't work any more. It may have been stopped, or it's incomplete.";
  if (/expired/.test(m)) return 'This link has expired.';
  if (/been used/.test(m)) return 'This link has been used as many times as it allows.';
  if (/too many/.test(m)) return 'Too many wrong passphrases. Try again in ten minutes.';
  if (/stopped/.test(m)) return 'This link has been stopped.';
  if (/not reachable/.test(m)) return "The files can't be reached right now. Try again later.";
  if (/downloaded all/.test(m)) return 'This link has downloaded all it may in this session. Open it again to continue.';
  if (e.status === 401) return 'This session has ended. Reload the page to open the link again.';
  return m ? m.charAt(0).toUpperCase() + m.slice(1) + '.' : `The share server said ${e.status}.`;
}

// ------------------------------------------------------------------------------------------------
// The gateway

let clockOffset = 0; // the gateway's clock minus ours, so DPoP proofs aren't refused for skew

async function post(path, body) {
  const r = await fetch(path, {
    method: 'POST',
    headers: body ? { 'content-type': 'application/json' } : {},
    body: body ? JSON.stringify(body) : undefined,
    cache: 'no-store',
    credentials: 'omit',
  });
  const date = Date.parse(r.headers.get('date') || '');
  if (!Number.isNaN(date)) clockOffset = date - Date.now();
  let json = {};
  try {
    json = await r.json();
  } catch {
    // no body
  }
  if (!r.ok) throw new GatewayError(r.status, json.error || '');
  return json;
}

// The session: a token, and the key it is bound to (non-extractable: script can use it, nobody
// can copy it out).
const session = { id: '', token: '', key: null, pub: null };

async function proof(url) {
  const header = { typ: 'dpop+jwt', alg: 'EdDSA', jwk: { kty: 'OKP', crv: 'Ed25519', x: b64(session.pub) } };
  const ath = b64(new Uint8Array(await crypto.subtle.digest('SHA-256', utf8(session.token))));
  const claims = {
    jti: hex(crypto.getRandomValues(new Uint8Array(16))),
    htm: 'GET',
    htu: url,
    iat: Math.floor((Date.now() + clockOffset) / 1000),
    ath,
  };
  const signing = `${b64(utf8(JSON.stringify(header)))}.${b64(utf8(JSON.stringify(claims)))}`;
  const sig = new Uint8Array(await crypto.subtle.sign('Ed25519', session.key, utf8(signing)));
  return `${signing}.${b64(sig)}`;
}

// The nth sealed chunk, checked and decrypted.
async function chunk(n, ref) {
  const url = `${location.origin}/s/${session.id}/c/${n}`;
  for (let attempt = 0; ; attempt++) {
    let r;
    try {
      r = await fetch(url, {
        headers: { authorization: `DPoP ${session.token}`, dpop: await proof(url) },
        cache: 'no-store',
        credentials: 'omit',
      });
    } catch (e) {
      if (attempt >= RETRIES) throw e;
      await sleep(1000 * 2 ** attempt);
      continue;
    }
    const rotated = r.headers.get('ursa-session-token');
    if (rotated) {
      session.token = rotated;
      remember();
    }
    if (r.ok) {
      touch();
      return open_chunk(ref.id, ref.key, new Uint8Array(await r.arrayBuffer()));
    }
    let msg = '';
    try {
      msg = (await r.json()).error || '';
    } catch {
      // no body
    }
    if ((r.status === 502 || r.status === 503) && attempt < RETRIES) {
      await sleep(1000 * 2 ** attempt);
      continue;
    }
    if (r.status === 401) forget();
    throw new GatewayError(r.status, msg);
  }
}

// Calls sink with each chunk of a file, in order, fetching a few ahead.
async function eachChunk(file, sink) {
  const n = file.chunks.length;
  const inflight = new Map();
  let next = 0;
  for (let i = 0; i < n; i++) {
    while (next < n && inflight.size < PARALLEL) {
      const p = chunk(file.first + next, file.chunks[next]);
      p.catch(() => {}); // awaited below; this only quiets the ones abandoned after an error
      inflight.set(next, p);
      next++;
    }
    const bytes = await inflight.get(i);
    inflight.delete(i);
    await sink(bytes);
  }
}

// ------------------------------------------------------------------------------------------------
// Keeping the session across a reload, so reloading doesn't spend another of the link's opens.
// IndexedDB keeps the CryptoKey without exporting it.

function db() {
  return new Promise((resolve, reject) => {
    const req = indexedDB.open('ursa-reader', 1);
    req.onupgradeneeded = () => req.result.createObjectStore('sessions');
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

async function store(mode, fn) {
  try {
    const d = await db();
    return await new Promise((resolve, reject) => {
      const tx = d.transaction('sessions', mode);
      const req = fn(tx.objectStore('sessions'));
      tx.oncomplete = () => resolve(req && req.result);
      tx.onerror = () => reject(tx.error);
    });
  } catch {
    return undefined; // private browsing without IndexedDB: every load opens anew
  }
}

let saved = null; // what remember() writes: the sealed manifest and when the session ends

function remember() {
  if (!saved) return;
  const v = { token: session.token, key: session.key, pub: session.pub, ...saved };
  store('readwrite', (s) => s.put(v, session.id));
}

// The gateway ends a session after 30 idle minutes; a reload trusts a kept one for 25.
function touch() {
  if (saved && Date.now() - saved.at > 60_000) {
    saved.at = Date.now();
    remember();
  }
}

function forget() {
  saved = null;
  store('readwrite', (s) => s.delete(session.id));
}

async function recall(id) {
  const v = await store('readonly', (s) => s.get(id));
  if (!v || !(v.ends > Date.now()) || Date.now() - (v.at || 0) > 25 * 60 * 1000) return null;
  return v;
}

// ------------------------------------------------------------------------------------------------
// Opening

let manifest = null;

async function openWith(link, keys) {
  const ch = await post(`/s/${session.id}/challenge`);
  const pair = await crypto.subtle.generateKey({ name: 'Ed25519' }, false, ['sign', 'verify']);
  const pub = new Uint8Array(await crypto.subtle.exportKey('raw', pair.publicKey));
  const sig = keys.sign_open(unb64(ch.nonce), pub);
  const r = await post(`/s/${session.id}/open`, { nonce: ch.nonce, session_key: b64(pub), sig: b64(sig) });
  session.token = r.token;
  session.key = pair.privateKey;
  session.pub = pub;
  const m = JSON.parse(keys.open_manifest(unb64(r.manifest)));
  saved = { manifest: r.manifest, ends: r.ends_ms, at: Date.now() };
  remember();
  return { manifest: m, ends: r.ends_ms };
}

function status(text, spinning = true) {
  for (const s of ['unlock', 'share']) $(s).hidden = true;
  $('status').hidden = false;
  $('status-text').textContent = text;
  $('status').querySelector('.spinner').hidden = !spinning;
}

function askPassphrase(error) {
  return new Promise((resolve) => {
    $('status').hidden = true;
    $('unlock').hidden = false;
    $('unlock-error').hidden = !error;
    $('unlock-error').textContent = error || '';
    const input = $('passphrase');
    input.value = '';
    input.focus();
    $('unlock-form').onsubmit = (e) => {
      e.preventDefault();
      resolve(input.value);
    };
  });
}

async function keysFor(link, passphrase) {
  if (passphrase) {
    status('Unlocking…');
    await paint();
  }
  return link.keys(passphrase || undefined);
}

async function start() {
  const fragment = location.hash.slice(1);
  if (!fragment) {
    status('This is an Ursa share server. Open a share link to see what was shared with you.', false);
    return;
  }
  if (!window.crypto?.subtle || !window.indexedDB) {
    status('This browser is too old to open the link. Try a current Firefox, Safari, Chrome or Edge.', false);
    return;
  }
  await init();
  let link;
  try {
    link = new Link(fragment);
  } catch {
    status("This link is incomplete. Check you copied all of it, including the part after the #.", false);
    return;
  }
  session.id = link.id();

  // A session this browser already has for the link.
  const prior = await recall(session.id);
  if (prior) {
    Object.assign(session, { token: prior.token, key: prior.key, pub: prior.pub });
    saved = { manifest: prior.manifest, ends: prior.ends, at: prior.at };
    let passphrase;
    let error = '';
    for (;;) {
      try {
        const keys = await keysFor(link, passphrase);
        const m = JSON.parse(keys.open_manifest(unb64(prior.manifest)));
        keys.free();
        return show(m, prior.ends);
      } catch {
        // The manifest didn't open: the link has a passphrase (or a wrong one was typed).
        if (passphrase !== undefined) error = "That passphrase isn't right.";
        passphrase = await askPassphrase(error);
      }
    }
  }

  let passphrase;
  for (;;) {
    let keys;
    try {
      keys = await keysFor(link, passphrase);
    } catch (e) {
      status(String(e.message || e), false);
      return;
    }
    status('Opening the link…');
    try {
      const { manifest: m, ends } = await openWith(link, keys);
      return show(m, ends);
    } catch (e) {
      if (e instanceof GatewayError && e.status === 403) {
        passphrase = await askPassphrase(passphrase === undefined ? '' : "That passphrase isn't right.");
        continue;
      }
      if (e instanceof GatewayError && /too many/.test(e.message) && passphrase !== undefined) {
        passphrase = await askPassphrase(explain(e));
        continue;
      }
      status(explain(e), false);
      return;
    } finally {
      keys.free();
    }
  }
}

// ------------------------------------------------------------------------------------------------
// Showing the files

function kind(file) {
  const ext = file.name.includes('.') ? file.name.split('.').pop().slice(0, 4) : '';
  return ext || 'file';
}

// What a file is, from its stored type or else its extension (some devices store none).
const BY_EXT = {
  jpg: 'image/jpeg', jpeg: 'image/jpeg', png: 'image/png', gif: 'image/gif', webp: 'image/webp',
  avif: 'image/avif', bmp: 'image/bmp', svg: 'image/svg+xml', heic: 'image/heic',
  mp4: 'video/mp4', m4v: 'video/mp4', webm: 'video/webm', mov: 'video/quicktime',
  mp3: 'audio/mpeg', m4a: 'audio/mp4', wav: 'audio/wav', ogg: 'audio/ogg', flac: 'audio/flac',
  txt: 'text/plain', md: 'text/plain', csv: 'text/csv', log: 'text/plain', json: 'application/json',
  xml: 'application/xml', pdf: 'application/pdf', zip: 'application/zip',
};

function mimeOf(file) {
  if (file.mime && file.mime !== 'application/octet-stream') return file.mime;
  const ext = file.name.includes('.') ? file.name.split('.').pop().toLowerCase() : '';
  return BY_EXT[ext] || 'application/octet-stream';
}

function viewable(file) {
  return (
    file.size <= PREVIEW_LIMIT &&
    (/^image\/(jpeg|png|gif|webp|avif|bmp|svg\+xml)$/.test(file.mime) ||
      /^video\/(mp4|webm|quicktime)$/.test(file.mime) ||
      /^audio\//.test(file.mime) ||
      /^text\//.test(file.mime) ||
      /^application\/(json|xml)$/.test(file.mime))
  );
}

function show(m, ends) {
  manifest = m;
  for (const f of m.files) f.mime = mimeOf(f);
  // A shared folder's files all sit under its own name; the headings start below it.
  const top = m.files.length > 1 && m.files.every((f) => f.dir === m.name || f.dir.startsWith(`${m.name}/`));
  for (const f of m.files) f.shown = top ? f.dir.slice(m.name.length + 1) : f.dir;
  // Chunks are numbered as the gateway serves them: every file's in order, then the thumbnails.
  let n = 0;
  for (const f of m.files) {
    f.first = n;
    n += f.chunks.length;
  }
  for (const f of m.files) if (f.thumb) f.thumbAt = n++;

  document.title = `${m.name} · Ursa`;
  $('status').hidden = true;
  $('unlock').hidden = true;
  $('share').hidden = false;
  $('share-name').textContent = m.name;
  const total = m.files.reduce((a, f) => a + f.size, 0);
  const count = m.files.length === 1 ? '1 file' : `${m.files.length} files`;
  $('share-meta').textContent = `${count} · ${size(total)} · available until ${day(ends)}`;

  const list = $('files');
  list.replaceChildren();
  const files = [...m.files].sort((a, b) => a.shown.localeCompare(b.shown) || a.name.localeCompare(b.name));
  let dir = null;
  const thumbs = [];
  for (const f of files) {
    if (m.files.length > 1 && f.shown !== dir) {
      dir = f.shown;
      if (dir) {
        const li = document.createElement('li');
        li.className = 'dir';
        li.textContent = dir;
        list.append(li);
      }
    }
    list.append(row(f, thumbs));
  }

  const all = $('download-all');
  all.hidden = m.files.length < 2;
  all.onclick = () => downloadAll(all);
  loadThumbs(thumbs);
}

function row(f, thumbs) {
  const li = document.createElement('li');
  li.className = 'file';
  const thumb = document.createElement('div');
  thumb.className = 'thumb';
  thumb.textContent = kind(f);
  if (f.thumb) thumbs.push({ f, el: thumb });

  const info = document.createElement('div');
  info.className = 'info';
  const name = document.createElement('div');
  name.className = 'name';
  name.textContent = f.name;
  name.title = f.name;
  const sub = document.createElement('div');
  sub.className = 'sub';
  sub.textContent = size(f.size);
  const bar = document.createElement('div');
  bar.className = 'progress';
  bar.hidden = true;
  bar.append(document.createElement('div'));
  info.append(name, sub, bar);

  const actions = document.createElement('div');
  actions.className = 'actions';
  if (viewable(f)) {
    const view = document.createElement('button');
    view.textContent = 'View';
    view.onclick = () => preview(f, view);
    actions.append(view);
  }
  const save = document.createElement('button');
  save.textContent = 'Download';
  save.onclick = () => download(f, { button: save, bar, sub });
  actions.append(save);
  f.ui = { button: save, bar, sub };

  li.append(thumb, info, actions);
  return li;
}

async function loadThumbs(items) {
  const queue = [...items];
  const work = async () => {
    for (let t = queue.shift(); t; t = queue.shift()) {
      try {
        const bytes = await chunk(t.f.thumbAt, t.f.thumb);
        const img = document.createElement('img');
        img.alt = '';
        img.src = URL.createObjectURL(new Blob([bytes], { type: 'image/jpeg' }));
        t.el.replaceChildren(img);
      } catch {
        // the type label stays
      }
    }
  };
  await Promise.all(Array.from({ length: THUMBS_PARALLEL }, work));
}

function fail(e) {
  const el = $('share-error');
  el.hidden = false;
  el.textContent = explain(e);
}

// ------------------------------------------------------------------------------------------------
// Downloading

function saveBlob(blob, name) {
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = name;
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(a.href), 60_000);
}

// Fetches a file into a sink, showing progress on its row.
async function fetchInto(f, ui, sink) {
  let done = 0;
  ui.bar.hidden = false;
  const fill = ui.bar.firstChild;
  fill.style.width = '0%';
  await eachChunk(f, async (bytes) => {
    await sink(bytes);
    done += bytes.length;
    fill.style.width = `${f.size ? Math.round((done / f.size) * 100) : 100}%`;
    ui.sub.textContent = `${size(done)} of ${size(f.size)}`;
  });
}

async function download(f, ui, dirHandle) {
  ui.button.disabled = true;
  $('share-error').hidden = true;
  let writable = null;
  try {
    if (dirHandle) {
      writable = await (await fileIn(dirHandle, f)).createWritable();
    } else if (f.size > BLOB_LIMIT && window.showSaveFilePicker) {
      try {
        writable = await (await window.showSaveFilePicker({ suggestedName: f.name })).createWritable();
      } catch (e) {
        if (e.name === 'AbortError') return false;
      }
    }
    const parts = [];
    await fetchInto(f, ui, async (bytes) => (writable ? writable.write(bytes) : parts.push(bytes)));
    if (writable) await writable.close();
    else saveBlob(new Blob(parts, { type: f.mime || 'application/octet-stream' }), f.name);
    ui.sub.textContent = `${size(f.size)} · downloaded`;
    return true;
  } catch (e) {
    if (writable) await writable.abort().catch(() => {});
    ui.sub.textContent = size(f.size);
    fail(e);
    return false;
  } finally {
    ui.button.disabled = false;
    ui.bar.hidden = true;
  }
}

async function fileIn(root, f) {
  let dir = root;
  for (const part of f.dir.split('/').filter(Boolean)) dir = await dir.getDirectoryHandle(part, { create: true });
  return dir.getFileHandle(f.name, { create: true });
}

async function downloadAll(button) {
  // Into a folder the person picks, keeping the share's own folders, where the browser can;
  // otherwise one download per file.
  let root = null;
  if (window.showDirectoryPicker) {
    try {
      root = await window.showDirectoryPicker({ mode: 'readwrite' });
    } catch (e) {
      if (e.name === 'AbortError') return;
    }
  }
  button.disabled = true;
  try {
    for (const f of manifest.files) {
      if (!(await download(f, f.ui, root))) break;
    }
  } finally {
    button.disabled = false;
  }
}

// ------------------------------------------------------------------------------------------------
// Viewing

let viewing = null;

async function preview(f, button) {
  button.disabled = true;
  $('share-error').hidden = true;
  const parts = [];
  try {
    await fetchInto(f, f.ui, async (bytes) => parts.push(bytes));
  } catch (e) {
    fail(e);
    return;
  } finally {
    button.disabled = false;
    f.ui.bar.hidden = true;
    f.ui.sub.textContent = size(f.size);
  }
  const blob = new Blob(parts, { type: f.mime });
  const url = URL.createObjectURL(blob);
  let el;
  if (f.mime.startsWith('image/')) {
    el = document.createElement('img');
    el.alt = f.name;
    el.src = url;
  } else if (f.mime.startsWith('video/') || f.mime.startsWith('audio/')) {
    el = document.createElement(f.mime.startsWith('video/') ? 'video' : 'audio');
    el.controls = true;
    el.autoplay = true;
    el.src = url;
  } else {
    el = document.createElement('pre');
    el.textContent = await blob.text();
  }
  viewing = { url, blob, f };
  $('viewer-name').textContent = f.name;
  $('viewer-body').replaceChildren(el);
  $('viewer').hidden = false;
}

function closeViewer() {
  if (!viewing) return;
  $('viewer').hidden = true;
  $('viewer-body').replaceChildren();
  URL.revokeObjectURL(viewing.url);
  viewing = null;
}

$('viewer-close').onclick = closeViewer;
$('viewer-save').onclick = () => viewing && saveBlob(viewing.blob, viewing.f.name);
document.addEventListener('keydown', (e) => e.key === 'Escape' && closeViewer());
window.addEventListener('hashchange', () => location.reload());

start().catch((e) => {
  console.error(e);
  status(explain(e), false);
});
