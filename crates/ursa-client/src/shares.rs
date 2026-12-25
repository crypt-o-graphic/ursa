//! Share links: files and folders opened in a browser by someone with no account
//! (`docs/design.md`, "Links for people without Ursa").
//!
//! Making a link: tell the account's home nodes the share is live, sign one grant per node that
//! holds its shards (for the gateway's endpoint, naming the home nodes to check with), seal the
//! share manifest, register all of it with the gateway, and keep a [`ShareRecord`] in the head so
//! every device can list, copy and stop it. Stopping one undoes each step in turn.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use ursa_core::ObjectId;
use ursa_core::head::{NodeRef, ShareRecord};
use ursa_core::manifest::{FileManifest, StoredRef};
use ursa_core::share::{
    DirectPermit, GrantBody, MAX_GRANT_HOMES, MAX_GRANT_IDS, MAX_GRANT_MS, MAX_SHARE_CHUNKS, RegistrationBody,
    ShareGrant, ShareId, ShareManifest, ShareRegistration, ShareSecret, ShareStop, SharedFile,
};

use crate::{Session, now_ms};

/// The gateway this build makes links with, unless the device is configured with another: set at
/// compile time from `URSA_DEFAULT_GATEWAY`, as the relay token is.
pub const DEFAULT_GATEWAY: Option<&str> = option_env!("URSA_DEFAULT_GATEWAY");
/// The longest a link may last: a grant's longest life, so the gateway serves it to the end.
pub const MAX_LINK_MS: i64 = MAX_GRANT_MS;
/// Each node may serve this many times the share's bytes it holds: resumes and retries fit,
/// repeat downloads don't (`docs/design.md`, "Friends' uplinks are not a free CDN").
const NODE_BUDGET_FACTOR: u64 = 2;
/// Links forgotten from the head this long after they expired.
const KEEP_EXPIRED_MS: i64 = 7 * 24 * 3600 * 1000;

/// What to share, and how.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareOptions {
    /// Files by id, each at the top of the link.
    #[serde(default)]
    pub files: Vec<String>,
    /// Folders by id, each with everything in it, under its own name.
    #[serde(default)]
    pub folders: Vec<String>,
    /// Albums by id: this account's own files in each, at the top of the link.
    #[serde(default)]
    pub albums: Vec<String>,
    /// What the link is called; empty: from what it holds.
    #[serde(default)]
    pub name: String,
    /// How long it lasts, at most [`MAX_LINK_MS`].
    pub expires_in_ms: i64,
    /// How many times it may be opened; `None`: until it expires.
    #[serde(default)]
    pub uses: Option<u32>,
    #[serde(default)]
    pub passphrase: Option<String>,
    /// Serve it through the gateway only. Otherwise an Ursa app that opens it downloads from the
    /// nodes themselves, which is faster and shows that person this account's id and its nodes.
    #[serde(default)]
    pub gateway_only: bool,
}

/// A link as the apps list it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareLink {
    /// The share id, hex: what [`Session::stop_share`] takes.
    pub id: String,
    /// The link to send: the gateway's page with the secret in the fragment.
    pub url: String,
    pub name: String,
    pub created_ms: i64,
    pub expires_ms: i64,
    pub uses: Option<u32>,
    pub passphrase: bool,
    /// Whether an Ursa app may download it from the nodes themselves.
    #[serde(default)]
    pub direct: bool,
    pub files: u32,
    pub bytes: u64,
    pub made_on: String,
    pub expired: bool,
}

impl ShareLink {
    fn of(r: &ShareRecord, now: i64) -> Result<Self> {
        let secret = ShareSecret::from_fragment(&r.secret).map_err(|e| anyhow!("{e}"))?;
        Ok(Self {
            id: secret.id().to_hex(),
            url: link_url(&r.gateway, &secret),
            name: r.name.clone(),
            created_ms: r.created_ms,
            expires_ms: r.expires_ms,
            uses: r.uses,
            passphrase: r.passphrase,
            direct: r.direct,
            files: r.files,
            bytes: r.bytes,
            made_on: r.made_on.clone(),
            expired: r.expires_ms <= now,
        })
    }
}

/// How the stop went: the link is gone from the account either way; these say who else heard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StopReport {
    /// Whether the gateway stopped serving it (immediate).
    pub gateway: bool,
    /// Home nodes that recorded the stop: every node holding its shards refuses within a minute.
    pub home_nodes: usize,
    /// Other nodes told directly (they refuse at once).
    pub nodes: usize,
}

fn link_url(gateway: &str, secret: &ShareSecret) -> String {
    format!("{}/#{}", gateway.trim().trim_end_matches('/'), secret.to_fragment())
}

/// An HTTPS client with its own roots, as telemetry's: the platform verifier needs a JNI context
/// on Android that the core does not have.
pub(crate) fn http_builder(timeout: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .tls_certs_only(
            webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().filter_map(|c| reqwest::Certificate::from_der(c).ok()),
        )
        .timeout(timeout)
}

fn http() -> Result<reqwest::Client> {
    http_builder(Duration::from_secs(30)).build().context("HTTP client")
}

async fn post_json<T: Serialize>(client: &reqwest::Client, url: &str, body: &T) -> Result<reqwest::Response> {
    let r = client
        .post(url)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(body)?)
        .send()
        .await
        .with_context(|| format!("reach {url}"))?;
    if r.status().is_success() {
        return Ok(r);
    }
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    let why = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or(text);
    bail!("the gateway refused ({status}): {why}")
}

/// The gateway's iroh endpoint id, which grants name as their audience.
async fn gateway_endpoint(client: &reqwest::Client, gateway: &str) -> Result<String> {
    let info: serde_json::Value = client
        .get(format!("{gateway}/api/gateway"))
        .send()
        .await
        .with_context(|| format!("reach the share gateway at {gateway}"))?
        .error_for_status()
        .with_context(|| format!("{gateway} is not a share gateway"))?
        .json()
        .await
        .with_context(|| format!("{gateway} is not a share gateway"))?;
    info.get("endpoint_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{gateway} did not say its endpoint id"))
}

/// A node without what the account calls it: names like "Mum's NAS" are nobody else's business.
pub(crate) fn unlabelled(n: &NodeRef) -> NodeRef {
    NodeRef { label: String::new(), ..n.clone() }
}

/// A file going into a link: where it sits in the link, and its manifest.
struct Picked {
    dir: String,
    name: String,
    manifest: FileManifest,
}

impl Session {
    /// The gateway new links are made with: the account's setting, else this build's default.
    pub async fn gateway(&self) -> Option<String> {
        self.state()
            .await
            .share_gateway
            .as_deref()
            .or(DEFAULT_GATEWAY)
            .map(|g| g.trim().trim_end_matches('/').to_string())
            .filter(|g| !g.is_empty())
    }

    /// Sets the account's gateway for new links (`None`: back to the built-in one). Checks it
    /// answers as a gateway first. Links already made keep the gateway they were made with.
    pub async fn set_gateway(&self, url: Option<&str>) -> Result<()> {
        let url = url.map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty());
        if let Some(u) = &url {
            if !u.starts_with("https://") && !u.starts_with("http://localhost") {
                bail!("a gateway is an https:// address");
            }
            gateway_endpoint(&http()?, u).await?;
        }
        self.update(move |s| s.share_gateway = url.clone()).await?;
        Ok(())
    }

    /// The account's links, newest first.
    pub async fn shares(&self) -> Vec<ShareLink> {
        let now = now_ms();
        let mut out: Vec<ShareLink> = self
            .state()
            .await
            .shares
            .iter()
            .filter_map(|r| ShareLink::of(r, now).map_err(|e| warn!("a share record that does not parse: {e:#}")).ok())
            .collect();
        out.sort_by_key(|l| std::cmp::Reverse(l.created_ms));
        out
    }

    /// Makes a link to files and folders and registers it with the gateway.
    pub async fn share(&self, opts: ShareOptions) -> Result<ShareLink> {
        let gateway = self.gateway().await.ok_or_else(|| anyhow!("no share gateway is set up for this account"))?;
        let now = now_ms();
        if opts.expires_in_ms <= 0 || opts.expires_in_ms > MAX_LINK_MS {
            bail!("a link lasts between a moment and {} days", MAX_LINK_MS / (24 * 3600 * 1000));
        }
        if opts.uses == Some(0) {
            bail!("a link must allow at least one open");
        }
        let passphrase = opts.passphrase.as_deref().map(str::trim).filter(|p| !p.is_empty());
        let expires_ms = now + opts.expires_in_ms;
        let state = self.state().await;
        let homes: Vec<NodeRef> = state.home_nodes.iter().take(MAX_GRANT_HOMES).map(unlabelled).collect();
        if homes.is_empty() {
            bail!("the account has no home node to answer for the link");
        }

        // What goes in, and where everything is.
        let picked = self.pick(&opts).await?;
        let mut files = Vec::with_capacity(picked.len());
        let mut stored: HashMap<ObjectId, StoredRef> = HashMap::new();
        for p in &picked {
            for c in p.manifest.chunks.iter().chain(p.manifest.thumb.iter()) {
                let shards = c.shards.clone().ok_or_else(|| {
                    anyhow!("{} is stored the old way (whole, on the home node); repair the library first", p.name)
                })?;
                stored.insert(c.id, StoredRef { id: c.id, shards });
            }
            let mut f = SharedFile::from_manifest(&p.manifest, p.dir.clone());
            f.name = p.name.clone();
            files.push(f);
        }
        let bytes: u64 = picked.iter().map(|p| p.manifest.size).sum();
        let name = match opts.name.trim() {
            "" => default_name(&picked, &opts),
            n => n.to_string(),
        };
        let manifest = ShareManifest::new(name.clone(), now, files);
        let chunks: Vec<StoredRef> = manifest.chunk_order().iter().map(|c| stored[&c.id].clone()).collect();
        if chunks.len() > MAX_SHARE_CHUNKS {
            bail!("a link covers at most {MAX_SHARE_CHUNKS} chunks (about 400 GB)");
        }

        // Which node holds what, and how much.
        let mut per_node: BTreeMap<String, (Vec<ObjectId>, u64)> = BTreeMap::new();
        for c in &chunks {
            let shard_len = c.shards.sealed_len.div_ceil(c.shards.code.k as u64);
            for s in &c.shards.shards {
                let e = per_node.entry(s.node.clone()).or_default();
                if !e.0.contains(&s.id) {
                    e.0.push(s.id);
                    e.1 += shard_len;
                }
            }
        }
        if let Some((node, _)) = per_node.iter().find(|(_, (ids, _))| ids.len() > MAX_GRANT_IDS) {
            bail!("too many of the link's pieces are on node {}; share fewer files at once", crate::short(node));
        }
        let pool = state.pool();
        let nodes: Vec<NodeRef> = per_node
            .keys()
            .map(|id| {
                pool.iter().find(|n| n.id.eq_ignore_ascii_case(id)).map(unlabelled).unwrap_or_else(|| NodeRef {
                    id: id.clone(),
                    ticket: None,
                    label: String::new(),
                })
            })
            .collect();

        let client = http()?;
        let audience = gateway_endpoint(&client, &gateway).await?;

        let secret = ShareSecret::generate();
        let keys = match passphrase {
            Some(p) => {
                let s = secret.clone();
                let p = p.to_string();
                // Argon2id at 64 MiB: off the async threads.
                tokio::task::spawn_blocking(move || s.keys(Some(&p))).await?.map_err(|e| anyhow!("{e}"))?
            }
            None => secret.keys(None).map_err(|e| anyhow!("{e}"))?,
        };

        // The home nodes first: a node asked before they know would refuse.
        let mut told = 0;
        for h in &homes {
            match self.node(h).await {
                Ok(c) => match c.share_live(keys.id, expires_ms).await {
                    Ok(()) => told += 1,
                    Err(e) => warn!(node = %crate::short(&h.id), "tell a home node about a link: {e:#}"),
                },
                Err(e) => warn!(node = %crate::short(&h.id), "reach a home node: {e:#}"),
            }
        }
        if told == 0 {
            bail!("no home node could be reached to answer for the link");
        }

        let grants: Vec<ShareGrant> = per_node
            .iter()
            .map(|(node, (ids, len))| {
                ShareGrant::issue(
                    &self.account,
                    GrantBody {
                        v: 0,
                        share: keys.id,
                        account: self.account.public().clone(),
                        node: node.clone(),
                        audience: audience.clone(),
                        home: homes.clone(),
                        not_before_ms: now - 60_000,
                        expires_ms,
                        ids: ids.clone(),
                        max_bytes: len.saturating_mul(NODE_BUDGET_FACTOR).max(1 << 20),
                    },
                )
            })
            .collect();
        let mut registration = ShareRegistration::issue(
            &self.account,
            RegistrationBody {
                v: 0,
                share: keys.id,
                account: self.account.public().clone(),
                access_public: keys.access_public(),
                sealed_manifest: manifest.seal(&keys),
                expires_ms,
                uses: opts.uses,
                chunks,
                nodes,
                grants,
            },
        );
        if !opts.gateway_only {
            registration.direct = Some(DirectPermit::issue(&self.account, keys.id, &audience, expires_ms));
        }
        post_json(&client, &format!("{gateway}/api/shares"), &registration).await?;

        let record = ShareRecord {
            secret: secret.to_fragment(),
            gateway: gateway.clone(),
            name,
            created_ms: now,
            expires_ms,
            uses: opts.uses,
            passphrase: passphrase.is_some(),
            direct: !opts.gateway_only,
            files: picked.len() as u32,
            bytes,
            made_on: self.device_name.clone(),
        };
        let kept = record.clone();
        self.update(move |s| {
            s.shares.retain(|r| r.expires_ms + KEEP_EXPIRED_MS > now);
            s.shares.push(kept.clone());
        })
        .await
        .context("the link works, but saving it to the account failed")?;
        info!(share = %keys.id.short(), files = picked.len(), bytes, "link made");
        ShareLink::of(&record, now)
    }

    /// Stops a link: the gateway at once, then its home nodes (every node within a minute) and
    /// the nodes holding its shards (at once), and forgets it. Fails only if nobody could be told.
    pub async fn stop_share(&self, id: &str) -> Result<StopReport> {
        let share: ShareId = id.parse().map_err(|e| anyhow!("not a share id: {e}"))?;
        let state = self.state().await;
        let record =
            state.shares.iter().find(|r| ShareSecret::from_fragment(&r.secret).is_ok_and(|s| s.id() == share)).cloned();
        let mut report = StopReport::default();

        if let Some(r) = &record {
            let stop = ShareStop::issue(&self.account, share, now_ms());
            let url = format!("{}/api/shares/{}/stop", r.gateway.trim_end_matches('/'), share.to_hex());
            match http() {
                Ok(c) => match post_json(&c, &url, &stop).await {
                    Ok(_) => report.gateway = true,
                    Err(e) => warn!(share = %share.short(), "stop a link at the gateway: {e:#}"),
                },
                Err(e) => warn!("{e:#}"),
            }
        }
        // Every node the account stores on: the home nodes answer for the link, and the others
        // may hold its shards (which ones is only in the gateway's registration).
        for (i, n) in state.pool().iter().enumerate() {
            let home = i < state.home_nodes.len();
            let res = async { self.node(n).await?.revoke_share(share).await }.await;
            match res {
                Ok(()) if home => report.home_nodes += 1,
                Ok(()) => report.nodes += 1,
                Err(e) => warn!(node = %crate::short(&n.id), "stop a link on a node: {e:#}"),
            }
        }
        if !report.gateway && report.home_nodes == 0 {
            bail!("neither the gateway nor any home node could be reached; the link still works");
        }
        self.update(move |s| {
            s.shares.retain(|r| !ShareSecret::from_fragment(&r.secret).is_ok_and(|x| x.id() == share));
        })
        .await?;
        info!(share = %share.short(), gateway = report.gateway, home = report.home_nodes, "link stopped");
        Ok(report)
    }

    /// The files a link takes: each loose file at the top, each folder's files under its name.
    async fn pick(&self, opts: &ShareOptions) -> Result<Vec<Picked>> {
        if opts.files.is_empty() && opts.folders.is_empty() && opts.albums.is_empty() {
            bail!("nothing to share");
        }
        let tree = self.tree().await?;
        let mut loose = opts.files.clone();
        if !opts.albums.is_empty() {
            let idx = self.index().await?;
            for a in &opts.albums {
                loose.extend(idx.album_files(a).into_iter().map(|(f, _)| f.to_hex()));
            }
        }
        let by_id: HashMap<&str, &crate::Item> = tree.files.iter().map(|f| (f.file_id.as_str(), f)).collect();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for id in &loose {
            let item = by_id.get(id.as_str()).ok_or_else(|| anyhow!("no file {}", crate::short(id)))?;
            if seen.insert(id.clone()) {
                out.push(Picked {
                    dir: String::new(),
                    name: item.name.clone(),
                    manifest: self.file_manifest(id).await?,
                });
            }
        }
        for fid in &opts.folders {
            let folder = tree.folders.iter().find(|f| &f.id == fid).ok_or_else(|| anyhow!("no folder {fid}"))?;
            // Paths inside the link start at the folder's own name.
            let base = folder.path.rsplit_once('/').map_or("", |(parent, _)| parent);
            let inside = |path: &str| path == folder.path || path.starts_with(&format!("{}/", folder.path));
            for item in tree.files.iter().filter(|f| inside(&f.path)) {
                if seen.insert(item.file_id.clone()) {
                    let dir = item.path.strip_prefix(base).unwrap_or(&item.path).trim_start_matches('/').to_string();
                    out.push(Picked {
                        dir,
                        name: item.name.clone(),
                        manifest: self.file_manifest(&item.file_id).await?,
                    });
                }
            }
        }
        if out.is_empty() {
            bail!("there is nothing in there to share");
        }
        Ok(out)
    }
}

fn default_name(picked: &[Picked], opts: &ShareOptions) -> String {
    match (picked, opts.folders.len()) {
        ([one], 0) => one.name.clone(),
        (_, 1) if opts.files.is_empty() => {
            picked[0].dir.split('/').next().filter(|d| !d.is_empty()).unwrap_or("Shared files").to_string()
        }
        (many, _) => format!("{} files", many.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_puts_the_secret_in_the_fragment() {
        let s = ShareSecret::generate();
        let url = link_url("https://share.example/ ", &s);
        assert_eq!(url, format!("https://share.example/#{}", s.to_fragment()));
        let frag = url.split_once('#').unwrap().1;
        assert_eq!(ShareSecret::from_fragment(frag).unwrap().id(), s.id());
    }
}
