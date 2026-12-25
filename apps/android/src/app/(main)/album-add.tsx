import { router } from 'expo-router';
import { Fragment, useEffect, useState } from 'react';
import { View } from 'react-native';
import { errorText } from 'ursa-core';

import { addToAlbum, refreshAlbums, useAlbums } from '@/core/albums';
import { setAlbumFiles, takeAlbumFiles } from '@/core/shares';
import { plural } from '@/format';
import { Divider, Group, ListRow, Notice, Page, Progress } from '@/ui/kit';

/** Chooses the album the files left by `setAlbumFiles` go in. */
export default function AlbumAdd() {
  const [files] = useState(takeAlbumFiles);
  const all = useAlbums((s) => s.albums);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    refreshAlbums().catch(() => {});
  }, []);
  const albums = all.filter((a) => a.role !== 'viewer');

  const add = async (id: string) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await addToAlbum(id, files);
      router.back();
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  };

  return (
    <Page padded={false}>
      <View style={{ paddingHorizontal: 16 }}>
        {busy ? <Progress progress={null} /> : null}
        {error ? <Notice tone="error" text={error} /> : null}
      </View>
      <Group style={{ marginTop: 8 }}>
        <ListRow
          icon="add"
          title="New album"
          subtitle={`With ${plural(files.length, 'item')}`}
          onPress={() => {
            setAlbumFiles(files);
            router.replace('/album-edit');
          }}
        />
        {albums.map((a) => (
          <Fragment key={a.id}>
            <Divider inset={56} />
            <ListRow icon={a.shared ? 'group' : 'photo-album'} title={a.name} subtitle={a.owner ? `From ${a.owner}` : plural(a.count, 'item')} onPress={() => add(a.id)} />
          </Fragment>
        ))}
      </Group>
    </Page>
  );
}
