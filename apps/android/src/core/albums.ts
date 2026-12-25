import { type Imported, type LibraryItem, Ursa, withProgress } from 'ursa-core';

import { plural } from '@/format';

import { loadLibrary } from './library';
import { asWork } from './running';
import { createStore, singleFlight, useStore } from './state';
import { log } from './telemetry';

// Albums and other people's share links, as the core describes them in JSON
// (`ursa_client::albums`, `ursa_client::links`).

export type AlbumRole = 'owner' | 'contributor' | 'viewer';
export type AlbumPerson = { account: string; name: string; role: AlbumRole };

export type Album = {
  id: string;
  name: string;
  created_ms: number;
  role: AlbumRole;
  /** The owner's name; empty: this account's own. */
  owner: string;
  shared: boolean;
  members: AlbumPerson[];
  count: number;
  /** The front file's `key`. */
  cover: string | null;
};

/** What this app reads of any file someone else holds. */
type FileFacts = {
  name: string;
  size: number;
  mime: string;
  created_ms: number;
  modified_ms: number;
  width?: number | null;
  height?: number | null;
  has_thumb: boolean;
  /** Whether the library has it, as far as is known without comparing contents. */
  have: boolean;
};

export type AlbumFile = FileFacts & {
  key: string;
  /** Its id in this library; null: someone else added it. */
  file_id: string | null;
  /** Who added it; empty: this account. */
  by: string;
  added_ms: number;
};

/** An album open: everyone's files, and whose part could not be read now. */
export type AlbumContents = { album: Album; files: AlbumFile[]; missing: string[] };

export type AlbumInvite = { id: string; name: string; owner: string; role: AlbumRole };

/** Someone with an invite link, waiting to be let in to one of this account's albums. */
export type AlbumRequest = { album: string; album_name: string; account: string; name: string; role: AlbumRole; asked_ms: number };

/** An album this account asked to be let in to. */
export type AlbumAsk = { id: string; name: string; owner: string; asked_ms: number };

/** An invite link to one of this account's albums. */
export type AlbumLink = {
  id: string;
  album: string;
  link: string;
  role: AlbumRole;
  created_ms: number;
  expires_ms: number;
  uses: number | null;
  joined: number;
  approve: boolean;
  open: boolean;
};

/** What an invite link says, before using it. */
export type InvitePeek = {
  id: string;
  name: string;
  owner: string;
  role: AlbumRole;
  expires_ms: number;
  status: 'open' | 'expired' | 'yours' | 'joined' | 'asked';
};

export type OpenedLink = { link_id: string; name: string; bytes: number; ends_ms: number; files: (FileFacts & { index: number; dir: string })[] };

type AlbumsState = {
  albums: Album[];
  invites: AlbumInvite[];
  requests: AlbumRequest[];
  asked: AlbumAsk[];
  /** Whether someone may be let in, or this account may, at any time. */
  expecting: boolean;
  loaded: boolean;
  /** Said once: an album that ended, or one that could not be brought up to date. */
  notice: string | null;
  /** Bumped whenever an album may show something new. */
  version: number;
};

const EMPTY: AlbumsState = { albums: [], invites: [], requests: [], asked: [], expecting: false, loaded: false, notice: null, version: 0 };

export const albums = createStore<AlbumsState>(EMPTY);

export function useAlbums<U>(select: (s: AlbumsState) => U): U {
  return useStore(albums, select);
}

export function resetAlbums() {
  albums.set(EMPTY);
}

async function reload() {
  const list = JSON.parse(await Ursa.albums()) as Album[];
  albums.set((s) => ({ albums: list, loaded: true, version: s.version + 1 }));
}

/** The albums as this phone knows them, then what others changed since. */
export const refreshAlbums = singleFlight(async () => {
  await reload();
  const sync = JSON.parse(await Ursa.syncAlbums()) as {
    invites: AlbumInvite[];
    requests: AlbumRequest[];
    asked: AlbumAsk[];
    expecting: boolean;
    ended: string[];
    problems: string[];
  };
  if (sync.problems.length) log('WARN', 'albums: not all up to date', { count: sync.problems.length });
  albums.set({
    invites: sync.invites,
    requests: sync.requests,
    asked: sync.asked,
    expecting: sync.expecting,
    notice: sync.ended.length
      ? `No longer shared with you: ${sync.ended.join(', ')}.`
      : sync.problems.length
        ? `A shared album isn’t up to date: ${sync.problems[0]}`
        : null,
  });
  await reload();
});

export async function openAlbum(id: string): Promise<AlbumContents> {
  return JSON.parse(await Ursa.album(id)) as AlbumContents;
}

/** Runs a change, then shows the albums as they are, whether it worked or not. */
async function change<T>(run: () => Promise<T>): Promise<T> {
  try {
    return await run();
  } finally {
    await reload().catch(() => {});
  }
}

export const createAlbum = (name: string, fileIds: string[]) => change(() => Ursa.createAlbum(name, fileIds));
export const renameAlbum = (id: string, name: string) => change(() => Ursa.renameAlbum(id, name));
export const deleteAlbum = (id: string) => change(() => Ursa.deleteAlbum(id));
export const addToAlbum = (id: string, fileIds: string[]) => change(() => Ursa.addToAlbum(id, fileIds));
export const removeFromAlbum = (id: string, fileIds: string[]) => change(() => Ursa.removeFromAlbum(id, fileIds));
export const setAlbumCover = (id: string, fileId: string) => change(() => Ursa.setAlbumCover(id, fileId));
/** Replaces who is in an album. Someone let in since `seen` was shown stays in. */
export const setAlbumMembers = (id: string, people: { account: string; role: AlbumRole }[], seen: string[]) =>
  change(async () => {
    const now = (JSON.parse(await Ursa.albums()) as Album[]).find((a) => a.id === id);
    const since = (now?.members ?? []).filter((m) => !seen.includes(m.account)).map(({ account, role }) => ({ account, role }));
    await Ursa.setAlbumMembers(id, JSON.stringify([...people, ...since]));
  });

export async function albumLinks(id: string): Promise<AlbumLink[]> {
  return JSON.parse(await Ursa.albumLinks(id)) as AlbumLink[];
}

export async function createAlbumLink(id: string, o: { role: AlbumRole; days: number; uses: number | null; approve: boolean }): Promise<AlbumLink> {
  const link = JSON.parse(await Ursa.createAlbumLink(id, o.role, o.days * 86_400_000, o.uses, o.approve)) as AlbumLink;
  albums.set({ expecting: true });
  return link;
}

export const stopAlbumLink = (linkId: string) => Ursa.stopAlbumLink(linkId);

export async function answerRequest(r: AlbumRequest, accept: boolean) {
  await change(() => Ursa.answerAlbumRequest(r.album, r.account, accept));
  albums.set((s) => ({ requests: s.requests.filter((x) => x.album !== r.album || x.account !== r.account) }));
}

export const isInvite = (link: string) => link.trim().startsWith('ursa-album:');

export async function peekInvite(link: string): Promise<InvitePeek> {
  return JSON.parse(await Ursa.peekAlbumLink(link)) as InvitePeek;
}

/** Asks to be let in; the album shows up once its owner's app has let this account in. */
export async function askForAlbum(link: string): Promise<InvitePeek> {
  const p = JSON.parse(await Ursa.askForAlbum(link)) as InvitePeek;
  // A link without approval may let this account in at once.
  refreshAlbums().catch(() => {});
  return p;
}

export async function cancelAsk(id: string) {
  await Ursa.cancelAlbumAsk(id);
  albums.set((s) => ({ asked: s.asked.filter((a) => a.id !== id) }));
}

const answered = (id: string) => albums.set((s) => ({ invites: s.invites.filter((i) => i.id !== id) }));

export async function joinAlbum(id: string) {
  await change(() => Ursa.joinAlbum(id));
  answered(id);
}

/** Leaves someone's album, or turns an offer of one down. */
export async function leaveAlbum(id: string) {
  await change(() => Ursa.leaveAlbum(id));
  answered(id);
}

type OnProgress = (fraction: number) => void;
const fraction = (on?: OnProgress) => (done: number, total: number) => on?.(total > 0 ? done / total : 0);

/** Copies into the library, going on when the app leaves the screen. */
const adding = (run: (progress: (done: number, total: number) => void) => Promise<Imported>, onProgress?: OnProgress) =>
  asWork('Adding to your library', (progress) =>
    run((done, total) => {
      progress(done, total);
      fraction(onProgress)(done, total);
    }),
  );

/** What copying someone's files into the library did, in words. */
export function importedText({ added, already }: Imported): string {
  const had = `${already} ${already === 1 ? 'was' : 'were'} already in your library`;
  if (added === 0) return already === 0 ? 'Nothing to add.' : `Nothing new: ${had}.`;
  return `Added ${plural(added, 'file')} to your library.${already ? ` ${had}.` : ''}`;
}

/** Copies other people's files from an album into the library, but for those it has. */
export async function importAlbum(id: string, keys: string[], onProgress?: OnProgress): Promise<Imported> {
  const n = await adding((progress) => withProgress((task) => Ursa.importAlbum(id, keys, null, task), progress), onProgress);
  await loadLibrary({ fromNodes: false });
  // Its files now show as had.
  await reload().catch(() => {});
  return n;
}

/** Opens a link someone sent, spending one of its opens; null: it wants a passphrase. */
export async function openLink(url: string, passphrase: string | null): Promise<OpenedLink | null> {
  const r = JSON.parse(await Ursa.openLink(url, passphrase)) as { status: string } & OpenedLink;
  return r.status === 'needs_passphrase' ? null : r;
}

export async function importLink(link: OpenedLink, files: number[], onProgress?: OnProgress): Promise<Imported> {
  const n = await adding((progress) => withProgress((task) => Ursa.importLink(link.link_id, files, null, task), progress), onProgress);
  await loadLibrary({ fromNodes: false });
  return n;
}

// -----------------------------------------------------------------------------------------------
// Someone else's file, as the grid, thumbnails, viewer and saving take one of the library: a
// `LibraryItem` whose id says where it comes from.

export function albumItem(album: string, f: AlbumFile): LibraryItem {
  return item(f.file_id ?? `album|${album}|${f.key}`, f, f.added_ms);
}

export function linkItem(link: OpenedLink, f: OpenedLink['files'][number]): LibraryItem {
  return item(`link|${link.link_id}|${f.index}`, f, f.created_ms);
}

function item(fileId: string, f: FileFacts, addedMs: number): LibraryItem {
  return {
    fileId,
    name: f.name,
    size: f.size,
    mime: f.mime,
    createdMs: f.created_ms,
    modifiedMs: f.modified_ms,
    addedMs,
    width: f.width ?? null,
    height: f.height ?? null,
    hasThumb: f.has_thumb,
    dir: null,
    path: '',
  };
}

/** What the viewer swipes through when it is not the library: set, then open `/viewer?from=borrowed`. */
export const viewing = createStore<{ items: LibraryItem[] }>({ items: [] });
