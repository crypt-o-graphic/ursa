import { AssetField, type AssetMetadata, MediaType, getPermissionsAsync, Query, requestPermissionsAsync } from 'expo-media-library';
import type { UploadMeta } from 'ursa-core';

/** The phone's own photos and videos, as Android's media store lists them. */

const PAGE = 500;

/**
 * Asks for the camera roll, unless the app has it. With access to only some photos (Android 14+),
 * asking again reopens the system's dialog, which would come back each time the app returns to
 * the screen.
 */
export async function askForPhotos(videos: boolean): Promise<boolean> {
  const kinds: ('photo' | 'video')[] = videos ? ['photo', 'video'] : ['photo'];
  const perm = await getPermissionsAsync(false, kinds);
  return perm.granted || (await requestPermissionsAsync(false, kinds)).granted;
}

/** Goes through the camera roll, newest first, until `onPage` returns false. */
export async function eachAssetPage(videos: boolean, onPage: (page: AssetMetadata[]) => boolean) {
  const types = videos ? [MediaType.IMAGE, MediaType.VIDEO] : [MediaType.IMAGE];
  for (let offset = 0; ; offset += PAGE) {
    const page = await new Query()
      .within(AssetField.MEDIA_TYPE, types)
      .orderBy({ key: AssetField.CREATION_TIME, ascending: false })
      .limit(PAGE)
      .offset(offset)
      .exeForMetadata();
    if (!onPage(page) || page.length < PAGE) return;
  }
}

export function assetMeta(a: AssetMetadata): UploadMeta {
  return {
    name: a.filename ?? undefined,
    createdMs: a.creationTime ?? undefined,
    modifiedMs: a.modificationTime ?? undefined,
    width: a.width ?? undefined,
    height: a.height ?? undefined,
  };
}
