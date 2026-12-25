import { type ShareLinkInfo, type ShareRequest, type StopShareReport, Ursa } from 'ursa-core';

import { log } from './telemetry';

/** What the share screen is about to make a link for: picked where the files are, read there. */
export type ShareTarget = {
  fileIds: string[];
  folderIds: string[];
  albumIds?: string[];
  /** What the screen calls it ("IMG_0042.jpg", "3 photos"). */
  label: string;
};

let target: ShareTarget | null = null;

/** Remembers what to share; the caller then opens `/share`. Ids can be thousands, too many for route params. */
export function setShareTarget(t: ShareTarget) {
  target = t;
}

export function shareTarget(): ShareTarget | null {
  return target;
}

let albumFiles: string[] = [];

/** Files on their way into an album; the caller then opens `/album-add`. */
export function setAlbumFiles(ids: string[]) {
  albumFiles = ids;
}

export function takeAlbumFiles(): string[] {
  const ids = albumFiles;
  albumFiles = [];
  return ids;
}

const DAY_MS = 86_400_000;

/** The expiries a link can have; the core allows at most 30 days. */
export const EXPIRIES = [
  { label: '1 day', ms: DAY_MS },
  { label: '7 days', ms: 7 * DAY_MS },
  { label: '30 days', ms: 30 * DAY_MS },
] as const;

export const DEFAULT_EXPIRY_MS = 7 * DAY_MS;

/** The most opens a limited link can allow, here (the core takes any number). */
export const MAX_USES = 100;

export function listShares(): Promise<ShareLinkInfo[]> {
  return Ursa.shares();
}

export async function makeShare(request: ShareRequest): Promise<ShareLinkInfo> {
  const link = await Ursa.share(request);
  log('INFO', 'share: link made', { files: link.files, expiresInMs: request.expiresInMs, limited: request.uses != null, passphrase: link.passphrase });
  return link;
}

export async function stopShare(id: string): Promise<StopShareReport> {
  const report = await Ursa.stopShare(id);
  log('INFO', 'share: link stopped', { gateway: report.gateway, homeNodes: report.homeNodes, nodes: report.nodes });
  return report;
}

/** The gateway new links are made with; null: none is set up. */
export function shareGateway(): Promise<string | null> {
  return Ursa.shareGateway();
}

/** Sets the gateway (the core checks it answers first); null: the built-in one. */
export function setShareGateway(url: string | null): Promise<void> {
  return Ursa.setShareGateway(url);
}
