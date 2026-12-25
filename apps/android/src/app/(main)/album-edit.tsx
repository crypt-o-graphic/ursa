import { router, Stack, useLocalSearchParams } from 'expo-router';
import { useState } from 'react';
import { errorText } from 'ursa-core';

import { createAlbum, renameAlbum } from '@/core/albums';
import { takeAlbumFiles } from '@/core/shares';
import { plural } from '@/format';
import { Button, Field, Notice, Page } from '@/ui/kit';

/** Names an album: a new one (of the files `setAlbumFiles` left, if any), or `id`'s new name. */
export default function AlbumEdit() {
  const { id, name: old } = useLocalSearchParams<{ id?: string; name?: string }>();
  const [files] = useState(() => (id ? [] : takeAlbumFiles()));
  const [name, setName] = useState(old ?? '');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      if (id) {
        await renameAlbum(id, name.trim());
        router.back();
      } else {
        const made = await createAlbum(name.trim(), files);
        router.replace({ pathname: '/album', params: { id: made } });
      }
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  };

  return (
    <Page>
      <Stack.Screen options={{ title: id ? 'Rename album' : 'New album' }} />
      <Field label="Name" value={name} onChangeText={setName} autoFocus onSubmitEditing={() => name.trim() && !busy && save()} supporting={files.length ? `With ${plural(files.length, 'item')}` : undefined} />
      {error ? <Notice tone="error" text={error} /> : null}
      <Button label={id ? 'Rename' : 'Create'} busy={busy} disabled={!name.trim()} onPress={save} style={{ marginTop: 8, alignSelf: 'flex-end' }} />
    </Page>
  );
}
