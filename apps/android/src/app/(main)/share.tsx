import * as Clipboard from 'expo-clipboard';
import { router, useFocusEffect } from 'expo-router';
import { useCallback, useState } from 'react';
import { ActivityIndicator, Share, View } from 'react-native';
import { errorText, type ShareLinkInfo } from 'ursa-core';

import { DEFAULT_EXPIRY_MS, EXPIRIES, MAX_USES, makeShare, shareGateway, shareTarget } from '@/core/shares';
import { bytes, dateTime, plural } from '@/format';
import { useTheme } from '@/theme';
import { Button, Chip, Divider, Empty, Field, Group, ListRow, Notice, Page, SectionHeader, Switch, Txt } from '@/ui/kit';

/** Makes a share link for what was picked (`setShareTarget`): files anyone can open in a browser. */
export default function ShareLink() {
  const { c } = useTheme();
  const [target] = useState(shareTarget);
  /** undefined: still asking; null: no gateway set up. */
  const [gateway, setGateway] = useState<string | null | undefined>(undefined);
  const [name, setName] = useState('');
  const [expiry, setExpiry] = useState<number>(DEFAULT_EXPIRY_MS);
  const [limit, setLimit] = useState(false);
  const [uses, setUses] = useState('1');
  const [passphrase, setPassphrase] = useState('');
  const [direct, setDirect] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [made, setMade] = useState<ShareLinkInfo | null>(null);
  const [copied, setCopied] = useState(false);

  // Asked again on coming back from the gateway page.
  useFocusEffect(
    useCallback(() => {
      let live = true;
      shareGateway().then(
        (g) => live && setGateway(g),
        (e) => {
          if (!live) return;
          // Unknown, not missing: let Create try, and say what went wrong.
          setGateway('');
          setError(errorText(e));
        },
      );
      return () => {
        live = false;
      };
    }, []),
  );

  if (!target) {
    return <Empty icon="link" title="Nothing to share" body="Hold a photo or a file, then choose Share link." />;
  }

  if (made) {
    return (
      <Page>
        <View style={{ marginTop: 8, padding: 20, borderRadius: 24, backgroundColor: c.surfaceContainer, gap: 16 }}>
          <Txt role="titleMedium">{made.name}</Txt>
          <Txt role="bodySmall" color={c.onSurfaceVariant}>
            {plural(made.files, 'file')} · {bytes(made.bytes)} · until {dateTime(made.expiresMs)}
            {made.uses != null ? ` · up to ${plural(made.uses, 'open')}` : ''}
          </Txt>
          <Txt role="bodyMedium" selectable style={{ fontFamily: 'monospace' }}>
            {made.url}
          </Txt>
          <View style={{ flexDirection: 'row', gap: 12 }}>
            <Button
              label={copied ? 'Copied' : 'Copy'}
              kind="tonal"
              icon={copied ? 'check' : 'content-copy'}
              onPress={async () => {
                await Clipboard.setStringAsync(made.url);
                setCopied(true);
              }}
            />
            <Button label="Share" kind="tonal" icon="share" onPress={() => Share.share({ message: made.url })} />
          </View>
        </View>
        {made.passphrase ? (
          <Notice
            text={passphrase ? `It asks for the passphrase “${passphrase}”. Send that separately from the link.` : 'It asks for a passphrase. Send that separately from the link.'}
            action={
              passphrase ? (
                <Button label="Copy passphrase" kind="text" icon="content-copy" onPress={() => Clipboard.setStringAsync(passphrase)} style={{ alignSelf: 'flex-start' }} />
              ) : undefined
            }
          />
        ) : null}
        <Txt color={c.onSurfaceVariant} style={{ marginVertical: 8 }}>
          Anyone with the link can open these files until it expires. You can stop it any time in Shared links.
        </Txt>
        <View style={{ flexDirection: 'row', justifyContent: 'flex-end', gap: 8, marginTop: 8 }}>
          <Button label="Shared links" kind="text" onPress={() => router.replace('/shares')} />
          <Button label="Done" onPress={() => router.back()} />
        </View>
      </Page>
    );
  }

  // While the link is made: what is happening, so the screen never just sits there.
  if (busy) {
    return (
      <Page>
        <View style={{ alignItems: 'center', gap: 16, paddingVertical: 64, paddingHorizontal: 24 }}>
          <ActivityIndicator size="large" color={c.primary} />
          <Txt role="titleMedium">Creating the link…</Txt>
          <Txt color={c.onSurfaceVariant} style={{ textAlign: 'center' }}>
            Encrypting the file list, telling your home nodes, and registering it with the gateway. This takes a few seconds.
          </Txt>
        </View>
      </Page>
    );
  }

  const n = Number(uses);
  const usesOk = !limit || (Number.isInteger(n) && n >= 1 && n <= MAX_USES);
  const noGateway = gateway === null;

  const create = async () => {
    setBusy(true);
    setError(null);
    try {
      const link = await makeShare({
        fileIds: target.fileIds,
        folderIds: target.folderIds,
        albumIds: target.albumIds ?? [],
        gatewayOnly: !direct,
        name: name.trim(),
        expiresInMs: expiry,
        uses: limit ? n : null,
        passphrase: passphrase || null,
      });
      setMade(link);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Page padded={false}>
      <View style={{ paddingHorizontal: 16 }}>
        <Txt color={c.onSurfaceVariant} style={{ marginVertical: 8 }}>
          {target.label}: anyone with the link can open {target.fileIds.length + target.folderIds.length + (target.albumIds?.length ?? 0) === 1 ? 'it' : 'them'} in a browser, without
          an Ursa account.
        </Txt>
        {noGateway ? (
          <Notice
            text="Sharing needs a share gateway: the web address people open links on. Set one up first."
            action={<Button label="Set up a gateway" kind="text" onPress={() => router.push('/share-gateway')} style={{ alignSelf: 'flex-start' }} />}
          />
        ) : null}
        <Field label="Name" placeholder="Automatic" value={name} onChangeText={setName} autoCorrect={false} />
      </View>

      <SectionHeader>Expires after</SectionHeader>
      <View style={{ flexDirection: 'row', gap: 8, paddingHorizontal: 16 }}>
        {EXPIRIES.map((e) => (
          <Chip key={e.ms} label={e.label} selected={expiry === e.ms} onPress={() => setExpiry(e.ms)} />
        ))}
      </View>

      <SectionHeader>Protection</SectionHeader>
      <Group>
        <ListRow
          icon="pin"
          title="Limit opens"
          subtitle={limit ? 'The link stops after this many opens' : 'Any number until it expires'}
          onPress={() => setLimit(!limit)}
          trailing={<Switch value={limit} onChange={setLimit} />}
        />
        <Divider inset={56} />
        <ListRow
          icon="bolt"
          title="Direct downloads in Ursa"
          subtitle={direct ? 'Faster in Ursa. Shows your account id and node addresses' : 'All through the gateway, which hides your account and nodes'}
          onPress={() => setDirect(!direct)}
          trailing={<Switch value={direct} onChange={setDirect} />}
        />
      </Group>
      <View style={{ paddingHorizontal: 16 }}>
        {limit ? (
          <Field
            label="Opens"
            value={uses}
            onChangeText={setUses}
            keyboardType="number-pad"
            error={usesOk ? null : `From 1 to ${MAX_USES}.`}
          />
        ) : null}
        {/* Plain text, kept out of autofill: a passphrase nobody typed makes a link that opens for no one. */}
        <Field
          label="Passphrase (optional)"
          placeholder="None"
          value={passphrase}
          onChangeText={setPassphrase}
          autoCapitalize="none"
          autoCorrect={false}
          autoComplete="off"
          importantForAutofill="no"
          supporting={passphrase ? 'The link will ask for this. Send it separately from the link.' : 'With one, the link asks for it before showing anything.'}
        />
        {error ? <Notice tone="error" text={error} /> : null}
        <Button label="Create link" icon="link" style={{ marginTop: 16 }} busy={busy} disabled={!usesOk || noGateway || gateway === undefined} onPress={create} />
      </View>
    </Page>
  );
}
