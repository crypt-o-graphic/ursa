import { router, useLocalSearchParams } from 'expo-router';
import { useState } from 'react';
import { Share, View } from 'react-native';
import { errorText } from 'ursa-core';

import { type AlbumRole, createAlbumLink } from '@/core/albums';
import { useTheme } from '@/theme';
import { Button, Chip, Notice, Page, Switch, Txt } from '@/ui/kit';

const ROLES: { label: string; value: AlbumRole }[] = [
  { label: 'Look and save', value: 'viewer' },
  { label: 'Look and add', value: 'contributor' },
];
const DAYS = [
  { label: '1 day', value: 1 },
  { label: '7 days', value: 7 },
  { label: '30 days', value: 30 },
];
const USES: { label: string; value: number | null }[] = [
  { label: 'Anyone', value: null },
  { label: '1 person', value: 1 },
  { label: '5', value: 5 },
  { label: '25', value: 25 },
];

/** Makes an invite link to an album, for people who aren't friends. */
export default function AlbumInviteLink() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { c } = useTheme();
  const [role, setRole] = useState<AlbumRole>('viewer');
  const [days, setDays] = useState(7);
  const [uses, setUses] = useState<number | null>(null);
  const [approve, setApprove] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const make = async () => {
    setBusy(true);
    setError(null);
    try {
      const link = await createAlbumLink(id, { role, days, uses, approve });
      router.back();
      Share.share({ message: link.link }).catch(() => {});
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  };

  return (
    <Page>
      <Choice title="They can" options={ROLES} value={role} onChange={setRole} />
      <Choice title="Works for" options={DAYS} value={days} onChange={setDays} />
      <Choice title="Lets in" options={USES} value={uses} onChange={setUses} />
      <View style={{ flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between', paddingVertical: 12 }}>
        <Txt role="titleMedium">I approve each person</Txt>
        <Switch value={approve} onChange={setApprove} />
      </View>
      <Txt color={c.onSurfaceVariant} style={{ marginVertical: 8 }}>
        {approve
          ? 'They need Ursa, but don’t have to be your friend. You let each one in under Albums.'
          : 'Whoever has the link gets in, the next time your Ursa is open. They need Ursa, but don’t have to be your friend.'}
      </Txt>
      {error ? <Notice tone="error" text={error} /> : null}
      <Button label="Make link" busy={busy} onPress={make} style={{ alignSelf: 'flex-end', marginTop: 8 }} />
    </Page>
  );
}

function Choice<T>({ title, options, value, onChange }: { title: string; options: { label: string; value: T }[]; value: T; onChange: (v: T) => void }) {
  return (
    <View style={{ paddingVertical: 12, gap: 8 }}>
      <Txt role="titleMedium">{title}</Txt>
      <View style={{ flexDirection: 'row', flexWrap: 'wrap', gap: 8 }}>
        {options.map((o) => (
          <Chip key={o.label} label={o.label} selected={o.value === value} onPress={() => onChange(o.value)} />
        ))}
      </View>
    </View>
  );
}
