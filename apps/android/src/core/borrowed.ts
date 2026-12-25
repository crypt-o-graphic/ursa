import { Ursa } from 'ursa-core';

/** Where a file that is not in the library comes from, read from the id `albums.ts` gave it. */
type Borrowed = { kind: 'album'; id: string; key: string } | { kind: 'link'; id: string; index: number };

export function borrowed(fileId: string): Borrowed | null {
  const [kind, id, rest] = fileId.split('|');
  if (kind === 'album' && rest) return { kind, id, key: rest };
  if (kind === 'link' && rest) return { kind, id, index: Number(rest) };
  return null;
}

/** A thumbnail's file:// URI, whoever's file it is. */
export function thumbUri(fileId: string): Promise<string> {
  const b = borrowed(fileId);
  if (b?.kind === 'album') return Ursa.albumThumb(b.id, b.key);
  if (b?.kind === 'link') return Ursa.linkThumb(b.id, b.index);
  return Ursa.thumb(fileId);
}

/** Downloads a file into the cache (once), whoever's it is. */
export function fetchUri(fileId: string, name: string, task: string): Promise<string> {
  const b = borrowed(fileId);
  if (b?.kind === 'album') return Ursa.downloadAlbumFile(b.id, b.key, name, task);
  if (b?.kind === 'link') return Ursa.downloadLinkFile(b.id, b.index, name, task);
  return Ursa.download(fileId, name, task);
}
