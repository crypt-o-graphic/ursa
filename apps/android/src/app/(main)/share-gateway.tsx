import { useCallback, useEffect, useState } from 'react';
import { errorText } from 'ursa-core';

import { setShareGateway, shareGateway } from '@/core/shares';
import { useTheme } from '@/theme';
import { Button, Field, Notice, Page, Txt } from '@/ui/kit';

/** The account's share gateway: the web address share links open on. */
export default function ShareGateway() {
  const { c } = useTheme();
  /** undefined: still asking; null: none set up. */
  const [current, setCurrent] = useState<string | null | undefined>(undefined);
  const [url, setUrl] = useState('');
  const [busy, setBusy] = useState<'save' | 'default' | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState<string | null>(null);

  const show = useCallback((g: string | null) => {
    setCurrent(g);
    setUrl(g ?? '');
  }, []);

  useEffect(() => {
    shareGateway().then(show, (e) => setError(errorText(e)));
  }, [show]);

  const apply = async (which: 'save' | 'default', value: string | null) => {
    setBusy(which);
    setError(null);
    setSaved(null);
    try {
      await setShareGateway(value);
      const g = await shareGateway();
      show(g);
      setSaved(g ? `New links open on ${g}.` : 'Saved.');
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  return (
    <Page>
      <Txt color={c.onSurfaceVariant} style={{ marginVertical: 8 }}>
        Share links open on a gateway: the web server that sends shared files to a browser. New links are made with it.
      </Txt>
      <Txt role="titleSmall" style={{ marginTop: 8 }}>
        Current
      </Txt>
      <Txt color={c.onSurfaceVariant} selectable style={{ marginBottom: 8 }}>
        {current === undefined ? '…' : (current ?? 'Not set up')}
      </Txt>
      <Field
        label="Gateway address"
        value={url}
        onChangeText={setUrl}
        placeholder="https://share.example.com"
        autoCapitalize="none"
        autoCorrect={false}
        keyboardType="url"
        supporting="Ursa checks that it answers as a gateway before saving."
      />
      {error ? <Notice tone="error" text={error} /> : null}
      {saved ? <Notice text={saved} /> : null}
      <Button
        label="Save"
        style={{ marginTop: 16 }}
        busy={busy === 'save'}
        disabled={busy !== null || !url.trim() || url.trim() === current}
        onPress={() => apply('save', url.trim())}
      />
      <Button
        label="Use default"
        kind="text"
        style={{ marginTop: 8, alignSelf: 'center' }}
        busy={busy === 'default'}
        disabled={busy !== null}
        onPress={() => apply('default', null)}
      />
    </Page>
  );
}
