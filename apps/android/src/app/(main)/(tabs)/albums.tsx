import { Image } from 'expo-image';
import { router, useFocusEffect } from 'expo-router';
import { useCallback, useState } from 'react';
import { Pressable, RefreshControl, ScrollView, StyleSheet, useWindowDimensions, View } from 'react-native';
import { errorText } from 'ursa-core';

import { type Album, type AlbumAsk, type AlbumInvite, type AlbumRequest, answerRequest, cancelAsk, joinAlbum, leaveAlbum, refreshAlbums, useAlbums } from '@/core/albums';
import { useThumb } from '@/core/thumbs';
import { plural, shortId } from '@/format';
import { useTheme } from '@/theme';
import { Button, Empty, Fab, Icon, IconButton, Notice, SectionHeader, TopBar, Txt, withAlpha } from '@/ui/kit';

/** This account's albums, and those friends share with it. */
export default function Albums() {
  const { c } = useTheme();
  const { width } = useWindowDimensions();
  const list = useAlbums((s) => s.albums);
  const invites = useAlbums((s) => s.invites);
  const requests = useAlbums((s) => s.requests);
  const asked = useAlbums((s) => s.asked);
  const loaded = useAlbums((s) => s.loaded);
  const notice = useAlbums((s) => s.notice);
  const [pulling, setPulling] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      await refreshAlbums();
      setError(null);
    } catch (e) {
      setError(errorText(e));
    }
  }, []);
  useFocusEffect(
    useCallback(() => {
      load();
    }, [load]),
  );

  const columns = Math.max(2, Math.floor(width / 200));
  const size = (width - 16 * (columns + 1)) / columns;
  const grid = (albums: Album[]) => (
    <View style={{ flexDirection: 'row', flexWrap: 'wrap', gap: 16, paddingHorizontal: 16 }}>
      {albums.map((a) => (
        <Card key={a.id} album={a} size={size} />
      ))}
    </View>
  );
  const mine = list.filter((a) => a.owner === '');
  const theirs = list.filter((a) => a.owner !== '');

  return (
    <View style={{ flex: 1, backgroundColor: c.surface }}>
      <TopBar title="Albums" actions={<IconButton icon="add-link" label="Open a link someone sent" onPress={() => router.push('/open-link')} />} />
      <ScrollView
        contentContainerStyle={{ paddingBottom: 96 }}
        refreshControl={
          <RefreshControl
            refreshing={pulling}
            onRefresh={async () => {
              setPulling(true);
              await load();
              setPulling(false);
            }}
            colors={[c.primary]}
            progressBackgroundColor={c.surfaceContainerHigh}
          />
        }
      >
        <View style={{ paddingHorizontal: 16 }}>
          {error ? <Notice tone="error" text={error} /> : null}
          {notice ? <Notice text={notice} /> : null}
          {requests.map((r) => (
            <Request key={`${r.album}|${r.account}`} request={r} />
          ))}
          {invites.map((i) => (
            <Invite key={i.id} invite={i} />
          ))}
          {asked.map((a) => (
            <Ask key={a.id} ask={a} />
          ))}
        </View>
        {mine.length ? (
          <>
            <SectionHeader>My albums</SectionHeader>
            {grid(mine)}
          </>
        ) : null}
        {theirs.length ? (
          <>
            <SectionHeader>Shared with me</SectionHeader>
            {grid(theirs)}
          </>
        ) : null}
        {loaded && list.length === 0 && invites.length === 0 && requests.length === 0 && asked.length === 0 ? (
          <Empty
            icon="photo-album"
            title="No albums yet"
            body="An album gathers files without moving them, and can be shared with friends, or anyone you send an invite link: they see it in their Ursa, and can add to it if you let them."
          />
        ) : null}
      </ScrollView>
      <Fab icon="add" label="New album" onPress={() => router.push('/album-edit')} />
    </View>
  );
}

function Card({ album, size }: { album: Album; size: number }) {
  const { c } = useTheme();
  const cover = useThumb(`album|${album.id}|${album.cover ?? ''}`, album.cover !== null);
  const facts = [plural(album.count, 'item'), album.owner ? `from ${album.owner}` : album.shared ? `shared with ${album.members.length}` : null];
  return (
    <Pressable
      onPress={() => router.push({ pathname: '/album', params: { id: album.id } })}
      android_ripple={{ color: withAlpha(c.onSurface, 0.12) }}
      accessibilityRole="button"
      style={{ width: size }}
    >
      <View style={{ width: size, height: size, borderRadius: 16, overflow: 'hidden', backgroundColor: c.surfaceContainerHigh, alignItems: 'center', justifyContent: 'center' }}>
        {cover ? <Image source={{ uri: cover }} style={StyleSheet.absoluteFill} contentFit="cover" /> : <Icon name="photo-album" size={40} />}
      </View>
      <Txt role="titleSmall" numberOfLines={1} style={{ marginTop: 8 }}>
        {album.name}
      </Txt>
      <Txt role="bodySmall" color={c.onSurfaceVariant} numberOfLines={1}>
        {facts.filter(Boolean).join(' · ')}
      </Txt>
    </Pressable>
  );
}

/** Someone with an invite link who wants in to one of this account's albums. */
function Request({ request: r }: { request: AlbumRequest }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const answer = async (accept: boolean) => {
    setBusy(true);
    try {
      await answerRequest(r, accept);
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  };
  return (
    <Notice
      tone={error ? 'error' : 'info'}
      text={
        error ??
        `${r.name} asks to join “${r.album_name}” with your invite link. They could look${r.role === 'contributor' ? ', and add their own files' : ' and save files'}. They chose that name themselves; their account is ${shortId(r.account)}.`
      }
      action={
        <View style={{ flexDirection: 'row', gap: 8 }}>
          <Button label="Let in" busy={busy} onPress={() => answer(true)} />
          <Button label="Decline" kind="text" disabled={busy} onPress={() => answer(false)} />
        </View>
      }
    />
  );
}

/** An album this account asked to be let in to. */
function Ask({ ask }: { ask: AlbumAsk }) {
  const [error, setError] = useState<string | null>(null);
  return (
    <Notice
      tone={error ? 'error' : 'info'}
      text={error ?? `Waiting to join “${ask.name}”. ${ask.owner}’s Ursa has to be open to let you in. It shows up here by itself.`}
      action={<Button label="Stop waiting" kind="text" onPress={() => cancelAsk(ask.id).catch((e) => setError(errorText(e)))} />}
    />
  );
}

/** An album someone wants to share with this account. */
function Invite({ invite }: { invite: AlbumInvite }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const answer = async (run: (id: string) => Promise<void>) => {
    setBusy(true);
    try {
      await run(invite.id);
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  };
  return (
    <Notice
      tone={error ? 'error' : 'info'}
      text={error ?? `${invite.owner} shared “${invite.name}” with you. You can look${invite.role === 'contributor' ? ', and add your own files' : ' and save files'}.`}
      action={
        <View style={{ flexDirection: 'row', gap: 8 }}>
          <Button label="Join" busy={busy} onPress={() => answer(joinAlbum)} />
          <Button label="Not now" kind="text" disabled={busy} onPress={() => answer(leaveAlbum)} />
        </View>
      }
    />
  );
}
