//! `ursa-host`: what a desktop app runs to be an Ursa device.
//!
//! The app owns the account root and keeps it under the OS's protection; it hands it over in
//! `init` (or receives it from `create`, `recover` or `link_join`) and the host keeps it in
//! memory only. Everything else (the pool, coded storage, recovery, linking) is
//! [`ursa_client`].
//!
//! Wire: one JSON object per line. Requests carry an `id` and a `cmd`; every request gets one
//! response with the same `id` (`ok` plus fields, or `ok: false` and `error`). Long operations
//! also emit events first: `{"event":"progress","id","done","total"}`, `{"event":"link_confirm",
//! "id","code"}` while joining, and `{"event":"link_request","id","name","platform","code"}`
//! while offering, answered with `link_decide`. Logs go to stderr.
//!
//! Share links: `shares`, `share` (`files`, `folders`, `name`, `expires_in_ms`, `uses`,
//! `passphrase`, `gateway_only`), `stop_share {id}`, `share_gateway` and `set_share_gateway {url}`.
//! Someone else's link: `open_link {url, passphrase}`, then `link_thumb`, `download_link` and
//! `import_link` by the `link_id` it gave, and `close_link`.
//!
//! Albums: `albums`, `album {album_id}` (its files), and the commands from `create_album` on.
//! `sync_albums` picks up what others changed and lists the albums offered to this account.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};
use ursa_client::{Device, NetConfig, Session, UploadMeta};
use ursa_core::account::{Account, KeyFile, recovery_phrase, root_from_phrase};
use ursa_core::crypto::AccountKey;

#[derive(Debug, Deserialize)]
struct Envelope {
    id: u64,
    #[serde(flatten)]
    cmd: Command,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Command {
    Init {
        data_dir: PathBuf,
        /// The account root as hex, if this device has one.
        #[serde(default)]
        account_key: Option<String>,
        #[serde(default)]
        relays: Vec<String>,
        #[serde(default)]
        relay_token: Option<String>,
        #[serde(default)]
        device_name: Option<String>,
        #[serde(default)]
        platform: Option<String>,
    },
    Create {
        name: String,
    },
    Recover {
        #[serde(default)]
        phrase: Option<String>,
        #[serde(default)]
        key_file: Option<String>,
        #[serde(default)]
        passphrase: Option<String>,
    },
    LinkJoin {
        code: String,
    },
    LinkOffer,
    LinkDecide {
        accept: bool,
    },
    LinkCancel,
    Status,
    /// Re-reads the account from its nodes, then answers like `status`.
    Refresh,
    Pool,
    Claim {
        link: String,
        #[serde(default)]
        label: String,
    },
    ForgetNode {
        node_id: String,
    },
    Invite,
    Befriend {
        invite: String,
        #[serde(default = "default_quota_gb")]
        quota_gb: u64,
    },
    RecoveryPhrase,
    KeyFile {
        passphrase: String,
    },
    List,
    /// Every folder and every file.
    Tree,
    /// Changes the tree in one library change; see `ursa_client::Edit`.
    Edit {
        edits: Vec<ursa_client::Edit>,
    },
    Upload(UploadMeta),
    /// Uploads without writing the index; `commit_uploads` writes every staged file in one change.
    UploadStaged(UploadMeta),
    CommitUploads,
    /// Uploads a folder from this computer and everything in it into `dir` (`None`: the root).
    UploadFolder {
        path: PathBuf,
        #[serde(default)]
        dir: Option<String>,
    },
    /// Downloads a library folder and everything in it into `out_dir`.
    DownloadFolder {
        folder_id: String,
        out_dir: PathBuf,
    },
    Thumb {
        file_id: String,
    },
    Download {
        file_id: String,
        out_path: PathBuf,
    },
    Delete {
        file_id: String,
    },
    /// The account's share links, newest first.
    Shares,
    /// Makes a share link (`ursa_client::ShareOptions`).
    Share(ursa_client::ShareOptions),
    StopShare {
        id: String,
    },
    /// Opens someone else's link: `{status: "open", link_id, name, bytes, ends_ms, files}`, or
    /// `{status: "needs_passphrase"}`.
    OpenLink {
        url: String,
        #[serde(default)]
        passphrase: Option<String>,
    },
    CloseLink {
        link_id: String,
    },
    LinkThumb {
        link_id: String,
        file: u32,
    },
    /// Saves files from an open link (by index; none: all of them) into `out_dir`.
    DownloadLink {
        link_id: String,
        #[serde(default)]
        files: Vec<u32>,
        out_dir: PathBuf,
    },
    /// Copies files from an open link into the library, in `dir` (`None`: the root).
    ImportLink {
        link_id: String,
        #[serde(default)]
        files: Vec<u32>,
        #[serde(default)]
        dir: Option<String>,
    },
    Albums,
    /// An album and its files.
    Album {
        album_id: String,
    },
    CreateAlbum {
        name: String,
        #[serde(default)]
        file_ids: Vec<String>,
    },
    RenameAlbum {
        album_id: String,
        name: String,
    },
    DeleteAlbum {
        album_id: String,
    },
    SetAlbumCover {
        album_id: String,
        #[serde(default)]
        file_id: Option<String>,
    },
    AddToAlbum {
        album_id: String,
        file_ids: Vec<String>,
    },
    RemoveFromAlbum {
        album_id: String,
        file_ids: Vec<String>,
    },
    /// Replaces who is in an album: `[{account, role: "contributor" | "viewer"}]`; none: stops sharing.
    SetAlbumMembers {
        album_id: String,
        members: Vec<ursa_client::AlbumPerson>,
    },
    SyncAlbums,
    JoinAlbum {
        album_id: String,
    },
    /// Leaves an album, or turns an offer of one down.
    LeaveAlbum {
        album_id: String,
    },
    AlbumThumb {
        album_id: String,
        key: String,
    },
    DownloadAlbum {
        album_id: String,
        #[serde(default)]
        keys: Vec<String>,
        out_dir: PathBuf,
    },
    ImportAlbum {
        album_id: String,
        #[serde(default)]
        keys: Vec<String>,
        #[serde(default)]
        dir: Option<String>,
    },
    /// An invite link to an album, for people who aren't friends.
    CreateAlbumLink {
        album_id: String,
        #[serde(flatten)]
        options: ursa_client::AlbumLinkOptions,
    },
    AlbumLinks {
        album_id: String,
    },
    StopAlbumLink {
        link_id: String,
    },
    /// Answers someone in `sync_albums`'s `requests`.
    AnswerAlbumRequest {
        album_id: String,
        account: String,
        accept: bool,
    },
    /// What an `ursa-album:` link is to, without using it.
    PeekAlbumLink {
        link: String,
    },
    /// Uses one: asks to be let in.
    AskForAlbum {
        link: String,
    },
    CancelAlbumAsk {
        album_id: String,
    },
    /// The gateway new links are made with (`null`: none set up).
    ShareGateway,
    SetShareGateway {
        #[serde(default)]
        url: Option<String>,
    },
    Repair,
    /// Everything the Pool and Usage screens show; `k`/`n` adds that shape to the choices.
    Storage {
        #[serde(default)]
        k: Option<u16>,
        #[serde(default)]
        n: Option<u16>,
    },
    /// `k` and `n`, or neither for automatic.
    SetProtection {
        #[serde(default)]
        k: Option<u16>,
        #[serde(default)]
        n: Option<u16>,
    },
    Recode,
    SetGive {
        bytes: u64,
    },
    /// Deletes unreferenced pieces older than `grace_hours` (default 72).
    Gc {
        #[serde(default)]
        grace_hours: Option<f64>,
    },
}

fn default_quota_gb() -> u64 {
    10
}

#[derive(Clone)]
struct Out {
    id: u64,
    tx: mpsc::UnboundedSender<Value>,
}

impl Out {
    fn send(&self, v: Value) {
        let _ = self.tx.send(v);
    }
    fn event(&self, name: &str, mut v: Value) {
        if let Value::Object(m) = &mut v {
            m.insert("event".into(), json!(name));
            m.insert("id".into(), json!(self.id));
        }
        self.send(v);
    }
    fn progress(&self, done: u64, total: u64) {
        self.event("progress", json!({ "done": done, "total": total }));
    }
}

#[derive(Default)]
struct Host {
    device: Mutex<Option<Arc<Device>>>,
    session: Mutex<Option<Arc<Session>>>,
    names: Mutex<(String, String)>,
    /// The decision channel for a link request now on screen.
    decision: Mutex<Option<oneshot::Sender<bool>>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // stdout is the protocol, so log lines go to stderr. The app passes the collector and its
    // telemetry id in the OTEL_* environment.
    ursa_telemetry::init_console(
        "info,iroh=warn,noq=warn",
        true,
        ursa_telemetry::Config::from_env("ursa-windows", "host", env!("CARGO_PKG_VERSION")),
    );
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            let mut line = serde_json::to_vec(&v).expect("json");
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let host = Arc::new(Host::default());
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let env: Envelope = match serde_json::from_str(&line) {
            Ok(e) => e,
            Err(e) => {
                let id = serde_json::from_str::<Value>(&line).ok().and_then(|v| v["id"].as_u64());
                let _ = tx.send(json!({ "id": id, "ok": false, "error": format!("bad request: {e}") }));
                continue;
            }
        };
        let out = Out { id: env.id, tx: tx.clone() };
        let host = host.clone();
        tokio::spawn(async move {
            let id = env.id;
            let result = run(&host, env.cmd, &out).await;
            out.send(match result {
                Ok(mut v) => {
                    if let Value::Object(m) = &mut v {
                        m.insert("id".into(), json!(id));
                        m.insert("ok".into(), json!(true));
                    }
                    v
                }
                Err(e) => {
                    // The app shows it; this is what makes it visible in the collector too.
                    tracing::warn!("command failed: {e:#}");
                    json!({ "id": id, "ok": false, "error": format!("{e:#}") })
                }
            });
        });
    }
    if let Some(d) = host.device.lock().await.as_ref() {
        d.shutdown().await;
    }
    drop(tx);
    let _ = writer.await;
    ursa_telemetry::flush();
    Ok(())
}

impl Host {
    async fn device(&self) -> Result<Arc<Device>> {
        self.device.lock().await.clone().context("send init first")
    }

    async fn session(&self) -> Result<Arc<Session>> {
        self.session.lock().await.clone().context("this device has no account yet")
    }

    /// The account root as the app stores it, plus what it shows during onboarding.
    fn account_result(session: &Session) -> Value {
        json!({
            "account_id": session.account_id(),
            "account_key": hex_root(session.account.root()),
        })
    }

    async fn status(&self) -> Result<Value> {
        let device = self.device().await?;
        let Some(s) = self.session.lock().await.clone() else {
            return Ok(json!({ "has_account": false, "device_id": device.id() }));
        };
        let st = s.state().await;
        Ok(json!({
            "has_account": true,
            "device_id": device.id(),
            "account_id": s.account_id(),
            "name": st.name,
            "seq": s.seq().await,
            "devices": st.devices,
            "home_nodes": st.home_nodes,
            "friends": st.friends.iter().map(|f| json!({ "account": f.account, "name": f.name, "nodes": f.nodes.len() })).collect::<Vec<_>>(),
        }))
    }
}

fn hex_root(root: &AccountKey) -> String {
    root.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

async fn run(host: &Host, cmd: Command, out: &Out) -> Result<Value> {
    match cmd {
        Command::Init { data_dir, account_key, relays, relay_token, device_name, platform } => {
            let device = Device::start(&data_dir, &NetConfig { relays, relay_token, pkarr: vec![] }).await?;
            let names = (device_name.unwrap_or_else(|| "This PC".into()), platform.unwrap_or_else(|| "windows".into()));
            *host.names.lock().await = names.clone();
            *host.device.lock().await = Some(device.clone());
            if let Some(hex) = account_key {
                let root = AccountKey::from_hex(&hex).map_err(|e| anyhow!("{e}"))?;
                match device.open(root, &names.0, &names.1).await {
                    Ok(s) => *host.session.lock().await = Some(s),
                    // The app shows this and keeps the root: the account's nodes may be offline.
                    Err(e) => {
                        return Ok(
                            json!({ "device_id": device.id(), "has_account": false, "open_error": format!("{e:#}") }),
                        );
                    }
                }
            }
            host.status().await
        }
        Command::Create { name } => {
            let device = host.device().await?;
            let (dn, pf) = host.names.lock().await.clone();
            let s = device.create_account(&name, &dn, &pf).await?;
            let v = Host::account_result(&s);
            *host.session.lock().await = Some(s);
            Ok(v)
        }
        Command::Recover { phrase, key_file, passphrase } => {
            let device = host.device().await?;
            let (dn, pf) = host.names.lock().await.clone();
            let account = match (phrase, key_file) {
                (Some(p), _) => Account::from_root(root_from_phrase(&p).map_err(|e| anyhow!("{e}"))?),
                (None, Some(k)) => KeyFile::from_json(&k)
                    .and_then(|kf| kf.open(passphrase.as_deref().unwrap_or_default()))
                    .map_err(|e| anyhow!("{e}"))?,
                (None, None) => bail!("give a recovery phrase or a key file"),
            };
            let s = device.open(account.root().clone(), &dn, &pf).await?;
            let v = Host::account_result(&s);
            *host.session.lock().await = Some(s);
            Ok(v)
        }
        Command::LinkJoin { code } => {
            let device = host.device().await?;
            let (dn, pf) = host.names.lock().await.clone();
            let o = out.clone();
            let linked = device.join(&code, &dn, &pf, move |c| o.event("link_confirm", json!({ "code": c }))).await?;
            let mut v = Host::account_result(&linked.session);
            // The other device's relays, which this device now runs on: the app keeps them for
            // its next start. Joining may have restarted the device on them.
            if let Some(n) = &linked.network {
                v["relays"] = json!(n.relays);
                v["relay_token"] = json!(n.relay_token);
            }
            *host.device.lock().await = Some(linked.session.device.clone());
            *host.session.lock().await = Some(linked.session);
            Ok(v)
        }
        Command::LinkOffer => {
            let s = host.session().await?;
            let (code, mut attempts) = s.offer_link().await;
            out.event("link_code", json!({ "code": code.to_string() }));
            while let Some((who, confirm, decide)) = attempts.recv().await {
                let (tx, rx) = oneshot::channel();
                *host.decision.lock().await = Some(tx);
                out.event("link_request", json!({ "name": who.name, "platform": who.platform, "code": confirm }));
                let accept = rx.await.unwrap_or(false);
                let _ = decide.send(accept);
                if accept {
                    return Ok(json!({ "linked": who.name, "platform": who.platform }));
                }
            }
            Ok(json!({ "linked": null }))
        }
        Command::LinkDecide { accept } => {
            let tx = host.decision.lock().await.take().context("no link request is waiting")?;
            let _ = tx.send(accept);
            Ok(json!({}))
        }
        Command::LinkCancel => {
            host.session().await?.cancel_link().await;
            if let Some(tx) = host.decision.lock().await.take() {
                let _ = tx.send(false);
            }
            Ok(json!({}))
        }
        Command::Status => host.status().await,
        Command::Refresh => {
            host.session().await?.refresh().await?;
            host.status().await
        }
        Command::Pool => Ok(json!({ "nodes": host.session().await?.pool().await })),
        Command::Claim { link, label } => {
            let s = host.session().await?;
            let n = s.claim_node(&link, &label).await?;
            Ok(json!({ "node_id": n.id }))
        }
        Command::ForgetNode { node_id } => {
            host.session().await?.forget_node(&node_id).await?;
            Ok(json!({}))
        }
        Command::Invite => Ok(json!({ "invite": host.session().await?.invite().await.encode() })),
        Command::Befriend { invite, quota_gb } => {
            let f = host.session().await?.add_friend(&invite, quota_gb * 1_000_000_000).await?;
            Ok(json!({ "account": f.account, "name": f.name }))
        }
        Command::RecoveryPhrase => Ok(json!({ "phrase": recovery_phrase(host.session().await?.account.root()) })),
        Command::KeyFile { passphrase } => {
            if passphrase.chars().count() < 8 {
                bail!("use a passphrase of at least 8 characters");
            }
            let s = host.session().await?;
            let kf = KeyFile::create(&s.account, &passphrase).map_err(|e| anyhow!("{e}"))?;
            Ok(json!({ "key_file": kf.to_json(), "account_id": s.account_id() }))
        }
        Command::List => Ok(json!({ "items": host.session().await?.list().await? })),
        Command::Tree => Ok(serde_json::to_value(host.session().await?.tree().await?)?),
        Command::Edit { edits } => Ok(json!({ "created": host.session().await?.edit(edits).await? })),
        Command::Upload(meta) => {
            let s = host.session().await?;
            let o = out.clone();
            let item = s.upload(meta, move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "item": item }))
        }
        Command::UploadStaged(meta) => {
            let s = host.session().await?;
            let o = out.clone();
            let item = s.upload_staged(meta, move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "item": item }))
        }
        Command::CommitUploads => Ok(json!({ "committed": host.session().await?.commit_uploads().await? })),
        Command::UploadFolder { path, dir } => {
            let s = host.session().await?;
            let o = out.clone();
            let (id, files) = s.upload_folder(&path, dir, move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "folder_id": id, "files": files }))
        }
        Command::DownloadFolder { folder_id, out_dir } => {
            let s = host.session().await?;
            let o = out.clone();
            let path = s.download_folder(&folder_id, &out_dir, move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "path": path }))
        }
        Command::Thumb { file_id } => Ok(json!({ "path": host.session().await?.thumb(&file_id).await? })),
        Command::Download { file_id, out_path } => {
            let s = host.session().await?;
            let o = out.clone();
            s.download(&file_id, &out_path, move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "path": out_path }))
        }
        Command::Delete { file_id } => {
            host.session().await?.delete(&file_id).await?;
            Ok(json!({}))
        }
        Command::Shares => Ok(json!({ "shares": host.session().await?.shares().await })),
        Command::Share(opts) => Ok(json!({ "share": host.session().await?.share(opts).await? })),
        Command::StopShare { id } => Ok(serde_json::to_value(host.session().await?.stop_share(&id).await?)?),
        Command::OpenLink { url, passphrase } => {
            Ok(serde_json::to_value(host.session().await?.open_link(&url, passphrase.as_deref()).await?)?)
        }
        Command::CloseLink { link_id } => {
            host.session().await?.close_link(&link_id);
            Ok(json!({}))
        }
        Command::LinkThumb { link_id, file } => {
            Ok(json!({ "path": host.session().await?.link_thumb(&link_id, file).await? }))
        }
        Command::DownloadLink { link_id, files, out_dir } => {
            let s = host.session().await?;
            let o = out.clone();
            let paths = s.download_link(&link_id, &files, &out_dir, move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "paths": paths }))
        }
        Command::ImportLink { link_id, files, dir } => {
            let s = host.session().await?;
            let o = out.clone();
            let done = s.import_link(&link_id, &files, dir, move |d, t| o.progress(d, t)).await?;
            Ok(serde_json::to_value(done)?)
        }
        Command::Albums => Ok(json!({ "albums": host.session().await?.albums().await? })),
        Command::Album { album_id } => Ok(serde_json::to_value(host.session().await?.open_album(&album_id).await?)?),
        Command::CreateAlbum { name, file_ids } => {
            Ok(json!({ "album_id": host.session().await?.create_album(&name, &file_ids).await? }))
        }
        Command::RenameAlbum { album_id, name } => {
            host.session().await?.rename_album(&album_id, &name).await?;
            Ok(json!({}))
        }
        Command::DeleteAlbum { album_id } => {
            host.session().await?.delete_album(&album_id).await?;
            Ok(json!({}))
        }
        Command::SetAlbumCover { album_id, file_id } => {
            host.session().await?.set_album_cover(&album_id, file_id.as_deref()).await?;
            Ok(json!({}))
        }
        Command::AddToAlbum { album_id, file_ids } => {
            host.session().await?.add_to_album(&album_id, &file_ids).await?;
            Ok(json!({}))
        }
        Command::RemoveFromAlbum { album_id, file_ids } => {
            host.session().await?.remove_from_album(&album_id, &file_ids).await?;
            Ok(json!({}))
        }
        Command::SetAlbumMembers { album_id, members } => {
            host.session().await?.set_album_members(&album_id, &members).await?;
            Ok(json!({}))
        }
        Command::SyncAlbums => Ok(serde_json::to_value(host.session().await?.sync_albums().await?)?),
        Command::JoinAlbum { album_id } => {
            host.session().await?.join_album(&album_id).await?;
            Ok(json!({}))
        }
        Command::LeaveAlbum { album_id } => {
            host.session().await?.leave_album(&album_id).await?;
            Ok(json!({}))
        }
        Command::AlbumThumb { album_id, key } => {
            Ok(json!({ "path": host.session().await?.album_thumb(&album_id, &key).await? }))
        }
        Command::DownloadAlbum { album_id, keys, out_dir } => {
            let s = host.session().await?;
            let o = out.clone();
            let paths = s.download_album(&album_id, &keys, &out_dir, move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "paths": paths }))
        }
        Command::ImportAlbum { album_id, keys, dir } => {
            let s = host.session().await?;
            let o = out.clone();
            let done = s.import_album(&album_id, &keys, dir, move |d, t| o.progress(d, t)).await?;
            Ok(serde_json::to_value(done)?)
        }
        Command::CreateAlbumLink { album_id, options } => {
            Ok(serde_json::to_value(host.session().await?.create_album_link(&album_id, options).await?)?)
        }
        Command::AlbumLinks { album_id } => Ok(json!({ "links": host.session().await?.album_links(&album_id).await? })),
        Command::StopAlbumLink { link_id } => {
            host.session().await?.stop_album_link(&link_id).await?;
            Ok(json!({}))
        }
        Command::AnswerAlbumRequest { album_id, account, accept } => {
            host.session().await?.answer_album_request(&album_id, &account, accept).await?;
            Ok(json!({}))
        }
        Command::PeekAlbumLink { link } => {
            Ok(serde_json::to_value(host.session().await?.peek_album_link(&link).await?)?)
        }
        Command::AskForAlbum { link } => Ok(serde_json::to_value(host.session().await?.ask_for_album(&link).await?)?),
        Command::CancelAlbumAsk { album_id } => {
            host.session().await?.cancel_album_ask(&album_id).await?;
            Ok(json!({}))
        }
        Command::ShareGateway => Ok(json!({ "url": host.session().await?.gateway().await })),
        Command::SetShareGateway { url } => {
            host.session().await?.set_gateway(url.as_deref()).await?;
            Ok(json!({}))
        }
        Command::Storage { k, n } => {
            let extra = k.zip(n).map(|(k, n)| ursa_client::storage::Shape { k, n });
            Ok(serde_json::to_value(host.session().await?.storage(extra).await?)?)
        }
        Command::SetProtection { k, n } => {
            let shape = match (k, n) {
                (Some(k), Some(n)) => Some(ursa_client::storage::Shape { k, n }),
                (None, None) => None,
                _ => bail!("give both k and n, or neither"),
            };
            host.session().await?.set_protection(shape).await?;
            Ok(json!({}))
        }
        Command::Recode => {
            let s = host.session().await?;
            let o = out.clone();
            let r = s.recode(move |d, t| o.progress(d, t)).await?;
            Ok(json!({ "report": r }))
        }
        Command::Gc { grace_hours } => {
            let grace = grace_hours
                .map_or(ursa_client::gc::DEFAULT_GRACE, |h| std::time::Duration::from_secs_f64(h.max(0.0) * 3600.0));
            Ok(json!({ "report": host.session().await?.collect_garbage(grace).await? }))
        }
        Command::SetGive { bytes } => {
            host.session().await?.set_give(bytes).await?;
            Ok(json!({}))
        }
        Command::Repair => {
            let s = host.session().await?;
            let o = out.clone();
            let r = s.repair(move |d, t| o.progress(d as u64, t as u64)).await?;
            Ok(json!({ "report": r }))
        }
    }
}
