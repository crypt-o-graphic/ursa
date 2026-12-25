import { router } from 'expo-router';
import { useEffect, useRef, useState } from 'react';
import { useWindowDimensions, View } from 'react-native';
import { errorText, type LibraryItem, Ursa } from 'ursa-core';

import { askForAlbum, importedText, importLink, type InvitePeek, isInvite, linkItem, openLink, type OpenedLink, peekInvite, viewing } from '@/core/albums';
import { openFile } from '@/core/files';
import { saveMany } from '@/core/library';
import { setPrefs, useSession } from '@/core/session';
import { bytes, isMedia, plural } from '@/format';
import { useTheme } from '@/theme';
import { CodeField } from '@/ui/code-field';
import { Grid, type Selection } from '@/ui/gallery/grid';
import { Button, Field, Notice, Page, Progress, Txt } from '@/ui/kit';
import { BulkStrip } from '@/ui/upload-status';

const NONE: Selection = new Set();

/**
 * Opens a link someone sent. A share link: look, then save the files or copy them into the
 * library. An album invite: see what it is to, then ask to join.
 */
export default function OpenLink() {
  const { c } = useTheme();
  const { width } = useWindowDimensions();
  const zoom = useSession((s) => s.prefs.gridZoom);
  const [url, setUrl] = useState('');
  const [passphrase, setPassphrase] = useState('');
  const [asks, setAsks] = useState(false);
  const [link, setLink] = useState<OpenedLink | null>(null);
  const [invite, setInvite] = useState<InvitePeek | null>(null);
  const [picked, setPicked] = useState<Selection>(NONE);
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<string | null>(null);

  // Forgotten by the core when this screen goes.
  const open = useRef<string | null>(null);
  useEffect(
    () => () => {
      if (open.current) Ursa.closeLink(open.current).catch(() => {});
    },
    [],
  );

  const run = async (action: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    setDone(null);
    try {
      await action();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
      setProgress(null);
    }
  };

  if (invite) {
    const { status, owner } = invite;
    return (
      <Page>
        <Txt role="headlineSmall">{invite.name}</Txt>
        <Txt style={{ marginVertical: 8 }}>
          {owner} invites you to this album. You can look{invite.role === 'contributor' ? ', and add your own files' : ' and save files'}.
        </Txt>
        <Txt color={c.onSurfaceVariant} style={{ marginBottom: 8 }}>
          {status === 'open'
            ? `Joining tells ${owner} your name, account and nodes, and later the others in the album too. You don’t become friends, and get no space on each other’s nodes.`
            : status === 'asked'
              ? `You asked to join. The album shows up under Albums once ${owner}’s Ursa has let you in.`
              : status === 'expired'
                ? `This invite has expired. Ask ${owner} for a new one.`
                : status === 'yours'
                  ? 'This is your own album.'
                  : 'You are already in it.'}
        </Txt>
        {error ? <Notice tone="error" text={error} /> : null}
        {status === 'open' ? (
          <Button label="Ask to join" busy={busy} style={{ alignSelf: 'flex-end' }} onPress={() => run(async () => setInvite(await askForAlbum(url)))} />
        ) : (
          <Button label="Done" style={{ alignSelf: 'flex-end' }} onPress={() => router.back()} />
        )}
      </Page>
    );
  }

  if (!link) {
    return (
      <Page>
        <CodeField label="Link" value={url} onChange={setUrl} supporting="A share link, or an invite to an album" />
        {asks ? (
          <Field
            label="Passphrase"
            value={passphrase}
            onChangeText={setPassphrase}
            autoCapitalize="none"
            autoCorrect={false}
            autoComplete="off"
            importantForAutofill="no"
            supporting="This link asks for one. Whoever sent it has it."
          />
        ) : null}
        {error ? <Notice tone="error" text={error} /> : null}
        <Txt color={c.onSurfaceVariant} style={{ marginVertical: 8 }}>
          Opening a share link counts as one open. Files come straight from the sender’s nodes when the link allows it, and through its gateway otherwise.
        </Txt>
        <Button
          label="Open"
          busy={busy}
          disabled={!url.trim() || (asks && !passphrase)}
          style={{ alignSelf: 'flex-end' }}
          onPress={() =>
            run(async () => {
              if (isInvite(url)) {
                setInvite(await peekInvite(url));
                return;
              }
              const l = await openLink(url.trim(), passphrase || null);
              if (!l) {
                setAsks(true);
                return;
              }
              open.current = l.link_id;
              setLink(l);
            })
          }
        />
      </Page>
    );
  }

  const all = link.files.map((f) => ({ index: f.index, item: linkItem(link, f) }));
  const items: LibraryItem[] = all.map((f) => f.item).sort((a, b) => b.createdMs - a.createdMs);
  const targets = picked.size ? all.filter((f) => picked.has(f.item.fileId)) : all;
  const what = picked.size ? plural(picked.size, 'item') : 'all';

  return (
    <View style={{ flex: 1, backgroundColor: c.surface }}>
      <View style={{ paddingHorizontal: 16, gap: 8, paddingBottom: 8 }}>
        <Txt role="titleLarge">{link.name}</Txt>
        <Txt color={c.onSurfaceVariant}>
          {plural(link.files.length, 'file')} · {bytes(link.bytes)}
        </Txt>
        <View style={{ flexDirection: 'row', flexWrap: 'wrap', gap: 8 }}>
          <Button
            label={`Add ${what} to library`}
            icon="library-add"
            busy={busy}
            onPress={() =>
              run(async () => {
                setProgress(0);
                setDone(importedText(await importLink(link, targets.map((t) => t.index), setProgress)));
              })
            }
          />
          <Button
            label={`Save ${what} to phone`}
            icon="download"
            kind="tonal"
            disabled={busy}
            onPress={() =>
              run(async () => {
                const n = await saveMany(targets.map((t) => t.item));
                if (n) setDone(`Saved ${plural(n, 'file')} to this phone.`);
              })
            }
          />
        </View>
        {progress !== null ? <Progress progress={progress > 0 ? progress : null} /> : null}
        {error ? <Notice tone="error" text={error} /> : null}
        {done ? <Notice text={done} /> : null}
      </View>
      <BulkStrip />
      <Grid
        items={items}
        width={width}
        zoom={zoom}
        onZoom={(z) => setPrefs({ gridZoom: z })}
        selected={picked}
        onSelect={setPicked}
        onOpen={(item) => {
          if (!isMedia(item.mime)) {
            run(() => openFile(item));
            return;
          }
          viewing.set({ items: items.filter((i) => isMedia(i.mime)) });
          router.push({ pathname: '/viewer', params: { id: item.fileId, from: 'borrowed' } });
        }}
        refreshing={false}
        onRefresh={() => {}}
      />
    </View>
  );
}
