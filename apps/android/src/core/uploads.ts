import { File, Paths } from 'expo-file-system';
import { Asset as MediaAsset } from 'expo-media-library';
import { errorText, type UploadMeta, Ursa, withProgress } from 'ursa-core';

import { assetMeta, askForPhotos, eachAssetPage } from './camera-roll';
import { upsert } from './library';
import { askToNotify, workEnded, working } from './running';
import { session } from './session';
import { createStore, singleFlight, useStore } from './state';
import { log } from './telemetry';

export type QueueItem = {
  /** Absent for a camera-roll photo: looked up from `assetId` when its turn comes. */
  uri?: string;
  meta: UploadMeta;
  assetId?: string;
  /** Found by the camera-roll backup, which finds it again after a restart: not kept on disk. */
  scanned?: boolean;
  /** `uri` is a copy in the cache, to delete when the upload is over. */
  temp?: boolean;
};

type UploadsState = {
  /** Files in this batch, finished ones included. */
  total: number;
  done: number;
  failed: number;
  current: { name: string; done: number; total: number } | null;
  lastError: string | null;
  /** Looking through the camera roll for photos not backed up yet. */
  scanning: boolean;
};

const IDLE: UploadsState = { total: 0, done: 0, failed: 0, current: null, lastError: null, scanning: false };

export const uploads = createStore<UploadsState>(IDLE);

export function useUploads<U>(select: (s: UploadsState) => U): U {
  return useStore(uploads, select);
}

/** Which camera-roll assets are backed up (asset id → file id), on this phone only. */
const backedUp = {
  file: () => new File(Paths.document, 'backed-up.json'),
  map: null as Record<string, string> | null,
  async load(): Promise<Record<string, string>> {
    if (this.map) return this.map;
    try {
      const f = this.file();
      this.map = f.exists ? (JSON.parse(await f.text()) as Record<string, string>) : {};
    } catch {
      this.map = {};
    }
    return this.map;
  },
  save() {
    const f = this.file();
    if (!f.exists) f.create();
    f.write(JSON.stringify(this.map ?? {}));
  },
};

let queue: QueueItem[] = [];
/** Everything not yet in the library: queued, uploading, or staged and not committed. */
const pending = new Set<QueueItem>();
/** Gave up on, for now: `retryFailed` or the next start of the app tries them again. */
let failed: QueueItem[] = [];
let draining = false;
/** Bumped when the account goes away, so an upload already running does not record itself. */
let generation = 0;

/** How often one file is tried, and the wait before the next try (twice that before the third). */
const TRIES = 3;
const RETRY_MS = 3000;

/** The files picked by hand that are still to go up, on disk in case Android ends the process. */
const saved = {
  file: () => new File(Paths.document, 'upload-queue.json'),
  async load(): Promise<QueueItem[]> {
    try {
      const f = this.file();
      return f.exists ? (JSON.parse(await f.text()) as QueueItem[]) : [];
    } catch {
      return [];
    }
  },
  save() {
    try {
      const f = this.file();
      if (!f.exists) f.create();
      f.write(JSON.stringify([...failed, ...pending].filter((q) => !q.scanned)));
    } catch (e) {
      log('WARN', `could not save the upload queue: ${errorText(e)}`);
    }
  },
};

/**
 * Uploads are staged: the core stores each file but writes the library index once per batch,
 * since writing it per file re-uploaded the whole index for every photo of a backup. A staged
 * file shows in the library at once, but is only kept for good when its batch is committed, so
 * a camera-roll photo counts as backed up only then; one the app dies before committing is
 * found again by the next backup (or, picked by hand, is still in the saved queue) and uploaded
 * again.
 */
const BATCH_FILES = 25;
const BATCH_MS = 15_000;
/** Staged since the last commit. */
let uncommitted: { job: QueueItem; fileId: string }[] = [];
/**
 * When the staged uploads are due to be committed. Checked as uploads move rather than with a
 * timer: JavaScript timers do not run while the app is off screen.
 */
let commitAt = 0;

/** Writes the staged uploads into the library, and records what is now backed up. */
export const commitUploads = singleFlight(async () => {
  if (uncommitted.length === 0) return;
  const gen = generation;
  // A copy: a file staged while this runs may have missed this commit, and waits for the next.
  const batch = [...uncommitted];
  try {
    // 0 when another library change (a delete) already wrote them: they are committed either way.
    await Ursa.commitUploads();
    if (gen !== generation) return;
    const map = await backedUp.load();
    if (gen !== generation) return;
    uncommitted = uncommitted.filter((u) => !batch.includes(u));
    commitAt = Date.now() + BATCH_MS;
    for (const { job, fileId } of batch) {
      if (job.assetId) map[job.assetId] = fileId;
      pending.delete(job);
      cleanUp(job);
    }
    backedUp.save();
    saved.save();
  } catch (e) {
    if (gen !== generation) return;
    commitAt = Date.now() + BATCH_MS;
    uploads.set({ lastError: `Saving the library: ${errorText(e)}` });
    log('WARN', `upload commit failed: ${errorText(e)}`, { files: batch.length });
    // Kept for the next try: the next upload, the queue emptying, or the app leaving the screen.
  }
});

function staged(job: QueueItem, fileId: string) {
  if (uncommitted.length === 0) commitAt = Date.now() + BATCH_MS;
  uncommitted.push({ job, fileId });
  if (uncommitted.length >= BATCH_FILES) commitUploads();
  else commitIfDue();
}

function commitIfDue() {
  if (uncommitted.length > 0 && Date.now() >= commitAt) commitUploads();
}

/** Lets go of what the phone kept for an upload that is over. */
function cleanUp(job: QueueItem) {
  if (!job.uri) return;
  try {
    if (job.temp) new File(job.uri).delete();
    else if (job.uri.startsWith('content:')) Ursa.releaseAccess(job.uri);
  } catch {
    // Already gone.
  }
}

/** Keeps the queue going off screen, and shows how far it is. */
function showProgress() {
  const { done, failed: lost, total } = uploads.get();
  const over = done + lost;
  working('uploads', `Uploading ${Math.min(over + 1, total)} of ${total}`, over, total, true);
}

async function upload(job: QueueItem, name: string, gen: number) {
  const uri = job.uri ?? (await new MediaAsset(job.assetId!).getUri());
  const started = Date.now();
  const item = await withProgress(
    (task) => Ursa.uploadStaged(uri, job.meta, task),
    (done, total) => {
      if (gen !== generation) return;
      uploads.set({ current: { name, done, total } });
      commitIfDue();
    },
  );
  if (gen !== generation) return;
  // The core logs where its own part of the time went ("upload done"); this adds the phone's
  // part before it. No names: the type, the size and the times.
  log('INFO', 'upload: finished', {
    mime: item.mime,
    bytes: item.size,
    ms: Date.now() - started,
    prepareMs: Math.round(item.prepareMs ?? 0),
    backup: !!job.assetId,
  });
  const { prepareMs: _prepareMs, ...kept } = item;
  upsert(kept);
  staged(job, item.fileId);
  uploads.set((u) => ({ done: u.done + 1 }));
}

async function drain() {
  if (draining) return;
  draining = true;
  const gen = generation;
  try {
    while (gen === generation) {
      const job = queue.shift();
      if (!job) break;
      const name = job.meta.name ?? job.uri?.split('/').pop() ?? 'file';
      uploads.set({ current: { name, done: 0, total: 1 } });
      showProgress();
      for (let tries = 1; ; tries++) {
        try {
          await upload(job, name, gen);
          break;
        } catch (e) {
          if (gen !== generation) break;
          log('WARN', `upload failed: ${errorText(e)}`, { mime: job.meta.mime, tries });
          if (tries < TRIES) {
            // Off screen for hours, a phone changes networks: that must not fail the whole queue.
            await Ursa.waitForNetwork(RETRY_MS * tries).catch(() => {});
            if (gen !== generation) break;
            continue;
          }
          pending.delete(job);
          failed.push(job);
          uploads.set((u) => ({ failed: u.failed + 1, lastError: `${name}: ${errorText(e)}` }));
          break;
        }
      }
    }
    // The queue is empty: write what is staged now. More than once, since a commit already
    // running does not cover the last files, and one may fail.
    for (let tries = 1; tries <= TRIES && uncommitted.length > 0 && gen === generation; tries++) {
      if (tries > 1) await Ursa.waitForNetwork(RETRY_MS).catch(() => {});
      await commitUploads();
    }
  } finally {
    draining = false;
    if (gen === generation) {
      uploads.set({ current: null });
      saved.save();
    }
    // Files queued during the last commit, or under a new account while the old one's last
    // upload was finishing.
    if (queue.length) drain();
    else workEnded('uploads');
  }
}

export function enqueue(files: QueueItem[]) {
  // A photo already on its way (picked by hand during a backup) goes up once.
  const onTheWay = new Set([...pending].map((q) => q.assetId).filter(Boolean));
  const fresh = files.filter((q) => !q.assetId || !onTheWay.has(q.assetId));
  if (fresh.length === 0) return;
  const again = new Set(fresh.map((q) => q.assetId).filter(Boolean));
  failed = failed.filter((q) => !q.assetId || !again.has(q.assetId));
  const idle = !draining && queue.length === 0;
  for (const q of fresh) {
    queue.push(q);
    pending.add(q);
  }
  if (fresh.some((q) => !q.scanned)) saved.save();
  uploads.set((u) => (idle ? { ...IDLE, scanning: u.scanning, total: fresh.length } : { total: u.total + fresh.length }));
  drain();
}

export function retryFailed() {
  const again = failed;
  failed = [];
  enqueue(again);
}

let restored = false;

/** Queues again what was still to go up when the process ended. Once per process. */
export async function restoreQueue() {
  if (restored) return;
  restored = true;
  const gen = generation;
  const left = await saved.load();
  if (gen === generation) enqueue(left);
}

/** Queues every camera-roll photo (and video) not yet backed up, newest first. */
export const backupNow = singleFlight(async () => {
  uploads.set({ scanning: true });
  try {
    const { backupVideos } = session.get().prefs;
    if (!(await askForPhotos(backupVideos))) throw new Error('Ursa needs access to your photos to back them up.');
    const gen = generation;
    const map = await backedUp.load();
    // Page by page: the first photos start going up while the rest are still being looked through.
    await eachAssetPage(backupVideos, (page) => {
      if (gen !== generation) return false;
      enqueue(page.filter((a) => !map[a.id]).map((a) => ({ assetId: a.id, meta: assetMeta(a), scanned: true })));
      return true;
    });
    if (draining) await askToNotify();
  } catch (e) {
    uploads.set({ lastError: errorText(e) });
    log('WARN', `backup scan failed: ${errorText(e)}`);
  } finally {
    uploads.set({ scanning: false });
  }
});

/** The account went away: drop the queue and forget what was backed up under it. */
export function resetUploads() {
  generation += 1;
  for (const q of [...failed, ...pending]) cleanUp(q);
  queue = [];
  pending.clear();
  failed = [];
  uncommitted = [];
  backedUp.map = {};
  backedUp.save();
  saved.save();
  uploads.set(IDLE);
}
