import { PermissionsAndroid } from 'react-native';
import { Ursa } from 'ursa-core';

/**
 * Long work (uploads, deletes, saves, a protection switch) that has to go on when the app leaves
 * the screen. While any runs, `WorkService.kt` keeps the process going and shows a notification
 * with its progress; without it Android freezes the app moments after it is left.
 *
 * JavaScript timers do not run off screen, so nothing such work waits on may use `setTimeout`:
 * `Ursa.waitForNetwork` does the waiting.
 */
type Work = { title: string; done: number; total: number; upload: boolean };

const running = new Map<string, Work>();
let shown = '';

function show(force = false) {
  const [first] = running.values();
  if (!first) {
    shown = '';
    Ursa.workStopped();
    return;
  }
  const title = [...running.values()].map((w) => w.title).join(' · ');
  const percent = first.total > 0 ? Math.floor((first.done / first.total) * 100) : -1;
  // Progress comes many times a second; Android drops notifications updated that often.
  const now = `${title}|${percent}`;
  if (now === shown && !force) return;
  shown = now;
  Ursa.workRunning(title, Math.max(percent, 0), percent < 0 ? 0 : 100, first.upload);
}

/** `key`'s work is running, or got further. A `total` of 0: how far is not known. */
export function working(key: string, title: string, done = 0, total = 0, upload = false) {
  running.set(key, { title, done, total, upload });
  show();
}

export function workEnded(key: string) {
  if (running.delete(key)) show();
}

/** The app is back on screen: starts the service again if Android ended it, or refused it before. */
export function keepWorking() {
  if (running.size > 0) show(true);
}

let nextKey = 0;

/** Runs `run` as such work, with its progress in the notification. */
export async function asWork<T>(title: string, run: (progress: (done: number, total: number) => void) => Promise<T>): Promise<T> {
  nextKey += 1;
  const key = `w${nextKey}`;
  working(key, title);
  try {
    return await run((done, total) => working(key, title, done, total));
  } finally {
    workEnded(key);
  }
}

let asked = false;

/** Asks, once per run of the app, to show progress notifications. The work goes on either way. */
export async function askToNotify() {
  if (asked) return;
  asked = true;
  await PermissionsAndroid.request('android.permission.POST_NOTIFICATIONS').catch(() => {});
}
