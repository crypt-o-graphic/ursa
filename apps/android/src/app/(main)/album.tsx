import { router, Stack, useLocalSearchParams } from 'expo-router';
import { useCallback, useEffect, useMemo, useState } from 'react';
import { Alert, useWindowDimensions, View } from 'react-native';
import { errorText } from 'ursa-core';

import { type AlbumContents, albumItem, deleteAlbum, importAlbum, importedText, leaveAlbum, openAlbum, refreshAlbums, removeFromAlbum, setAlbumCover, useAlbums, viewing } from '@/core/albums';
import { openFile } from '@/core/files';
import { saveMany } from '@/core/library';
import { setPrefs, useSession } from '@/core/session';
import { setShareTarget } from '@/core/shares';
import { isMedia, plural } from '@/format';
import { useTheme } from '@/theme';
import { Grid, type Selection } from '@/ui/gallery/grid';
import { Button, Empty, IconButton, Notice, Progress, Sheet, type SheetAction } from '@/ui/kit';
import { BulkStrip } from '@/ui/upload-status';

const NONE: Selection = new Set();

/** Inside an album: everyone's files, newest first. */
export default function AlbumScreen() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { c } = useTheme();
  const { width } = useWindowDimensions();
  const zoom = useSession((s) => s.prefs.gridZoom);
  const version = useAlbums((s) => s.version);
  const [contents, setContents] = useState<AlbumContents | null>(null);
  const [picked, setPicked] = useState<Selection>(NONE);
  const [menu, setMenu] = useState(false);
  const [pulling, setPulling] = useState(false);
  const [busy, setBusy] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** What the last copy into the library did. */
  const [copied, setCopied] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    openAlbum(id).then(
      (a) => {
        if (!live) return;
        setContents(a);
        setError(null);
      },
      (e) => live && setError(errorText(e)),
    );
    return () => {
      live = false;
    };
  }, [id, version]);

  const album = contents?.album;
  const files = useMemo(() => contents?.files ?? [], [contents]);
  const items = useMemo(() => files.map((f) => albumItem(id, f)).sort((a, b) => b.createdMs - a.createdMs), [files, id]);
  const chosen = files.filter((f) => picked.has(albumItem(id, f).fileId));
  const targets = chosen.length ? chosen : files;
  const theirs = targets.filter((f) => f.file_id === null);
  /** The others' files the library is not known to have. */
  const fresh = files.filter((f) => !f.have);
  const own = chosen.flatMap((f) => f.file_id ?? []);

  const attempt = useCallback(async (run: () => Promise<unknown>) => {
    try {
      setError(null);
      await run();
      setPicked(NONE);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(null);
    }
  }, []);

  const copy = (which: typeof files) =>
    attempt(async () => {
      setBusy(0);
      setCopied(null);
      setCopied(importedText(await importAlbum(id, which.map((f) => f.key), setBusy)));
    });

  const confirm = (title: string, body: string, action: string, run: () => Promise<void>) =>
    Alert.alert(title, body, [
      { text: 'Cancel', style: 'cancel' },
      {
        text: action,
        style: 'destructive',
        onPress: () =>
          attempt(async () => {
            await run();
            router.back();
          }),
      },
    ]);

  const actions: SheetAction[] = [];
  if (album) {
    const mine = album.owner === '';
    const what = chosen.length ? plural(chosen.length, 'item') : 'all';
    if (targets.length) {
      actions.push({ icon: 'download', label: `Save ${what} to this phone`, onPress: () => attempt(() => saveMany(targets.map((f) => albumItem(id, f)))) });
    }
    if (chosen.length && theirs.length && busy === null) {
      actions.push({ icon: 'library-add', label: `Add ${plural(theirs.length, 'item')} to my library`, onPress: () => copy(theirs) });
    }
    if (mine && own.length === 1 && chosen.length === 1) {
      actions.push({ icon: 'wallpaper', label: 'Use as cover', onPress: () => attempt(() => setAlbumCover(id, own[0])) });
    }
    if (own.length) {
      actions.push({ icon: 'remove-circle-outline', label: `Remove ${plural(own.length, 'item')} from album`, onPress: () => attempt(() => removeFromAlbum(id, own)) });
    }
    if (!chosen.length && mine) {
      actions.push({ icon: 'group', label: 'People and invite links', onPress: () => router.push({ pathname: '/album-people', params: { id } }) });
      if (files.some((f) => f.file_id !== null)) {
        actions.push({
          icon: 'link',
          label: 'Share link',
          onPress: () => {
            setShareTarget({ fileIds: [], folderIds: [], albumIds: [id], label: album.name });
            router.push('/share');
          },
        });
      }
      actions.push({ icon: 'drive-file-rename-outline', label: 'Rename', onPress: () => router.push({ pathname: '/album-edit', params: { id, name: album.name } }) });
      actions.push({
        icon: 'delete-outline',
        label: 'Delete album',
        danger: true,
        onPress: () =>
          confirm(`Delete ${album.name}?`, album.shared ? 'It goes for everyone in it. Your files stay in your library.' : 'Its files stay in your library.', 'Delete', () => deleteAlbum(id)),
      });
    }
    if (!chosen.length && !mine) {
      actions.push({
        icon: 'logout',
        label: 'Leave album',
        danger: true,
        onPress: () => confirm(`Leave ${album.name}?`, 'What you added goes from the album and stays in your library.', 'Leave', () => leaveAlbum(id)),
      });
    }
  }

  return (
    <View style={{ flex: 1, backgroundColor: c.surface }}>
      <Stack.Screen
        options={{
          title: chosen.length ? `${chosen.length} selected` : (album?.name ?? 'Album'),
          headerRight: () => <IconButton icon="more-vert" label="More" disabled={!actions.length} onPress={() => setMenu(true)} />,
        }}
      />
      <BulkStrip />
      {busy !== null ? (
        <View style={{ paddingHorizontal: 16, paddingVertical: 8 }}>
          <Progress progress={busy > 0 ? busy : null} />
        </View>
      ) : null}
      {error || contents?.missing.length ? (
        <View style={{ paddingHorizontal: 16 }}>
          {error ? <Notice tone="error" text={error} /> : null}
          {contents?.missing.length ? <Notice text={`Couldn’t reach ${contents.missing.join(', ')}: what they added isn’t shown.`} /> : null}
        </View>
      ) : null}
      {!chosen.length && busy === null && (fresh.length || copied) ? (
        <View style={{ paddingHorizontal: 16, paddingBottom: 8, gap: 8 }}>
          {copied ? <Notice text={copied} /> : null}
          {fresh.length ? <Button label={`Add all to library (${fresh.length})`} icon="library-add" kind="tonal" onPress={() => copy(fresh)} /> : null}
        </View>
      ) : null}
      <Grid
        items={items}
        width={width}
        zoom={zoom}
        onZoom={(z) => setPrefs({ gridZoom: z })}
        selected={picked}
        onSelect={setPicked}
        onOpen={(item) => {
          if (!isMedia(item.mime)) {
            attempt(() => openFile(item));
            return;
          }
          viewing.set({ items: items.filter((i) => isMedia(i.mime)) });
          router.push({ pathname: '/viewer', params: { id: item.fileId, from: 'borrowed' } });
        }}
        refreshing={pulling}
        onRefresh={() => {
          setPulling(true);
          attempt(refreshAlbums).finally(() => setPulling(false));
        }}
        empty={
          contents ? (
            <Empty
              icon="photo-album"
              title="Nothing in it yet"
              body={album?.role === 'viewer' ? `Files ${album.owner} adds show here.` : 'Hold photos in Photos, then choose Add to album.'}
            />
          ) : null
        }
      />
      <Sheet visible={menu} title={album?.name} actions={actions} onClose={() => setMenu(false)} />
    </View>
  );
}
