import * as Clipboard from 'expo-clipboard';
import { router, Stack, useFocusEffect } from 'expo-router';
import { Fragment, useCallback, useState } from 'react';
import { Alert, RefreshControl, ScrollView, Share, View } from 'react-native';
import { useSafeAreaInsets } from 'react-native-safe-area-context';
import { errorText, type ShareLinkInfo } from 'ursa-core';

import { listShares, stopShare } from '@/core/shares';
import { bytes, plural, timeUntil } from '@/format';
import { useTheme } from '@/theme';
import { Divider, Empty, Group, IconButton, ListRow, Loading, Notice, Sheet } from '@/ui/kit';

/** The account's share links, from every device: what each holds, when it ends, and stopping it. */
export default function Shares() {
  const { c } = useTheme();
  const insets = useSafeAreaInsets();
  const [links, setLinks] = useState<ShareLinkInfo[] | null>(null);
  const [pulling, setPulling] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [menu, setMenu] = useState<ShareLinkInfo | null>(null);

  const load = useCallback(async () => {
    try {
      setLinks(await listShares());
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

  const refresh = async () => {
    setPulling(true);
    await load();
    setPulling(false);
  };

  const stop = (link: ShareLinkInfo) =>
    Alert.alert('Stop sharing?', 'The link stops working. People who already downloaded the files keep them.', [
      { text: 'Cancel', style: 'cancel' },
      {
        text: 'Stop sharing',
        style: 'destructive',
        onPress: async () => {
          setNotice(null);
          setError(null);
          try {
            const r = await stopShare(link.id);
            setNotice(
              r.gateway
                ? `${link.name} stopped working.`
                : `${link.name} is stopped. The gateway did not answer, so it may still open for a little while: your nodes refuse it within a minute.`,
            );
          } catch (e) {
            setError(errorText(e));
          } finally {
            await load();
          }
        },
      },
    ]);

  return (
    <View style={{ flex: 1, backgroundColor: c.surface }}>
      <Stack.Screen options={{ headerRight: () => <IconButton icon="add-link" label="Open a share link" onPress={() => router.push('/open-link')} /> }} />
      <ScrollView
        contentContainerStyle={{ paddingBottom: insets.bottom + 24 }}
        refreshControl={<RefreshControl refreshing={pulling} onRefresh={refresh} colors={[c.primary]} progressBackgroundColor={c.surfaceContainerHigh} />}
      >
        {error || notice ? (
          <View style={{ paddingHorizontal: 16 }}>
            {error ? <Notice tone="error" text={error} /> : null}
            {notice ? <Notice text={notice} /> : null}
          </View>
        ) : null}
        {!links && !error ? (
          <View style={{ alignItems: 'center', padding: 32 }}>
            <Loading />
          </View>
        ) : null}
        {links && links.length === 0 ? (
          <Empty
            icon="link"
            title="No shared links"
            body="Share photos or files with someone who has no Ursa account: hold them, then choose Share link."
          />
        ) : null}
        {links && links.length > 0 ? (
          <Group style={{ marginTop: 8 }}>
            {links.map((l, i) => (
              <Fragment key={l.id}>
                {i > 0 ? <Divider inset={56} /> : null}
                <ListRow icon={l.expired ? 'link-off' : l.passphrase ? 'lock' : 'link'} title={l.name} subtitle={describe(l)} onPress={() => setMenu(l)} />
              </Fragment>
            ))}
          </Group>
        ) : null}
      </ScrollView>
      <Sheet
        visible={menu !== null}
        title={menu?.name}
        onClose={() => setMenu(null)}
        actions={
          !menu
            ? []
            : [
                ...(menu.expired
                  ? []
                  : [
                      { icon: 'content-copy', label: 'Copy link', onPress: () => Clipboard.setStringAsync(menu.url) },
                      { icon: 'share', label: 'Share link', onPress: () => Share.share({ message: menu.url }) },
                    ]),
                { icon: 'link-off', label: menu.expired ? 'Remove' : 'Stop sharing', danger: true, onPress: () => stop(menu) },
              ]
        }
      />
    </View>
  );
}

/** "3 files · 12 MB · Expires in 6 days · Up to 5 opens · Passphrase · Made on Pixel 9". */
function describe(l: ShareLinkInfo): string {
  return [
    `${plural(l.files, 'file')} · ${bytes(l.bytes)}`,
    l.expired ? 'Expired' : `Expires ${timeUntil(l.expiresMs)}`,
    l.uses != null ? `Up to ${plural(l.uses, 'open')}` : null,
    l.passphrase ? 'Passphrase' : null,
    l.direct ? 'Direct downloads' : null,
    `Made on ${l.madeOn}`,
  ]
    .filter(Boolean)
    .join(' · ');
}
