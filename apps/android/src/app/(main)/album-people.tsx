import * as Clipboard from 'expo-clipboard';
import { router, useFocusEffect, useLocalSearchParams } from 'expo-router';
import { useCallback, useState } from 'react';
import { Share, View } from 'react-native';
import { errorText } from 'ursa-core';

import { type AlbumLink, albumLinks, type AlbumRole, albums, setAlbumMembers, stopAlbumLink } from '@/core/albums';
import { useSession } from '@/core/session';
import { shortId } from '@/format';
import { useTheme } from '@/theme';
import { Button, Chip, Notice, Page, SectionHeader, Txt } from '@/ui/kit';

const CHOICES: { label: string; role: AlbumRole | null }[] = [
  { label: 'Not in it', role: null },
  { label: 'Can look', role: 'viewer' },
  { label: 'Can add', role: 'contributor' },
];

/** Who is in an album, friend or not, and whether they may look or add; and its invite links. */
export default function AlbumPeople() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { c } = useTheme();
  const friends = useSession((s) => s.status?.friends) ?? [];
  // Who was in it when this opened: someone let in since must not be taken out by Save.
  const [seen] = useState(() => albums.get().albums.find((a) => a.id === id)?.members ?? []);
  const [roles, setRoles] = useState<Record<string, AlbumRole | null>>(() => Object.fromEntries(seen.map((m) => [m.account, m.role])));
  const [links, setLinks] = useState<AlbumLink[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const people = [
    ...friends.map((f) => ({ account: f.accountId, name: f.name || shortId(f.accountId) })),
    ...seen
      .filter((m) => !friends.some((f) => f.accountId === m.account))
      .map((m) => ({ account: m.account, name: `${m.name || shortId(m.account)} (by invite)` })),
  ];

  const load = useCallback(
    () =>
      albumLinks(id).then(setLinks, (e) => {
        setError(errorText(e));
      }),
    [id],
  );
  useFocusEffect(
    useCallback(() => {
      load();
    }, [load]),
  );

  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      await setAlbumMembers(
        id,
        Object.entries(roles).flatMap(([account, role]) => (role ? [{ account, role }] : [])),
        seen.map((m) => m.account),
      );
      router.back();
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  };

  const stop = async (link: AlbumLink) => {
    try {
      await stopAlbumLink(link.id);
    } catch (e) {
      setError(errorText(e));
    }
    await load();
  };

  return (
    <Page>
      {people.length === 0 ? (
        <Txt color={c.onSurfaceVariant} style={{ marginVertical: 8 }}>
          Nobody yet. Add a friend, or make an invite link for someone who isn’t one.
        </Txt>
      ) : null}
      {people.map((p) => (
        <View key={p.account} style={{ paddingVertical: 12, gap: 8 }}>
          <Txt role="titleMedium">{p.name}</Txt>
          <View style={{ flexDirection: 'row', gap: 8 }}>
            {CHOICES.map((o) => (
              <Chip key={o.label} label={o.label} selected={(roles[p.account] ?? null) === o.role} onPress={() => setRoles((r) => ({ ...r, [p.account]: o.role }))} />
            ))}
          </View>
        </View>
      ))}
      <Txt color={c.onSurfaceVariant} style={{ marginVertical: 8 }}>
        They see the original files, location included, and each other’s names and nodes. Taking someone out stops them seeing the album; what they saved stays theirs.
      </Txt>
      {error ? <Notice tone="error" text={error} /> : null}
      {people.length ? <Button label="Save" busy={busy} onPress={save} style={{ alignSelf: 'flex-end', marginTop: 8 }} /> : null}

      <SectionHeader>Invite links</SectionHeader>
      {links.map((l) => (
        <View key={l.id} style={{ paddingVertical: 8, gap: 4 }}>
          <Txt color={l.open ? c.onSurface : c.onSurfaceVariant}>{details(l)}</Txt>
          <View style={{ flexDirection: 'row', gap: 8 }}>
            {l.open ? <Button label="Share" kind="tonal" icon="share" onPress={() => Share.share({ message: l.link })} /> : null}
            {l.open ? <Button label="Copy" kind="text" onPress={() => Clipboard.setStringAsync(l.link)} /> : null}
            <Button label={l.open ? 'Stop' : 'Remove'} kind="text" onPress={() => stop(l)} />
          </View>
        </View>
      ))}
      <Button
        label="New invite link"
        kind="tonal"
        icon="add-link"
        style={{ alignSelf: 'flex-start', marginTop: 8 }}
        onPress={() => router.push({ pathname: '/album-invite', params: { id } })}
      />
    </Page>
  );
}

function details(l: AlbumLink): string {
  const joined = l.uses === null ? `${l.joined} joined` : `${l.joined} of ${l.uses} joined`;
  const until = l.open ? `until ${new Date(l.expires_ms).toLocaleString()}` : 'closed';
  return [l.role === 'contributor' ? 'Can add' : 'Can look', joined, l.approve ? null : 'no approval', until].filter(Boolean).join(' · ');
}
