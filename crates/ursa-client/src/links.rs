//! Opening someone's share link in the app: what the web reader does, and more
//! (`docs/design.md`, "Opening a link in the app").
//!
//! The gateway checks the open exactly as it does a browser's (passphrase, expiry, uses). If the
//! link allows direct download, the app then asks the gateway for a pass and fetches the shards
//! from the nodes itself, in parallel, like its own files. Anything the nodes don't give comes
//! through the gateway instead, so a link that a browser can download, the app can.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use iroh::Endpoint;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{info, warn};
use ursa_core::ObjectId;
use ursa_core::manifest::ShardRef;
use ursa_core::share::{DirectAccess, ShareId, ShareManifest, ShareSecret, SharedFile};
use ursa_proto::{NodeClient, parse_addr};

use crate::objects::gather;
use crate::remote::{Imported, Piece, Source};
use crate::{Session, now_ms, short};

/// How long one node gets to answer a first dial. Short: the gateway is there to fall back on.
const DIAL: Duration = Duration::from_secs(8);
/// After the nodes could not give a chunk, how long the link's chunks come through the gateway
/// before the nodes are tried again.
const DIRECT_BACKOFF: Duration = Duration::from_secs(60);
/// A pass is renewed this long after it was issued: well inside its hour, and often enough that
/// the gateway's session, idle while the nodes do the work, does not end after 30 minutes.
const RENEW_AFTER: Duration = Duration::from_secs(15 * 60);
/// Largest answer read from a gateway (an open carries the sealed list of a link's files).
const MAX_ANSWER: usize = 64 << 20;

/// What opening a link gave.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LinkOpened {
    Open(LinkInfo),
    /// Ask for the passphrase and open again with it.
    NeedsPassphrase,
}

/// An open link, as the apps show it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkInfo {
    /// What the other link calls take, until [`Session::close_link`].
    pub link_id: String,
    pub name: String,
    pub bytes: u64,
    /// When the gateway stops serving this open.
    pub ends_ms: i64,
    pub files: Vec<LinkFile>,
}

/// A file someone else shared.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkFile {
    /// Its position, which names it in the other calls.
    pub index: u32,
    pub dir: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub created_ms: i64,
    pub modified_ms: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub has_thumb: bool,
    /// Whether the library already has a copy of it, as far as is known without looking inside.
    #[serde(default)]
    pub have: bool,
}

impl LinkFile {
    pub(crate) fn of(index: usize, f: &SharedFile) -> Self {
        Self {
            index: index as u32,
            dir: f.dir.clone(),
            name: f.name.clone(),
            size: f.size,
            mime: f.mime.clone(),
            created_ms: f.created_ms.unwrap_or(f.modified_ms),
            modified_ms: f.modified_ms,
            width: f.width,
            height: f.height,
            has_thumb: f.thumb.is_some(),
            have: false,
        }
    }
}

/// How much of an open link came from where, for the log and the tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkTraffic {
    pub direct_chunks: u64,
    pub gateway_chunks: u64,
}

/// A share link's parts: the gateway's address and the secret.
fn parse_link(url: &str) -> Result<(String, ShareSecret)> {
    const NOT: &str = "that is not an Ursa share link";
    let u = url::Url::parse(url.trim()).map_err(|_| anyhow!(NOT))?;
    let local = matches!(u.host_str(), Some("localhost" | "127.0.0.1"));
    if !(u.scheme() == "https" || (u.scheme() == "http" && local)) || !u.username().is_empty() || u.password().is_some()
    {
        bail!(NOT);
    }
    let secret =
        u.fragment().filter(|f| !f.is_empty()).context("this link is incomplete: copy all of it, # and after")?;
    let secret = ShareSecret::from_fragment(secret)
        .map_err(|_| anyhow!("this link is incomplete: copy all of it, # and after"))?;
    let path = u.path().trim_end_matches('/');
    Ok((format!("{}{path}", u.origin().ascii_serialization()), secret))
}

/// Whether direct download is on for a link.
enum Direct {
    Unasked,
    On(Arc<DirectAccess>, Instant),
    /// The link does not allow it, or its gateway is too old to.
    Never,
}

/// One node of a link's: its connection, and which pass was presented on it.
#[derive(Default)]
struct Slot {
    client: Option<(NodeClient, i64)>,
}

pub(crate) struct OpenLink {
    share: ShareId,
    gateway: String,
    http: reqwest::Client,
    /// Signs every request to the gateway; made for this open and never leaves here.
    key: SigningKey,
    token: std::sync::Mutex<String>,
    manifest: ShareManifest,
    /// Where each file's chunks start in the gateway's numbering, and its thumbnail's number.
    starts: Vec<usize>,
    thumbs: Vec<Option<usize>>,
    ends_ms: i64,
    direct: Mutex<Direct>,
    /// Until when chunks come through the gateway, after the nodes failed to give one.
    direct_off: std::sync::Mutex<Option<Instant>>,
    slots: Mutex<HashMap<String, Arc<Mutex<Slot>>>>,
    down: std::sync::Mutex<HashMap<String, Instant>>,
    direct_chunks: AtomicU64,
    gateway_chunks: AtomicU64,
}

fn why(status: StatusCode, body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| format!("the link's gateway answered {status}"))
}

/// An answer's status, rotated token and body, at most [`MAX_ANSWER`] of it.
async fn answer(mut r: reqwest::Response) -> Result<(StatusCode, Option<String>, Vec<u8>)> {
    let status = r.status();
    let token = r.headers().get("ursa-session-token").and_then(|v| v.to_str().ok()).map(str::to_string);
    let mut body = Vec::new();
    while let Some(b) = r.chunk().await? {
        if body.len() + b.len() > MAX_ANSWER {
            bail!("the link's gateway sent too much");
        }
        body.extend_from_slice(&b);
    }
    Ok((status, token, body))
}

impl OpenLink {
    /// Opens a link with the gateway. `Ok(None)`: it needs a passphrase, and none was given.
    async fn open(url: &str, passphrase: Option<&str>) -> Result<Option<Self>> {
        let (gateway, secret) = parse_link(url)?;
        let passphrase = passphrase.filter(|p| !p.is_empty()).map(str::to_string);
        let given = passphrase.is_some();
        // Argon2id at 64 MiB, with a passphrase: off the async threads.
        let keys = tokio::task::spawn_blocking(move || secret.keys(passphrase.as_deref()))
            .await?
            .map_err(|e| anyhow!("{e}"))?;
        let http = crate::shares::http_builder(Duration::from_secs(300))
            // A gateway answers for itself, and signed requests go only where they were sent.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("HTTP client")?;
        let reach = || format!("reach the link's gateway at {gateway}");

        let r = http.post(format!("{gateway}/s/{}/challenge", keys.id)).send().await.with_context(reach)?;
        let (status, _, body) = answer(r).await?;
        if !status.is_success() {
            bail!("{}", why(status, &body));
        }
        #[derive(Deserialize)]
        struct Challenge {
            nonce: String,
        }
        let c: Challenge = serde_json::from_slice(&body).context("that address is not a share gateway")?;
        let nonce = URL_SAFE_NO_PAD.decode(&c.nonce).context("that address is not a share gateway")?;

        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).expect("OS randomness");
        let key = SigningKey::from_bytes(&seed);
        let public = key.verifying_key().to_bytes();
        let req = serde_json::json!({
            "nonce": c.nonce,
            "session_key": URL_SAFE_NO_PAD.encode(public),
            "sig": URL_SAFE_NO_PAD.encode(keys.sign_open(&nonce, &public)),
        });
        let r = http
            .post(format!("{gateway}/s/{}/open", keys.id))
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&req)?)
            .send()
            .await
            .with_context(reach)?;
        let (status, _, body) = answer(r).await?;
        if status == StatusCode::FORBIDDEN {
            if given {
                bail!("that is not the link's passphrase");
            }
            return Ok(None);
        }
        if !status.is_success() {
            bail!("{}", why(status, &body));
        }
        #[derive(Deserialize)]
        struct Opened {
            token: String,
            manifest: String,
            ends_ms: i64,
        }
        let o: Opened = serde_json::from_slice(&body).context("the gateway's answer makes no sense")?;
        let sealed = URL_SAFE_NO_PAD.decode(&o.manifest).context("the gateway's answer makes no sense")?;
        let manifest = ShareManifest::open(&keys, &sealed).map_err(|e| anyhow!("the link's file list: {e}"))?;

        // As ShareManifest::chunk_order numbers them: every file's chunks, then the thumbnails.
        let mut n = 0;
        let mut take = |count: usize| {
            n += count;
            n - count
        };
        let starts = manifest.files.iter().map(|f| take(f.chunks.len())).collect();
        let thumbs = manifest.files.iter().map(|f| f.thumb.as_ref().map(|_| take(1))).collect();
        Ok(Some(Self {
            share: keys.id,
            gateway,
            http,
            key,
            token: std::sync::Mutex::new(o.token),
            manifest,
            starts,
            thumbs,
            ends_ms: o.ends_ms,
            direct: Mutex::new(Direct::Unasked),
            direct_off: std::sync::Mutex::new(None),
            slots: Mutex::new(HashMap::new()),
            down: std::sync::Mutex::new(HashMap::new()),
            direct_chunks: AtomicU64::new(0),
            gateway_chunks: AtomicU64::new(0),
        }))
    }

    fn info(&self) -> LinkInfo {
        LinkInfo {
            link_id: self.share.to_hex(),
            name: self.manifest.name.clone(),
            bytes: self.manifest.files.iter().map(|f| f.size).sum(),
            ends_ms: self.ends_ms,
            files: self.manifest.files.iter().enumerate().map(|(i, f)| LinkFile::of(i, f)).collect(),
        }
    }

    fn traffic(&self) -> LinkTraffic {
        LinkTraffic {
            direct_chunks: self.direct_chunks.load(Ordering::Relaxed),
            gateway_chunks: self.gateway_chunks.load(Ordering::Relaxed),
        }
    }

    /// A request in this open's session: the token, and a proof signed for exactly this request
    /// (DPoP, RFC 9449).
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Vec<u8>>) -> Result<(StatusCode, Vec<u8>)> {
        let url = format!("{}/s/{}/{path}", self.gateway, self.share);
        let token = self.token.lock().expect("token").clone();
        let part = |v: serde_json::Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(&v).expect("json"));
        let mut jti = [0u8; 16];
        getrandom::fill(&mut jti).expect("OS randomness");
        let x = URL_SAFE_NO_PAD.encode(self.key.verifying_key().to_bytes());
        let ath = URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()));
        let signing = format!(
            "{}.{}",
            part(serde_json::json!({"typ":"dpop+jwt","alg":"EdDSA","jwk":{"kty":"OKP","crv":"Ed25519","x":x}})),
            part(serde_json::json!({
                "jti": hex::encode(jti), "htm": method.as_str(), "htu": url, "iat": now_ms() / 1000, "ath": ath
            })),
        );
        let proof = format!("{signing}.{}", URL_SAFE_NO_PAD.encode(self.key.sign(signing.as_bytes()).to_bytes()));
        let mut req =
            self.http.request(method, &url).header("authorization", format!("DPoP {token}")).header("dpop", proof);
        if let Some(b) = body {
            req = req.header("content-type", "application/json").body(b);
        }
        let (status, rotated, body) = answer(req.send().await.context("reach the link's gateway")?).await?;
        if let Some(t) = rotated {
            *self.token.lock().expect("token") = t;
        }
        Ok((status, body))
    }

    /// The grants and a current pass for `endpoint`, if this link allows direct download.
    async fn access(&self, endpoint: &Endpoint) -> Option<Arc<DirectAccess>> {
        if self.direct_off.lock().expect("direct off").is_some_and(|t| t > Instant::now()) {
            return None;
        }
        let mut d = self.direct.lock().await;
        match &*d {
            Direct::Never => return None,
            Direct::On(a, at) if at.elapsed() < RENEW_AFTER => return Some(a.clone()),
            _ => {}
        }
        let ask = serde_json::json!({ "endpoint": endpoint.id().to_string() });
        let got = async {
            let (status, body) = self.call(reqwest::Method::POST, "direct", Some(serde_json::to_vec(&ask)?)).await?;
            // Not allowed for this link, or a gateway from before it existed: no use asking again.
            if status.is_client_error() && status != StatusCode::UNAUTHORIZED {
                return Ok(None);
            }
            if !status.is_success() {
                bail!("{}", why(status, &body));
            }
            let a: DirectAccess = serde_json::from_slice(&body)?;
            let order = self.manifest.chunk_order();
            if a.chunks.len() != order.len() || a.chunks.iter().zip(&order).any(|(x, y)| x.id != y.id) {
                bail!("the gateway's list of pieces does not match the link's");
            }
            Ok::<_, anyhow::Error>(Some(Arc::new(a)))
        }
        .await;
        match got {
            Ok(Some(a)) => {
                info!(share = %self.share.short(), nodes = a.grants.len(), "link: fetching from the nodes");
                *d = Direct::On(a.clone(), Instant::now());
                Some(a)
            }
            Ok(None) => {
                info!(share = %self.share.short(), "link: through the gateway only");
                *d = Direct::Never;
                None
            }
            Err(e) => {
                warn!(share = %self.share.short(), "link: no pass for the nodes: {e:#}");
                // The last pass may still have a while to run.
                match &*d {
                    Direct::On(a, _) if a.pass.expires_ms > now_ms() + 60_000 => Some(a.clone()),
                    _ => {
                        self.pause_direct();
                        None
                    }
                }
            }
        }
    }

    fn pause_direct(&self) {
        *self.direct_off.lock().expect("direct off") = Some(Instant::now() + DIRECT_BACKOFF);
    }

    fn is_down(&self, node: &str) -> bool {
        self.down.lock().expect("down").get(node).is_some_and(|t| t.elapsed() < DIRECT_BACKOFF)
    }

    /// A connection to one of the link's nodes, with the grant for it and the current pass presented.
    async fn node(&self, endpoint: &Endpoint, a: &DirectAccess, node: &str) -> Result<NodeClient> {
        let slot = self.slots.lock().await.entry(node.to_string()).or_default().clone();
        let mut slot = slot.lock().await;
        if self.is_down(node) {
            bail!("did not answer a moment ago");
        }
        if let Some((c, pass)) = &slot.client
            && !c.is_closed()
            && *pass == a.pass.issued_ms
        {
            return Ok(c.clone());
        }
        let grant =
            a.grants.iter().find(|g| g.body.node.eq_ignore_ascii_case(node)).context("no grant for that node")?;
        let r = tokio::time::timeout(DIAL, async {
            let c = match slot.client.take().filter(|(c, _)| !c.is_closed()) {
                Some((c, _)) => c,
                None => {
                    let known = a.nodes.iter().find(|n| n.id.eq_ignore_ascii_case(node));
                    let addr = parse_addr(known.and_then(|n| n.ticket.as_deref()).unwrap_or(node))?;
                    NodeClient::connect_anonymous(endpoint, addr).await?
                }
            };
            c.share_grant_direct(grant, &a.permit, &a.pass).await?;
            Ok::<_, anyhow::Error>(c)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("did not answer in time")));
        match r {
            Ok(c) => {
                slot.client = Some((c.clone(), a.pass.issued_ms));
                Ok(c)
            }
            Err(e) => {
                info!(node = %short(node), "link: node not usable: {e:#}");
                self.down.lock().expect("down").insert(node.to_string(), Instant::now());
                Err(e)
            }
        }
    }

    async fn via_nodes(&self, endpoint: &Endpoint, a: &DirectAccess, n: usize) -> Result<Vec<u8>> {
        let c = a.chunks.get(n).context("no such piece")?;
        gather(
            &c.id,
            &c.shards,
            |node| self.is_down(node),
            |s: &ShardRef| {
                let (node, id): (String, ObjectId) = (s.node.clone(), s.id);
                async move {
                    let client = self.node(endpoint, a, &node).await?;
                    client.get_shared(self.share, id).await
                }
            },
        )
        .await
    }

    async fn via_gateway(&self, n: usize) -> Result<Vec<u8>> {
        let mut last = anyhow!("not tried");
        for wait in [0, 1, 3] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            match self.call(reqwest::Method::GET, &format!("c/{n}"), None).await {
                Ok((s, body)) if s.is_success() => return Ok(body),
                // The nodes were out of reach just now; anything else is the gateway's last word.
                Ok((s, body)) if s.is_server_error() => last = anyhow!("{}", why(s, &body)),
                Ok((s, body)) => bail!("{}", why(s, &body)),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// The `n`th sealed chunk, from the nodes if they will and else the gateway.
    async fn chunk(&self, endpoint: &Endpoint, n: usize) -> Result<Vec<u8>> {
        if let Some(a) = self.access(endpoint).await {
            match self.via_nodes(endpoint, &a, n).await {
                Ok(b) => {
                    self.direct_chunks.fetch_add(1, Ordering::Relaxed);
                    return Ok(b);
                }
                Err(e) => {
                    warn!(share = %self.share.short(), "link: from the gateway instead: {e:#}");
                    self.pause_direct();
                }
            }
        }
        let b = self.via_gateway(n).await?;
        self.gateway_chunks.fetch_add(1, Ordering::Relaxed);
        Ok(b)
    }
}

impl Source for OpenLink {
    fn files(&self) -> &[SharedFile] {
        &self.manifest.files
    }

    async fn sealed(&self, s: &Session, file: usize, piece: Piece) -> Result<Vec<u8>> {
        let n = match piece {
            Piece::Chunk(i) => self.starts.get(file).map(|n| n + i),
            Piece::Thumb => self.thumbs.get(file).copied().flatten(),
        };
        self.chunk(s.device.endpoint(), n.context("no such piece")?).await
    }
}

impl Session {
    /// Opens a share link (this spends one of its uses). It stays open, for the calls below,
    /// until [`Session::close_link`].
    pub async fn open_link(&self, url: &str, passphrase: Option<&str>) -> Result<LinkOpened> {
        let Some(link) = OpenLink::open(url, passphrase).await? else { return Ok(LinkOpened::NeedsPassphrase) };
        let mut info = link.info();
        let copied = self.copied().await.unwrap_or_default();
        for (f, shared) in info.files.iter_mut().zip(&link.manifest.files) {
            f.have = shared.mark().is_some_and(|m| copied.contains(&m));
        }
        info!(share = %link.share.short(), files = info.files.len(), bytes = info.bytes, "link opened");
        self.links.lock().expect("links").insert(info.link_id.clone(), Arc::new(link));
        Ok(LinkOpened::Open(info))
    }

    fn link(&self, id: &str) -> Result<Arc<OpenLink>> {
        self.links.lock().expect("links").get(id).cloned().context("open the link again")
    }

    pub fn close_link(&self, id: &str) {
        self.links.lock().expect("links").remove(id);
    }

    pub fn link_traffic(&self, id: &str) -> Result<LinkTraffic> {
        Ok(self.link(id)?.traffic())
    }

    pub async fn link_thumb(&self, id: &str, file: u32) -> Result<PathBuf> {
        self.remote_thumb(&*self.link(id)?, file as usize).await
    }

    /// Saves files from an open link (by index; none: all of them) into a folder on this device.
    pub async fn download_link(
        &self,
        id: &str,
        files: &[u32],
        out_dir: &Path,
        progress: impl Fn(u64, u64) + Sync,
    ) -> Result<Vec<PathBuf>> {
        let link = self.link(id)?;
        let which: Vec<usize> = files.iter().map(|i| *i as usize).collect();
        let started = Instant::now();
        let r = self.save_remote(&*link, &which, out_dir, progress).await;
        let t = link.traffic();
        info!(ok = r.is_ok(), ms = started.elapsed().as_millis() as u64, ?t, "link download");
        r
    }

    /// Copies files from an open link (by index; none: all of them) into this account's library,
    /// in `dir` (`None`: the root). Those it already has are not added again.
    pub async fn import_link(
        &self,
        id: &str,
        files: &[u32],
        dir: Option<String>,
        progress: impl Fn(u64, u64) + Sync,
    ) -> Result<Imported> {
        let link = self.link(id)?;
        let which: Vec<usize> = files.iter().map(|i| *i as usize).collect();
        let started = Instant::now();
        let r = self.import_remote(&*link, &which, dir, progress).await;
        let t = link.traffic();
        info!(ok = r.is_ok(), ms = started.elapsed().as_millis() as u64, ?t, "link import");
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_parse_and_others_do_not() {
        let s = ShareSecret::generate();
        let f = s.to_fragment();
        let (g, back) = parse_link(&format!(" https://Share.Example/#{f}\n")).unwrap();
        assert_eq!((g.as_str(), back.id()), ("https://share.example", s.id()));
        assert_eq!(parse_link(&format!("https://x.example/ursa/#{f}")).unwrap().0, "https://x.example/ursa");
        assert_eq!(parse_link(&format!("http://localhost:8080/#{f}")).unwrap().0, "http://localhost:8080");
        for bad in [
            format!("http://share.example/#{f}"),
            format!("https://me:pw@share.example/#{f}"),
            format!("file:///etc/passwd#{f}"),
            "https://share.example/".into(),
            "https://share.example/#short".into(),
            "hello".into(),
        ] {
            assert!(parse_link(&bad).is_err(), "{bad}");
        }
    }
}
