import * as DocumentPicker from 'expo-document-picker';
import * as ImagePicker from 'expo-image-picker';
import { AppState } from 'react-native';
import { Ursa } from 'ursa-core';

import { askToNotify, workEnded, working } from './running';
import { enqueue } from './uploads';

/**
 * Android's photo picker, several at once; it also shows Google Photos. It takes at most 100
 * (`MediaStore.getPickImagesMaxLimit`), which an app cannot raise: `pickFiles` has no such limit.
 */
export async function pickAndUpload() {
  // Back from the picker, the photos are first copied into the cache, which takes a while for many
  // or large ones: that goes on off screen too.
  const back = AppState.addEventListener('change', (state) => {
    if (state === 'active') working('pick', 'Getting your photos ready', 0, 0, true);
  });
  try {
    const r = await ImagePicker.launchImageLibraryAsync({ mediaTypes: ['images', 'videos'], allowsMultipleSelection: true, quality: 1, exif: false });
    if (r.canceled) return;
    enqueue(
      r.assets.map((a) => ({
        uri: a.uri,
        // The picker hands over copies it made in the cache.
        temp: a.uri.startsWith('file:'),
        meta: { name: a.fileName ?? undefined, mime: a.mimeType ?? undefined, width: a.width || undefined, height: a.height || undefined },
      })),
    );
    askToNotify();
  } finally {
    back.remove();
    workEnded('pick');
  }
}

/** Any files, through the system's document picker; into the library folder `dir` when given. */
export async function pickFiles(dir?: string | null) {
  const r = await DocumentPicker.getDocumentAsync({ multiple: true, copyToCacheDirectory: false });
  if (r.canceled) return;
  Ursa.keepAccess(r.assets.map((a) => a.uri));
  enqueue(r.assets.map((a) => ({ uri: a.uri, meta: { name: a.name, mime: a.mimeType ?? undefined, dir: dir ?? undefined } })));
  askToNotify();
}
