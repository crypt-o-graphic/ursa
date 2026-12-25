import * as Sharing from 'expo-sharing';
import { type LibraryItem, Ursa, withProgress } from 'ursa-core';

import { fetchUri } from './borrowed';
import { asWork } from './running';

/** Downloads a file into the cache (once per file) and returns its file:// URI. */
export function fetchFile(item: LibraryItem, onProgress?: (fraction: number) => void): Promise<string> {
  return withProgress(
    (task) => fetchUri(item.fileId, item.name, task),
    (done, total) => onProgress?.(total > 0 ? done / total : 0),
  );
}

export async function shareFile(item: LibraryItem, onProgress?: (fraction: number) => void) {
  const uri = await fetchFile(item, onProgress);
  await Sharing.shareAsync(uri, { mimeType: item.mime, dialogTitle: item.name });
}

export async function openFile(item: LibraryItem, onProgress?: (fraction: number) => void) {
  Ursa.open(await fetchFile(item, onProgress), item.mime);
}

/** Saves into the phone's gallery (photos, videos) or Downloads (everything else). */
export function saveFile(item: LibraryItem, onProgress?: (fraction: number) => void) {
  return asWork('Saving to this phone', (progress) =>
    saveOne(item, (f) => {
      progress(f, 1);
      onProgress?.(f);
    }),
  );
}

/** `saveFile` for one of a batch, which shows the progress of the whole. */
export async function saveOne(item: LibraryItem, onProgress?: (fraction: number) => void) {
  await Ursa.saveToDevice(await fetchFile(item, onProgress), item.name, item.mime);
}
