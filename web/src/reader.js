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
const TILE_LIMIT = 12 * 1024 * 1024; // a photo with no thumbnail is fetched whole for its tile below this
const CACHE_LIMIT = 256 * 1024 * 1024; // decrypted files kept for the viewer and downloads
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

// The request got no answer at all.
class Unreachable extends Error {}

async function request(url, options) {
  try {
    return await fetch(url, { cache: 'no-store', credentials: 'omit', ...options });
  } catch (e) {
    throw new Unreachable(String(e), { cause: e });
  }
}

// What went wrong, to someone holding the link.
function explain(e) {
  if (!(e instanceof GatewayError) && !(e instanceof Unreachable)) {
    console.error(e);
    return "This page couldn't show the files. Reload it, or try another browser.";
  }
  if (e instanceof Unreachable) {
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
  const r = await request(path, {
    method: 'POST',
    headers: body ? { 'content-type': 'application/json' } : {},
    body: body ? JSON.stringify(body) : undefined,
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
      r = await request(url, {
        headers: { authorization: `DPoP ${session.token}`, dpop: await proof(url) },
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
      const sealed = await r.arrayBuffer().catch((e) => {
        throw new Unreachable(String(e), { cause: e }); // cut off part way
      });
      return open_chunk(ref.id, ref.key, new Uint8Array(sealed));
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
  for (const s of ['unlock', 'share', 'heading', 'download-all']) $(s).hidden = true;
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
      let m;
      try {
        const keys = await keysFor(link, passphrase);
        m = JSON.parse(keys.open_manifest(unb64(prior.manifest)));
        keys.free();
      } catch {
        // The manifest didn't open: the link has a passphrase (or a wrong one was typed).
        if (passphrase !== undefined) error = "That passphrase isn't right.";
        passphrase = await askPassphrase(error);
        continue;
      }
      return show(m, prior.ends);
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
// What files are

// From the stored type, or else the extension (some devices store none).
const BY_EXT = {
  jpg: 'image/jpeg', jpeg: 'image/jpeg', png: 'image/png', gif: 'image/gif', webp: 'image/webp',
  avif: 'image/avif', bmp: 'image/bmp', svg: 'image/svg+xml', heic: 'image/heic', heif: 'image/heif',
  mp4: 'video/mp4', m4v: 'video/mp4', webm: 'video/webm', mov: 'video/quicktime',
  mp3: 'audio/mpeg', m4a: 'audio/mp4', wav: 'audio/wav', ogg: 'audio/ogg', flac: 'audio/flac',
  txt: 'text/plain', md: 'text/plain', csv: 'text/csv', log: 'text/plain', json: 'application/json',
  xml: 'application/xml', pdf: 'application/pdf', zip: 'application/zip',
};

// The stored type, unless it is missing, generic or one the browser can't show while the
// extension names one it can (devices don't all store the same types).
function mimeOf(file) {
  const ext = file.name.includes('.') ? file.name.split('.').pop().toLowerCase() : '';
  const byExt = BY_EXT[ext];
  const stored = (file.mime || '').toLowerCase().split(';')[0].trim().replace('image/jpg', 'image/jpeg');
  if (!stored || stored === 'application/octet-stream') return byExt || 'application/octet-stream';
  if (byExt && !shows(stored) && shows(byExt) && stored.split('/')[0] === byExt.split('/')[0]) return byExt;
  return stored;
}

const shows = (mime) => SHOWS_IMAGE.test(mime) || SHOWS_VIDEO.test(mime);

// What the browser can show itself.
const SHOWS_IMAGE = /^image\/(jpeg|png|gif|webp|avif|bmp|svg\+xml)$/;
const SHOWS_VIDEO = /^video\/(mp4|webm|quicktime)$/;

function isPhoto(f) {
  return SHOWS_IMAGE.test(f.mime) || SHOWS_VIDEO.test(f.mime) || (/^(image|video)\//.test(f.mime) && f.thumb);
}

function viewable(f) {
  return (
    f.size <= PREVIEW_LIMIT &&
    (f.mime.startsWith('image/') || SHOWS_VIDEO.test(f.mime) || /^audio\//.test(f.mime) ||
      /^text\//.test(f.mime) || /^application\/(json|xml)$/.test(f.mime))
  );
}

function kindName(f) {
  if (f.mime.startsWith('image/')) return 'Image';
  if (f.mime.startsWith('video/')) return 'Video';
  if (f.mime.startsWith('audio/')) return 'Audio';
  if (f.mime === 'application/pdf') return 'PDF document';
  if (f.mime.startsWith('text/') || f.mime === 'application/json') return 'Text';
  if (/zip|tar|gzip|7z|rar/.test(f.mime)) return 'Archive';
  const ext = f.name.includes('.') ? f.name.split('.').pop().toUpperCase() : '';
  return ext ? `${ext} file` : 'File';
}

// Line icons in the app's SF Symbols style, on a 20-unit grid.
const ICONS = {
  doc: 'M5.5 2.5h6l4 4v10a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1v-13a1 1 0 0 1 1-1zM11.5 2.5v4h4M7.5 10.5h5M7.5 13.5h5',
  photo: 'M3.5 4.5h13a1 1 0 0 1 1 1v9a1 1 0 0 1-1 1h-13a1 1 0 0 1-1-1v-9a1 1 0 0 1 1-1zM2.5 13l4-4 3.5 3.5 2.5-2.5 5 4.5M13 7.8a.8.8 0 1 0 0 .01',
  film: 'M3.5 4.5h13a1 1 0 0 1 1 1v9a1 1 0 0 1-1 1h-13a1 1 0 0 1-1-1v-9a1 1 0 0 1 1-1zM8.5 7.5v5l4-2.5z',
  music: 'M7.5 14.5v-10l9-2v10M7.5 14.5a2 2 0 1 1-2-2 2 2 0 0 1 2 2zM16.5 12.5a2 2 0 1 1-2-2 2 2 0 0 1 2 2z',
  archive: 'M3.5 4.5h13v3h-13zM4.5 7.5v8a1 1 0 0 0 1 1h9a1 1 0 0 0 1-1v-8M8.5 10.5h3',
  folder: 'M2.5 5.5a1 1 0 0 1 1-1h4l1.5 2h7.5a1 1 0 0 1 1 1v8a1 1 0 0 1-1 1h-13a1 1 0 0 1-1-1z',
  download: 'M10 3v10M6 9l4 4 4-4M4 16.5h12',
  eye: 'M1.8 10s3-5.5 8.2-5.5 8.2 5.5 8.2 5.5-3 5.5-8.2 5.5S1.8 10 1.8 10zM10 12.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5z',
  play: 'M6 4l10 6-10 6z',
};

function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 20 20');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  path.setAttribute('d', ICONS[name]);
  if (name === 'play') {
    path.setAttribute('fill', 'currentColor');
  } else {
    path.setAttribute('fill', 'none');
    path.setAttribute('stroke', 'currentColor');
    path.setAttribute('stroke-width', '1.5');
    path.setAttribute('stroke-linecap', 'round');
    path.setAttribute('stroke-linejoin', 'round');
  }
  svg.append(path);
  return svg;
}

function iconFor(f) {
  if (f.mime.startsWith('image/')) return 'photo';
  if (f.mime.startsWith('video/')) return 'film';
  if (f.mime.startsWith('audio/')) return 'music';
  if (/zip|tar|gzip|7z|rar/.test(f.mime)) return 'archive';
  return 'doc';
}

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
}

// ------------------------------------------------------------------------------------------------
// Showing the share

let photos = [];

function show(m, ends) {
  manifest = m;
  for (const f of m.files) {
    f.dir ??= ''; // the manifest leaves it out for a file at the top
    f.mime = mimeOf(f);
  }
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
  $('heading').hidden = false;
  $('share-name').textContent = m.name;
  const total = m.files.reduce((a, f) => a + f.size, 0);
  const count = m.files.length === 1 ? '1 item' : `${m.files.length} items`;
  $('share-meta').textContent = `${count} · ${size(total)} · until ${day(ends)}`;

  const byPlace = (a, b) => a.shown.localeCompare(b.shown) || a.name.localeCompare(b.name);
  photos = m.files.filter(isPhoto).sort(byPlace);
  const others = m.files.filter((f) => !isPhoto(f)).sort(byPlace);

  // Photos: a grid, as in the app.
  const grid = $('grid');
  grid.replaceChildren();
  grid.classList.toggle('few', photos.length < 4);
  const thumbs = [];
  photos.forEach((f, i) => grid.append(tile(f, i, thumbs)));
  $('photos').hidden = photos.length === 0;

  // Everything else: a list, grouped by folder.
  const list = $('files');
  list.replaceChildren();
  let dir = null;
  for (const f of others) {
    if (m.files.length > 1 && f.shown !== dir) {
      dir = f.shown;
      if (dir) {
        const li = el('li', 'folder');
        li.append(icon('folder'), el('span', '', dir));
        list.append(li);
      }
    }
    list.append(row(f));
  }
  $('others').hidden = others.length === 0;
  $('others-title').hidden = photos.length === 0;

  const all = $('download-all');
  all.hidden = false;
  all.textContent = m.files.length > 1 ? 'Download All' : 'Download';
  all.onclick = () => (m.files.length > 1 ? downloadAll(all) : download(m.files[0], ui(m.files[0])));
  loadTiles(thumbs);
}

function tile(f, i, thumbs) {
  const b = el('button', 'tile');
  b.title = f.name;
  b.setAttribute('aria-label', f.name);
  const glyph = el('div', 'glyph');
  glyph.append(icon(f.mime.startsWith('video/') ? 'film' : 'photo'));
  b.append(glyph);
  if (f.mime.startsWith('video/')) {
    const badge = el('span', 'badge');
    badge.append(icon('play'), document.createTextNode(size(f.size)));
    b.append(badge);
  }
  b.onclick = () => openViewer(i);
  if (f.thumb || (SHOWS_IMAGE.test(f.mime) && f.size <= TILE_LIMIT)) thumbs.push({ f, el: b });
  return b;
}

function row(f) {
  const li = el('li', 'row');
  const kind = el('div', 'kind');
  kind.append(icon(iconFor(f)));
  const info = el('div', 'info');
  const name = el('div', 'name', f.name);
  name.title = f.name;
  const sub = el('div', 'sub', `${size(f.size)} · ${kindName(f)}`);
  const bar = el('div', 'progress');
  bar.hidden = true;
  bar.append(el('div'));
  info.append(name, sub, bar);

  const actions = el('div', 'actions');
  if (viewable(f)) {
    const view = el('button', 'icon');
    view.title = 'View';
    view.setAttribute('aria-label', `View ${f.name}`);
    view.append(icon('eye'));
    view.onclick = () => preview(f, view);
    actions.append(view);
  }
  const save = el('button', 'icon');
  save.title = 'Download';
  save.setAttribute('aria-label', `Download ${f.name}`);
  save.append(icon('download'));
  save.onclick = () => download(f, ui(f));
  actions.append(save);
  f.row = { button: save, bar, sub, label: `${size(f.size)} · ${kindName(f)}` };

  li.append(kind, info, actions);
  return li;
}

// Tiles fill in as they scroll into view: the thumbnail, or a small photo itself.
function loadTiles(items) {
  const queue = [];
  let running = 0;
  const pump = () => {
    while (running < THUMBS_PARALLEL && queue.length) {
      const t = queue.shift();
      running++;
      (t.f.thumb ? chunk(t.f.thumbAt, t.f.thumb).then((b) => new Blob([b], { type: 'image/jpeg' })) : blobOf(t.f))
        .then((blob) => {
          const img = el('img');
          img.alt = '';
          img.src = URL.createObjectURL(blob);
          img.onload = () => t.el.querySelector('.glyph')?.remove();
          img.onerror = () => img.remove();
          t.el.prepend(img);
        })
        .catch(() => {})
        .finally(() => {
          running--;
          pump();
        });
    }
  };
  const seen = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (!e.isIntersecting) continue;
        seen.unobserve(e.target);
        queue.push(items.find((t) => t.el === e.target));
      }
      pump();
    },
    { rootMargin: '400px' },
  );
  for (const t of items) seen.observe(t.el);
}

function fail(e) {
  const p = $('share-error');
  p.hidden = false;
  p.textContent = explain(e);
}

// ------------------------------------------------------------------------------------------------
// Fetching whole files

const cache = new Map(); // file → decrypted Blob
let cached = 0;

// Progress for one file: its row in the list, or the toolbar for a photo.
function ui(f) {
  if (f.row) {
    const r = f.row;
    return {
      button: r.button,
      start() {
        r.button.disabled = true;
        r.bar.hidden = false;
        r.bar.firstChild.style.width = '0%';
      },
      step(done) {
        r.bar.firstChild.style.width = `${f.size ? Math.round((done / f.size) * 100) : 100}%`;
        r.sub.textContent = `${size(done)} of ${size(f.size)}`;
      },
      end(ok) {
        r.button.disabled = false;
        r.bar.hidden = true;
        r.sub.textContent = ok ? `${r.label} · Downloaded` : r.label;
      },
    };
  }
  const meta = $('share-meta');
  const before = meta.textContent;
  return {
    start() {},
    step(done) {
      meta.textContent = `${f.name}: ${size(done)} of ${size(f.size)}`;
    },
    end() {
      meta.textContent = before;
    },
  };
}

async function blobOf(f, progress) {
  if (cache.has(f)) return cache.get(f);
  const parts = [];
  let done = 0;
  await eachChunk(f, async (bytes) => {
    parts.push(bytes);
    done += bytes.length;
    progress?.(done);
  });
  const blob = new Blob(parts, { type: f.mime });
  if (cached + f.size <= CACHE_LIMIT) {
    cache.set(f, blob);
    cached += f.size;
  }
  return blob;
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

async function download(f, u, dirHandle) {
  $('share-error').hidden = true;
  let writable = null;
  try {
    if (dirHandle) {
      writable = await (await fileIn(dirHandle, f)).createWritable();
    } else if (f.size > BLOB_LIMIT && !cache.has(f) && window.showSaveFilePicker) {
      try {
        writable = await (await window.showSaveFilePicker({ suggestedName: f.name })).createWritable();
      } catch (e) {
        if (e.name === 'AbortError') return false;
      }
    }
    u.start();
    if (writable && cache.has(f)) {
      await writable.write(cache.get(f));
    } else if (writable) {
      let done = 0;
      await eachChunk(f, async (bytes) => {
        await writable.write(bytes);
        done += bytes.length;
        u.step(done);
      });
    }
    if (writable) await writable.close();
    else saveBlob(await blobOf(f, (d) => u.step(d)), f.name);
    u.end(true);
    return true;
  } catch (e) {
    if (writable) await writable.abort().catch(() => {});
    u.end(false);
    fail(e);
    return false;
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
  const label = button.textContent;
  try {
    const files = manifest.files;
    for (let i = 0; i < files.length; i++) {
      button.textContent = `${i + 1} of ${files.length}…`;
      if (!(await download(files[i], ui(files[i]), root))) break;
    }
  } finally {
    button.disabled = false;
    button.textContent = label;
  }
}

// ------------------------------------------------------------------------------------------------
// Viewing: photos with ← and → between them, and any other file that the browser can show

let viewing = null;
let seq = 0; // so a slow fetch can't replace what was opened after it

function viewerFrame(f, label) {
  $('viewer').hidden = false;
  $('viewer-name').textContent = f.name;
  $('viewer-count').textContent = label || '';
  const nav = label !== undefined && photos.length > 1;
  $('viewer-prev').hidden = !nav;
  $('viewer-next').hidden = !nav;
  const spin = el('div', 'spinner');
  $('viewer-body').replaceChildren(spin);
}

// When the browser can't show a file after all: say so, and offer it instead.
function cantShow(f) {
  const box = el('div', 'cant');
  box.append(el('p', '', "This browser can't show this file."));
  const b = el('button', 'glass', 'Download it');
  b.onclick = () => (viewing?.blob ? saveBlob(viewing.blob, f.name) : download(f, ui(f)));
  box.append(b);
  $('viewer-body').replaceChildren(box);
}

async function render(f, blob) {
  const url = URL.createObjectURL(blob);
  let node;
  if (f.mime.startsWith('image/')) {
    node = el('img');
    node.alt = f.name;
    node.onerror = () => cantShow(f);
    node.src = url;
  } else if (f.mime.startsWith('video/') || f.mime.startsWith('audio/')) {
    node = el(f.mime.startsWith('video/') ? 'video' : 'audio');
    node.controls = true;
    node.onerror = () => cantShow(f);
    node.autoplay = true;
    node.src = url;
  } else {
    node = el('pre', '', await blob.text());
  }
  if (viewing) URL.revokeObjectURL(viewing.url);
  viewing = { url, blob, f };
  $('viewer-body').replaceChildren(node);
}

async function openViewer(i) {
  const f = photos[i];
  const mine = ++seq;
  viewerFrame(f, `${i + 1} of ${photos.length}`);
  $('viewer').dataset.index = i;
  // Any image is tried (Safari shows HEIC, for one); what the browser can't show offers a download.
  if (!f.mime.startsWith('image/') && !SHOWS_VIDEO.test(f.mime)) {
    viewing = { url: '', blob: null, f };
    cantShow(f);
    return;
  }
  try {
    const blob = await blobOf(f);
    if (mine === seq) await render(f, blob);
  } catch (e) {
    if (mine === seq) $('viewer-body').replaceChildren(el('p', '', explain(e)));
  }
}

async function preview(f, button) {
  button.disabled = true;
  $('share-error').hidden = true;
  const mine = ++seq;
  delete $('viewer').dataset.index;
  viewerFrame(f);
  const u = ui(f);
  u.start();
  try {
    const blob = await blobOf(f, (d) => u.step(d));
    if (mine === seq) await render(f, blob);
  } catch (e) {
    closeViewer();
    fail(e);
  } finally {
    u.end(false);
    button.disabled = false;
  }
}

function step(by) {
  const at = $('viewer').dataset.index;
  if ($('viewer').hidden || at === undefined || photos.length < 2) return;
  openViewer((Number(at) + by + photos.length) % photos.length);
}

function closeViewer() {
  seq++;
  $('viewer').hidden = true;
  $('viewer-body').replaceChildren();
  if (viewing?.url) URL.revokeObjectURL(viewing.url);
  viewing = null;
}

$('viewer-close').onclick = closeViewer;
$('viewer-prev').onclick = () => step(-1);
$('viewer-next').onclick = () => step(1);
$('viewer-save').onclick = () => {
  if (!viewing) return;
  if (viewing.blob) saveBlob(viewing.blob, viewing.f.name);
  else download(viewing.f, ui(viewing.f));
};
document.addEventListener('keydown', (e) => {
  if ($('viewer').hidden) return;
  if (e.key === 'Escape') closeViewer();
  else if (e.key === 'ArrowLeft') step(-1);
  else if (e.key === 'ArrowRight') step(1);
});
window.addEventListener('hashchange', () => location.reload());

start().catch((e) => {
  status(explain(e), false);
});
