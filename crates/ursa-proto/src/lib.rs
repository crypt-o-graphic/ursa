//! The protocol between Ursa devices and nodes over iroh: `ursa/node/2`.
//!
//! One bidirectional QUIC stream per request. Each side sends a length-prefixed JSON header
//! (`u32` big-endian length, then JSON); a `put` is followed by exactly `len` bytes of object,
//! and a successful `get` response by exactly `len` bytes. Streams are read to an exact length,
//! never "to the end".
//!
//! **Accounts, not devices.** The first request on a connection is `auth` with the device's
//! certificate; the node checks it is signed by the account and names this connection's own
//! endpoint id, and from then on serves that account. Nodes know accounts as
//!
//! - **owners**, who claimed the node with its claim code and may grant others space, and
//! - **granted** accounts (friends), with a byte quota.
//!
//! Objects live in a per-account namespace, named by their BLAKE3 hash and checked on every
//! `put`. Each account also has one **head**, stored with compare-and-set on its sequence number.
//!
//! **Share links.** A connection that never authenticates (the share gateway) may present
//! `share_grant`s and then `get_shared` the objects they name, and nothing else. A grant is
//! signed by the account, names this node and the connection's own endpoint id, expires, and
//! caps the bytes served under its share. `revoke_share` (an authenticated account) stops one
//! of the account's shares here whatever grants exist. Where the account allows it, an Ursa app
//! the gateway let in presents the same grants itself (`share_grant_direct`).
//!
//! **Shared albums.** Each person's part of an album is a feed, kept on their own home nodes and
//! read by the accounts it names (`album_put`, `album_get`, `album_end`). The owner leaves each
//! person the album's key on its home nodes (`album_offer`, `album_offers`). An authenticated
//! reader presents the grants a feed carries (`album_grant`) to the nodes holding its pieces, and
//! fetches them with `get_shared`.
//!
//! **Is a share still live?** An owner tells its home nodes with `share_live`. A node serving a
//! share asks one of the home nodes its grant names with `share_status` (no `auth`), and keeps
//! the answer for a minute: revocation reaches every node through the home nodes.

use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr};
use serde::{Deserialize, Serialize};
use ursa_core::ObjectId;
use ursa_core::account::{AccountId, DeviceCert};
use ursa_core::albums::{AlbumDoor, AlbumFeed, AlbumGrant, AlbumKnock, AlbumOffer};
use ursa_core::head::Head;
use ursa_core::share::{DirectPass, DirectPermit, ShareGrant, ShareId};

pub mod link;
pub mod relays;

pub const ALPN: &[u8] = b"ursa/node/2";
/// Headers are small (a head with its keys is ~10 KB); this bounds what a peer can make us
/// allocate before we have checked anything.
pub const MAX_HEADER: usize = 1 << 20;
/// The largest object a node accepts: a coded shard of a 4 MiB chunk, a manifest, an index.
pub const MAX_OBJECT: u64 = 32 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Auth {
        cert: Box<DeviceCert>,
    },
    Info,
    Claim {
        code: String,
    },
    Grant {
        account: AccountId,
        quota_bytes: u64,
    },
    Revoke {
        account: AccountId,
    },
    Put {
        id: ObjectId,
        len: u64,
    },
    Get {
        id: ObjectId,
    },
    Has {
        ids: Vec<ObjectId>,
    },
    /// Deletes objects. With `older_than_ms`, only those last stored before then: an object
    /// someone has put (or put again) since is kept, so a sweep cannot race a writer.
    Delete {
        ids: Vec<ObjectId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        older_than_ms: Option<i64>,
    },
    /// The account's objects in id order, starting after `after`, at most `limit`.
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<ObjectId>,
        limit: u32,
    },
    HeadGet,
    /// Stores `head` if the node's current head for the account has `expected_seq` (or there is
    /// none and `expected_seq` is `None`), and `head.seq` is greater.
    HeadPut {
        head: Box<Head>,
        expected_seq: Option<u64>,
    },
    /// Presents a share grant for the rest of this connection. Needs no `auth`.
    ShareGrant {
        grant: Box<ShareGrant>,
    },
    /// A grant presented by an app the grant's gateway let in, rather than by the gateway: the
    /// account's permit for that, and the gateway's pass naming this connection's endpoint.
    /// Needs no `auth`. A node from before direct download refuses it as unknown.
    ShareGrantDirect {
        grant: Box<ShareGrant>,
        permit: Box<DirectPermit>,
        pass: DirectPass,
    },
    /// An object named by a grant presented on this connection. Needs no `auth`.
    GetShared {
        share: ShareId,
        id: ObjectId,
    },
    /// Stops one of the authenticated account's shares on this node.
    RevokeShare {
        share: ShareId,
    },
    /// An owner's share is live until `until_ms`: this node, one of the account's home nodes,
    /// answers `share_status` for it.
    ShareLive {
        share: ShareId,
        until_ms: i64,
    },
    /// Publishes the caller's feed in a shared album on this home node; `len` bytes of sealed
    /// body follow. Replaces an older one with the same id. Owners only.
    AlbumPut {
        feed: Box<AlbumFeed>,
        len: u64,
    },
    /// An account's feed, for the accounts it names as readers (and its own). The sealed body
    /// follows, unless its `seq` is `have`.
    AlbumGet {
        account: AccountId,
        id: ShareId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        have: Option<i64>,
    },
    /// Deletes one of the caller's feeds here and stops everything granted under it.
    AlbumEnd {
        id: ShareId,
    },
    /// Replaces the caller's offers of one album (none: it is not shared any more). Owners only.
    AlbumOffer {
        album: String,
        offers: Vec<AlbumOffer>,
    },
    /// The offers waiting here for the caller's account.
    AlbumOffers,
    /// Presents an album grant for the rest of this connection; then `get_shared` its objects.
    AlbumGrant {
        grant: Box<AlbumGrant>,
    },
    /// The certificate of an account granted space here, as one of its devices last showed it:
    /// how the node's owner learns a friend's keys, to seal something to them. Owners only.
    AccountCert {
        account: AccountId,
    },
    /// Replaces the doors open here for the caller's album invite links, and answers with who is
    /// waiting at them ([`Response::knocks`]). Knocks at doors no longer open are dropped. Owners
    /// only.
    AlbumDoors {
        doors: Vec<AlbumDoor>,
    },
    /// Asks to be let in to an album of `owner`'s, from an invite link: for any account, at a
    /// door that is open. Asking again replaces the last time.
    AlbumKnock {
        owner: AccountId,
        door: ShareId,
        #[serde(with = "ursa_core::account::b64")]
        sealed: Vec<u8>,
    },
    /// The caller has dealt with a knock: it is dropped. With the account's certificate, that is
    /// kept, as a friend's is ([`Request::AccountCert`]). Owners only.
    AlbumAnswered {
        door: ShareId,
        account: AccountId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cert: Option<Box<DeviceCert>>,
    },
    /// Whether one of an account's shares is live, asked of its home node by a node serving it.
    /// Needs no `auth`. Answered in [`Response::live`].
    ShareStatus {
        account: AccountId,
        share: ShareId,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Why a `head_put` lost: the node's current head, so the caller can merge and retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<Box<Head>>,
    /// For `get`: the length of the object that follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub len: Option<u64>,
    /// For `has`, in request order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub have: Vec<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<NodeInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<Box<Head>>,
    /// For `list`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<StoredObject>,
    /// For `delete`: how many were deleted, and their bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freed: Option<u64>,
    /// For `album_get`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed: Option<Box<AlbumFeed>>,
    /// For `album_offers`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offers: Vec<AlbumOffer>,
    /// For `album_doors`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub knocks: Vec<AlbumKnock>,
    /// For `account_cert`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert: Option<Box<DeviceCert>>,
    /// For `share_status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
}

/// An object as a node lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredObject {
    pub id: ObjectId,
    pub len: u64,
    /// When it was last put, ms since the Unix epoch.
    pub stored_ms: i64,
}

/// Most objects a `list` answers with at once (keeps the header well under [`MAX_HEADER`]).
pub const LIST_PAGE: u32 = 4000;

impl Response {
    pub fn ok() -> Self {
        Self { ok: true, ..Default::default() }
    }

    pub fn err(e: impl std::fmt::Display) -> Self {
        Self { ok: false, error: Some(e.to_string()), ..Default::default() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeInfo {
    pub version: String,
    /// Where the node keeps objects: `disk` or `s3`.
    pub backend: String,
    pub node_id: String,
    pub claimed: bool,
    /// The caller's standing with this node.
    pub role: Role,
    /// Bytes the caller's account stores here, and its quota (`None`: unlimited, owners).
    pub used_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_bytes: Option<u64>,
    /// Owners only: every account granted space, with use and quota.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<GrantInfo>,
    /// Fraction of the last 30 days (or since it first ran) the node was up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_30d: Option<f64>,
    /// Owners only: the space for planning, the disk's size and free space, capped by the node's
    /// configured capacity (or that capacity alone, for a bucket).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_free_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    None,
    Owner,
    Granted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrantInfo {
    pub account: AccountId,
    pub quota_bytes: u64,
    pub used_bytes: u64,
}

pub async fn write_header<T: Serialize>(send: &mut SendStream, value: &T) -> Result<()> {
    let json = serde_json::to_vec(value)?;
    send.write_all(&(json.len() as u32).to_be_bytes()).await?;
    send.write_all(&json).await?;
    Ok(())
}

pub async fn read_header<T: for<'de> Deserialize<'de>>(recv: &mut RecvStream) -> Result<T> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.context("read header length")?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_HEADER {
        bail!("header of {len} bytes exceeds {MAX_HEADER}");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.context("read header")?;
    Ok(serde_json::from_slice(&buf)?)
}

pub async fn read_body(recv: &mut RecvStream, len: u64) -> Result<Vec<u8>> {
    if len > MAX_OBJECT {
        bail!("object of {len} bytes exceeds {MAX_OBJECT}");
    }
    let mut buf = vec![0u8; len as usize];
    recv.read_exact(&mut buf).await.context("read object")?;
    Ok(buf)
}

// ---------------------------------------------------------------------------------------------
// Claim links and addresses

/// What a node prints for its owner: `ursa-claim:<code>@<endpoint ticket>`.
#[derive(Debug, Clone)]
pub struct ClaimLink {
    pub code: String,
    pub addr: EndpointAddr,
}

impl ClaimLink {
    pub fn new(code: String, addr: EndpointAddr) -> Self {
        Self { code, addr }
    }
}

impl std::fmt::Display for ClaimLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ursa-claim:{}@{}", self.code, ticket_of(&self.addr))
    }
}

impl FromStr for ClaimLink {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let rest = s.trim().strip_prefix("ursa-claim:").ok_or_else(|| anyhow!("not an ursa-claim: link"))?;
        let (code, ticket) = rest.split_once('@').ok_or_else(|| anyhow!("claim link has no ticket"))?;
        Ok(Self { code: code.to_string(), addr: parse_addr(ticket)? })
    }
}

/// An endpoint ticket, or a bare endpoint id (found through discovery).
pub fn parse_addr(s: &str) -> Result<EndpointAddr> {
    let s = s.trim();
    if let Ok(t) = s.parse::<iroh_tickets::endpoint::EndpointTicket>() {
        return Ok(t.endpoint_addr().clone());
    }
    let id: iroh::EndpointId = s.parse().map_err(|e| anyhow!("not a ticket or endpoint id: {e}"))?;
    Ok(EndpointAddr::new(id))
}

pub fn ticket_of(addr: &EndpointAddr) -> String {
    iroh_tickets::endpoint::EndpointTicket::new(addr.clone()).to_string()
}

// ---------------------------------------------------------------------------------------------
// Client

/// An authenticated connection to one node, on behalf of one account.
#[derive(Clone)]
pub struct NodeClient {
    conn: Connection,
}

/// Outcome of a head write.
pub enum HeadPut {
    Stored,
    /// Someone else wrote first; this is the node's current head.
    Conflict(Box<Head>),
}

/// How long a request may take to be answered: 30 s, plus its body at 32 KiB/s (a slow relay).
pub fn call_timeout(body_len: usize) -> std::time::Duration {
    std::time::Duration::from_secs(30 + (body_len / (32 * 1024)) as u64)
}

impl NodeClient {
    /// Connects without authenticating: the share gateway's connection, which may present share
    /// grants and fetch what they name, and nothing else.
    pub async fn connect_anonymous(endpoint: &Endpoint, addr: EndpointAddr) -> Result<Self> {
        let conn = endpoint.connect(addr, ALPN).await.context("connect to node")?;
        Ok(Self { conn })
    }

    /// Connects and authenticates with the device's certificate.
    pub async fn connect(endpoint: &Endpoint, addr: EndpointAddr, cert: &DeviceCert) -> Result<Self> {
        let conn = endpoint.connect(addr, ALPN).await.context("connect to node")?;
        let c = Self { conn };
        c.call(&Request::Auth { cert: Box::new(cert.clone()) }, None).await.context("authenticate")?;
        Ok(c)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn node_id(&self) -> String {
        self.conn.remote_id().to_string()
    }

    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }

    /// Sends a request and reads the response header, within [`call_timeout`]. A node that
    /// accepted the connection and then never answers would otherwise hold its caller forever:
    /// a phone joining an account sat on its confirmation screen that way.
    async fn call(&self, req: &Request, body: Option<&[u8]>) -> Result<(Response, RecvStream)> {
        let limit = call_timeout(body.map_or(0, |b| b.len()));
        tokio::time::timeout(limit, self.call_unbounded(req, body)).await.map_err(|_| {
            anyhow!("node {} did not answer within {}s", self.conn.remote_id().fmt_short(), limit.as_secs())
        })?
    }

    async fn call_unbounded(&self, req: &Request, body: Option<&[u8]>) -> Result<(Response, RecvStream)> {
        let (mut send, mut recv) = self.conn.open_bi().await?;
        write_header(&mut send, req).await?;
        if let Some(b) = body {
            send.write_all(b).await?;
        }
        send.finish()?;
        let resp: Response = read_header(&mut recv).await?;
        if !resp.ok && resp.conflict.is_none() {
            bail!("node refused: {}", resp.error.as_deref().unwrap_or("no reason given"));
        }
        Ok((resp, recv))
    }

    pub async fn info(&self) -> Result<NodeInfo> {
        let (r, _) = self.call(&Request::Info, None).await?;
        r.info.ok_or_else(|| anyhow!("node sent no info"))
    }

    pub async fn claim(&self, code: &str) -> Result<()> {
        self.call(&Request::Claim { code: code.to_string() }, None).await.map(|_| ())
    }

    pub async fn grant(&self, account: AccountId, quota_bytes: u64) -> Result<()> {
        self.call(&Request::Grant { account, quota_bytes }, None).await.map(|_| ())
    }

    pub async fn revoke(&self, account: AccountId) -> Result<()> {
        self.call(&Request::Revoke { account }, None).await.map(|_| ())
    }

    pub async fn put(&self, id: ObjectId, bytes: &[u8]) -> Result<()> {
        self.call(&Request::Put { id, len: bytes.len() as u64 }, Some(bytes)).await.map(|_| ())
    }

    /// Fetches an object and checks it is the one asked for.
    pub async fn get(&self, id: ObjectId) -> Result<Vec<u8>> {
        let (r, mut recv) = self.call(&Request::Get { id }, None).await?;
        let len = r.len.ok_or_else(|| anyhow!("node sent no length"))?;
        let body = read_body(&mut recv, len).await?;
        if !id.matches(&body) {
            bail!("node returned the wrong bytes for {id}");
        }
        Ok(body)
    }

    /// Presents a share grant for the rest of this connection.
    pub async fn share_grant(&self, grant: &ShareGrant) -> Result<()> {
        self.call(&Request::ShareGrant { grant: Box::new(grant.clone()) }, None).await.map(|_| ())
    }

    /// Presents a share grant this device was let in to use by the grant's gateway.
    pub async fn share_grant_direct(&self, grant: &ShareGrant, permit: &DirectPermit, pass: &DirectPass) -> Result<()> {
        let req = Request::ShareGrantDirect {
            grant: Box::new(grant.clone()),
            permit: Box::new(permit.clone()),
            pass: pass.clone(),
        };
        self.call(&req, None).await.map(|_| ())
    }

    /// Fetches an object under a share grant presented on this connection, and checks it.
    pub async fn get_shared(&self, share: ShareId, id: ObjectId) -> Result<Vec<u8>> {
        let (r, mut recv) = self.call(&Request::GetShared { share, id }, None).await?;
        let len = r.len.ok_or_else(|| anyhow!("node sent no length"))?;
        let body = read_body(&mut recv, len).await?;
        if !id.matches(&body) {
            bail!("node returned the wrong bytes for {id}");
        }
        Ok(body)
    }

    /// Stops one of this account's shares on the node.
    pub async fn revoke_share(&self, share: ShareId) -> Result<()> {
        self.call(&Request::RevokeShare { share }, None).await.map(|_| ())
    }

    /// Tells this home node one of the account's shares is live until `until_ms`.
    pub async fn share_live(&self, share: ShareId, until_ms: i64) -> Result<()> {
        self.call(&Request::ShareLive { share, until_ms }, None).await.map(|_| ())
    }

    /// Asks a home node whether one of its account's shares is live.
    pub async fn share_status(&self, account: AccountId, share: ShareId) -> Result<bool> {
        let (r, _) = self.call(&Request::ShareStatus { account, share }, None).await?;
        r.live.ok_or_else(|| anyhow!("node sent no share status"))
    }

    pub async fn album_put(&self, feed: &AlbumFeed, body: &[u8]) -> Result<()> {
        let req = Request::AlbumPut { feed: Box::new(feed.clone()), len: body.len() as u64 };
        self.call(&req, Some(body)).await.map(|_| ())
    }

    /// An account's feed: `None` if this node has none. The body is `None` when the feed's `seq`
    /// is `have`. Checked: signed by that account, and the body is the one it signed.
    pub async fn album_get(
        &self,
        account: AccountId,
        id: ShareId,
        have: Option<i64>,
    ) -> Result<Option<(AlbumFeed, Option<Vec<u8>>)>> {
        let (r, mut recv) = self.call(&Request::AlbumGet { account, id, have }, None).await?;
        let Some(feed) = r.feed else { return Ok(None) };
        if feed.id != id || feed.account.id != account || !feed.verify() {
            bail!("the node sent an album feed that is not that account's");
        }
        let body = match r.len {
            Some(len) => {
                let limit = call_timeout(len as usize);
                let b = tokio::time::timeout(limit, read_body(&mut recv, len)).await.context("album feed")??;
                if !feed.body.matches(&b) {
                    bail!("the node sent the wrong bytes for an album feed");
                }
                Some(b)
            }
            None => None,
        };
        Ok(Some((*feed, body)))
    }

    pub async fn album_end(&self, id: ShareId) -> Result<()> {
        self.call(&Request::AlbumEnd { id }, None).await.map(|_| ())
    }

    pub async fn album_offer(&self, album: &str, offers: Vec<AlbumOffer>) -> Result<()> {
        self.call(&Request::AlbumOffer { album: album.to_string(), offers }, None).await.map(|_| ())
    }

    pub async fn album_offers(&self) -> Result<Vec<AlbumOffer>> {
        Ok(self.call(&Request::AlbumOffers, None).await?.0.offers)
    }

    pub async fn album_grant(&self, grant: &AlbumGrant) -> Result<()> {
        self.call(&Request::AlbumGrant { grant: Box::new(grant.clone()) }, None).await.map(|_| ())
    }

    pub async fn album_doors(&self, doors: Vec<AlbumDoor>) -> Result<Vec<AlbumKnock>> {
        Ok(self.call(&Request::AlbumDoors { doors }, None).await?.0.knocks)
    }

    pub async fn album_knock(&self, owner: AccountId, door: ShareId, sealed: Vec<u8>) -> Result<()> {
        self.call(&Request::AlbumKnock { owner, door, sealed }, None).await.map(|_| ())
    }

    pub async fn album_answered(&self, door: ShareId, account: AccountId, cert: Option<&DeviceCert>) -> Result<()> {
        let cert = cert.map(|c| Box::new(c.clone()));
        self.call(&Request::AlbumAnswered { door, account, cert }, None).await.map(|_| ())
    }

    pub async fn account_cert(&self, account: AccountId) -> Result<Option<DeviceCert>> {
        Ok(self.call(&Request::AccountCert { account }, None).await?.0.cert.map(|c| *c))
    }

    pub async fn has(&self, ids: Vec<ObjectId>) -> Result<Vec<bool>> {
        let n = ids.len();
        let (r, _) = self.call(&Request::Has { ids }, None).await?;
        if r.have.len() != n {
            bail!("node answered {} of {n} has-queries", r.have.len());
        }
        Ok(r.have)
    }

    /// Deletes objects; with `older_than_ms`, only those not put since. Returns how many went
    /// and their bytes (as the node reports them; an older node reports neither).
    pub async fn delete(&self, ids: Vec<ObjectId>, older_than_ms: Option<i64>) -> Result<(u64, u64)> {
        let n = ids.len() as u64;
        let (r, _) = self.call(&Request::Delete { ids, older_than_ms }, None).await?;
        Ok((r.deleted.unwrap_or(n), r.freed.unwrap_or(0)))
    }

    /// Every object this account has on the node.
    pub async fn list(&self) -> Result<Vec<StoredObject>> {
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let (r, _) = self.call(&Request::List { after, limit: LIST_PAGE }, None).await?;
            let done = (r.objects.len() as u32) < LIST_PAGE;
            after = r.objects.last().map(|o| o.id);
            out.extend(r.objects);
            if done || after.is_none() {
                return Ok(out);
            }
        }
    }

    pub async fn head_get(&self) -> Result<Option<Head>> {
        Ok(self.call(&Request::HeadGet, None).await?.0.head.map(|h| *h))
    }

    pub async fn head_put(&self, head: &Head, expected_seq: Option<u64>) -> Result<HeadPut> {
        let (r, _) = self.call(&Request::HeadPut { head: Box::new(head.clone()), expected_seq }, None).await?;
        Ok(match r.conflict {
            Some(h) => HeadPut::Conflict(h),
            None => HeadPut::Stored,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_serialize_with_an_op_tag() {
        let id = ObjectId::of(b"x");
        let json = serde_json::to_string(&Request::Get { id }).unwrap();
        assert_eq!(json, format!(r#"{{"op":"get","id":"{id}"}}"#));
        let back: Request = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Request::Get { id: i } if i == id));
    }

    #[test]
    fn claim_link_round_trips() {
        let id = iroh::SecretKey::from_bytes(&[7u8; 32]).public();
        let link = ClaimLink::new("abc123".into(), EndpointAddr::new(id));
        let parsed: ClaimLink = link.to_string().parse().unwrap();
        assert_eq!(parsed.code, "abc123");
        assert_eq!(parsed.addr.id, id);
    }
}
