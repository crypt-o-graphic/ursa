import { NativeModule, requireNativeModule } from 'expo';

/** The Ursa core (Rust, through UniFFI) as the app sees it. Errors carry the core's message. */

export type DeviceInfo = { deviceId: string; name: string; platform: string; addedMs: number; thisDevice: boolean };
export type NodeEntry = { id: string; label: string };
export type FriendInfo = { accountId: string; name: string; nodes: number };

export type Status = {
  deviceId: string;
  hasAccount: boolean;
  accountId: string | null;
  name: string | null;
  devices: DeviceInfo[];
  homeNodes: NodeEntry[];
  friends: FriendInfo[];
  /** Set when a stored account could not be opened (its nodes may be offline). */
  openError: string | null;
};

export type AccountKeys = {
  accountId: string;
  accountKey: string;
  /** After a link: the other device's relays (and token), which the core now runs on. Keep them. */
  relays?: string[] | null;
  relayToken?: string | null;
};

export type LibraryItem = {
  fileId: string;
  name: string;
  size: number;
  mime: string;
  createdMs: number;
  modifiedMs: number;
  addedMs: number;
  width: number | null;
  height: number | null;
  hasThumb: boolean;
  /** The folder it is in; null at the top. */
  dir: string | null;
  /** Its folder's path, `/`-separated; empty at the top. */
  path: string;
  /** After an upload: how long the phone took to copy the file out and draw its thumbnail. */
  prepareMs?: number;
};

/** A folder of the library. */
export type FolderEntry = { id: string; parent: string | null; name: string; path: string };

/** The library as folders: every folder and every file. */
export type LibraryTree = { folders: FolderEntry[]; files: LibraryItem[] };

/** One change to the tree (`ursa_client::Edit`). `null` for a folder means the top. */
export type Edit =
  | { op: 'create_folder'; id?: string; parent: string | null; name: string }
  | { op: 'rename_folder'; id: string; name: string }
  | { op: 'move_folder'; id: string; parent: string | null }
  | { op: 'delete_folder'; id: string }
  | { op: 'rename_file'; file_id: string; name: string }
  | { op: 'move_file'; file_id: string; dir: string | null }
  | { op: 'delete_file'; file_id: string };

export type PoolNode = {
  id: string;
  label: string;
  /** `home` for the account's own nodes, else the friend's name. */
  owner: string;
  reachable: boolean;
  path: string | null;
  role: 'owner' | 'granted' | 'none' | null;
  usedBytes: number | null;
  quotaBytes: number | null;
  version: string | null;
  backend: string | null;
  error: string | null;
};

export type RepairReport = { files: number; objectsChecked: number; objectsRebuilt: number; unrecoverable: string[] };

export type RecodeReport = { files: number; recodedFiles: number; objectsRecoded: number; shardsDeleted: number; failures: string[] };

export type GcReport = { nodesSwept: number; nodesSkipped: number; deleted: number; bytesFreed: number; keptYoung: number };

/** A share link: files opened in a browser by someone with no account. */
export type ShareLinkInfo = {
  /** What `stopShare` takes. */
  id: string;
  /** The link to send. Its secret is after the `#`. */
  url: string;
  name: string;
  createdMs: number;
  expiresMs: number;
  /** Opens allowed when made; null: any number until it expires. */
  uses: number | null;
  passphrase: boolean;
  files: number;
  bytes: number;
  /** The device that made it. */
  madeOn: string;
  expired: boolean;
  /** An Ursa app that opens it may download from the nodes themselves. */
  direct: boolean;
};

/** What to share, and how. Folders bring everything in them, under their own names. */
export type ShareRequest = {
  fileIds: string[];
  folderIds: string[];
  /** Empty: named from what it holds. */
  name: string;
  /** At most 30 days. */
  expiresInMs: number;
  uses?: number | null;
  passphrase?: string | null;
  /** Everything through the gateway, which hides the account and its nodes. */
  gatewayOnly?: boolean;
  /** This account's own files in each. */
  albumIds?: string[];
};

/** Who heard that a link was stopped. It is gone from the account either way. */
export type StopShareReport = {
  /** The gateway stopped serving it (at once). */
  gateway: boolean;
  /** Home nodes told: every node holding its pieces refuses within a minute. */
  homeNodes: number;
  /** Other nodes told directly. */
  nodes: number;
};

export type UploadMeta = {
  name?: string;
  mime?: string;
  createdMs?: number;
  modifiedMs?: number;
  width?: number;
  height?: number;
  /** The library folder to put it in; absent: the top. */
  dir?: string;
};

type Events = {
  onProgress(e: { task: string; done: number; total: number }): void;
  onLinkCode(e: { code: string }): void;
  onLinkRequest(e: { name: string; platform: string; code: string }): void;
  onLinkConfirm(e: { code: string }): void;
};

/** What copying someone's files into the library did: how many it added, and had already. */
export type Imported = { added: number; already: number };

declare class UrsaCoreModule extends NativeModule<Events> {
  init(accountKey: string | null, relays: string[], relayToken: string | null): Promise<Status>;
  /** Starts exporting the core's logs to an OTLP collector (once per process). */
  configureTelemetry(endpoint: string, instanceId: string, version: string): boolean;
  /** Sends the core's buffered logs now. */
  flushTelemetry(): void;
  /** Stops the endpoint, to `init` again with other relays. */
  shutdown(): Promise<void>;
  status(): Promise<Status>;
  /** Re-reads the account from its nodes (what other devices changed), then the status. */
  refresh(): Promise<Status>;
  createAccount(name: string): Promise<AccountKeys>;
  recoverPhrase(phrase: string): Promise<AccountKeys>;
  /** `uri`: the key file, from the document picker. */
  recoverKeyFile(uri: string, passphrase: string): Promise<AccountKeys>;
  linkJoin(code: string): Promise<AccountKeys>;
  /** Resolves with the joined device's name, or null when cancelled. */
  linkOffer(): Promise<string | null>;
  linkDecide(accept: boolean): Promise<void>;
  linkCancel(): Promise<void>;
  pool(): Promise<PoolNode[]>;
  claimNode(link: string, label: string): Promise<string>;
  forgetNode(nodeId: string): Promise<void>;
  invite(): Promise<string>;
  befriend(invite: string, quotaGb: number): Promise<FriendInfo>;
  recoveryPhrase(): Promise<string>;
  /** Writes the key file into the cache and returns its file:// URI, for the share sheet. */
  exportKeyFile(passphrase: string): Promise<string>;
  list(): Promise<LibraryItem[]>;
  /** Every folder and every file, with each file's folder. */
  tree(): Promise<LibraryTree>;
  /** Changes the tree in one library change (a JSON array of `Edit`s). Resolves with the ids of folders it made. */
  edit(editsJson: string): Promise<string[]>;
  thumb(fileId: string): Promise<string>;
  upload(uri: string, meta: UploadMeta, task: string): Promise<LibraryItem>;
  /** Uploads without writing the library entry yet; `commitUploads` writes a batch at once. */
  uploadStaged(uri: string, meta: UploadMeta, task: string): Promise<LibraryItem>;
  /** Writes every staged upload into the library in one change. Resolves with how many. */
  commitUploads(): Promise<number>;
  /** Long work is running: keep the process going off screen, with a notification. For `src/core/running.ts`. */
  workRunning(title: string, done: number, total: number, upload: boolean): void;
  workStopped(): void;
  /** Resolves after `ms`, once there is a network. Works off screen, where JavaScript timers do not run. */
  waitForNetwork(ms: number): Promise<void>;
  /** Keeps read access to picked documents (content:// URIs) after the app is swiped away or restarted. */
  keepAccess(uris: string[]): void;
  releaseAccess(uri: string): void;
  download(fileId: string, name: string, task: string): Promise<string>;
  saveToDevice(fileUri: string, name: string, mime: string): Promise<string>;
  /** Opens a downloaded file in the app that handles its type. */
  open(fileUri: string, mime: string): void;
  delete(fileId: string): Promise<void>;
  /** Several files in one library change (one index upload, one head save). */
  deleteMany(fileIds: string[]): Promise<void>;
  repair(task: string): Promise<RepairReport>;
  /** The storage report as JSON (see `src/core/storage.ts`); `k`/`n` add a shape being considered. */
  storage(k: number | null, n: number | null): Promise<string>;
  /** Chooses the code for the account's files: any `k` of `n` pieces rebuild one. Both null: automatic. */
  setProtection(k: number | null, n: number | null): Promise<void>;
  /** Moves every file to the chosen protection and deletes the old pieces; safe to stop and run again. */
  recode(task: string): Promise<RecodeReport>;
  /** Gives every friend an equal share of `bytes` on each node this account owns. */
  setGive(bytes: number): Promise<void>;
  /** Deletes pieces nothing uses that are older than `graceHours` (null: 72). */
  collectGarbage(graceHours: number | null): Promise<GcReport>;
  /** The account's share links, newest first. */
  shares(): Promise<ShareLinkInfo[]>;
  /** Makes a share link and registers it with the account's gateway. */
  share(request: ShareRequest): Promise<ShareLinkInfo>;
  /** Stops a share link everywhere it can, and forgets it. */
  stopShare(id: string): Promise<StopShareReport>;
  /** Opens someone else's link, spending one of its opens (JSON: `OpenedLink`, or `needs_passphrase`). */
  openLink(url: string, passphrase: string | null): Promise<string>;
  closeLink(linkId: string): Promise<void>;
  linkThumb(linkId: string, file: number): Promise<string>;
  /** Downloads one of a link's files into the cache (once); its file:// URI. */
  downloadLinkFile(linkId: string, file: number, name: string, task: string): Promise<string>;
  /** Copies files of a link into the library, in `dir` (null: the top), but for those it has. */
  importLink(linkId: string, files: number[], dir: string | null, task: string): Promise<Imported>;
  /** The albums (JSON, see `src/core/albums.ts`). */
  albums(): Promise<string>;
  album(albumId: string): Promise<string>;
  /** Brings shared albums up to date with what others changed (JSON: invites, ended, problems). */
  syncAlbums(): Promise<string>;
  createAlbum(name: string, fileIds: string[]): Promise<string>;
  renameAlbum(albumId: string, name: string): Promise<void>;
  deleteAlbum(albumId: string): Promise<void>;
  setAlbumCover(albumId: string, fileId: string | null): Promise<void>;
  addToAlbum(albumId: string, fileIds: string[]): Promise<void>;
  removeFromAlbum(albumId: string, fileIds: string[]): Promise<void>;
  /** Replaces who is in it: JSON `[{account, role}]`, all of them friends. */
  setAlbumMembers(albumId: string, membersJson: string): Promise<void>;
  joinAlbum(albumId: string): Promise<void>;
  leaveAlbum(albumId: string): Promise<void>;
  albumThumb(albumId: string, key: string): Promise<string>;
  downloadAlbumFile(albumId: string, key: string, name: string, task: string): Promise<string>;
  importAlbum(albumId: string, keys: string[], dir: string | null, task: string): Promise<Imported>;
  /** Makes an invite link to an album (JSON: `AlbumLink`), for people who aren't friends; `uses` null: any number. */
  createAlbumLink(albumId: string, role: string, expiresInMs: number, uses: number | null, approve: boolean): Promise<string>;
  /** An album's invite links, newest first (JSON). */
  albumLinks(albumId: string): Promise<string>;
  stopAlbumLink(linkId: string): Promise<void>;
  /** Lets someone who asked to join in, or turns them down. */
  answerAlbumRequest(albumId: string, account: string, accept: boolean): Promise<void>;
  /** What an `ursa-album:` link is to, without using it (JSON: `InvitePeek`). */
  peekAlbumLink(link: string): Promise<string>;
  /** Uses one: asks to be let in (JSON: `InvitePeek`). */
  askForAlbum(link: string): Promise<string>;
  cancelAlbumAsk(id: string): Promise<void>;
  /** The gateway new links are made with; null: none is set up. */
  shareGateway(): Promise<string | null>;
  /** Sets the gateway for new links, after checking it answers; null: the built-in one. */
  setShareGateway(url: string | null): Promise<void>;
  signOut(): Promise<void>;
}

export const Ursa = requireNativeModule<UrsaCoreModule>('UrsaCore');

let nextTask = 0;
/** A fresh id for a call that reports progress. */
export function taskId(): string {
  nextTask += 1;
  return `t${nextTask}`;
}

/** Runs `run(task)` with `onProgress` called for that task's progress events. */
export async function withProgress<T>(run: (task: string) => Promise<T>, onProgress: (done: number, total: number) => void): Promise<T> {
  const task = taskId();
  const sub = Ursa.addListener('onProgress', (e) => {
    if (e.task === task) onProgress(e.done, e.total);
  });
  try {
    return await run(task);
  } finally {
    sub.remove();
  }
}

export function errorText(e: unknown): string {
  if (e instanceof Error) return e.message;
  return String(e);
}
