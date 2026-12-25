//! The node's side of `ursa/node/2`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use iroh::Endpoint;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};
use ursa_core::ObjectId;
use ursa_core::account::{AccountId, DeviceCert};
use ursa_core::albums::{
    AlbumDoor, AlbumFeed, AlbumGrant, AlbumKnock, AlbumOffer, MAX_ALBUM_GRANT_MS, MAX_ALBUM_READERS, MAX_KNOCK,
};
use ursa_core::head::{Head, NodeRef};
use ursa_core::share::{CLOCK_SKEW_MS, DirectPass, DirectPermit, MAX_GRANT_MS, ShareGrant, ShareId};
use ursa_proto::{
    GrantInfo, MAX_OBJECT, NodeClient, NodeInfo, Request, Response, Role, parse_addr, read_body, read_header,
    write_header,
};

use crate::store::{LiveShare, RevokedShare, Store};
use crate::uptime::{HEARTBEAT_MS, Uptime};

#[derive(Debug, Clone)]
pub struct Node {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    node_id: String,
    claim_code: String,
    owners: RwLock<Vec<AccountId>>,
    grants: RwLock<BTreeMap<AccountId, u64>>,
    /// Bytes stored per account. Loaded from a listing at start, kept up to date after.
    usage: Mutex<HashMap<AccountId, u64>>,
    /// Serialises head compare-and-set.
    heads: Mutex<()>,
    uptime: Mutex<Uptime>,
    /// The most this node may store, all accounts together (`URSA_CAPACITY`). A bucket has no
    /// size of its own, so without this an S3 node reports none and devices treat it as
    /// unbounded; on disk it caps the filesystem's own size.
    capacity: OnceLock<u64>,
    /// Shares their accounts stopped, and until when they are refused.
    revoked: RwLock<HashMap<(AccountId, ShareId), i64>>,
    /// Bytes served under each share since the node started (checked against the grant's cap).
    served: Mutex<HashMap<(AccountId, ShareId), u64>>,
    /// As a home node: shares its owners made live, and until when.
    live: RwLock<HashMap<(AccountId, ShareId), i64>>,
    /// As a node serving shares: what their home nodes last said.
    status: Mutex<HashMap<ShareKey, Arc<Mutex<Status>>>>,
    /// Serialises changes to feeds and offers.
    albums: Mutex<()>,
    /// Granted accounts whose certificate is known to be kept.
    certs: Mutex<HashSet<AccountId>>,
    /// The node's own endpoint, to ask home nodes with. Set once it is bound.
    endpoint: OnceLock<Endpoint>,
    /// [`StatusTiming::default`] unless set.
    timing: OnceLock<StatusTiming>,
}

/// How often a serving node asks a share's home node, and how long it trusts the last answer.
#[derive(Debug, Clone, Copy)]
pub struct StatusTiming {
    /// A home node's answer is kept this long.
    pub check_every_ms: i64,
    /// With no home node answering, a share last said to be live keeps being served this long.
    pub grace_ms: i64,
    /// After every home node failed to answer, wait this long before trying again.
    pub retry_ms: i64,
    /// How long one home node gets to answer.
    pub ask_timeout: Duration,
}

impl Default for StatusTiming {
    fn default() -> Self {
        Self { check_every_ms: 60_000, grace_ms: 10 * 60_000, retry_ms: 10_000, ask_timeout: Duration::from_secs(10) }
    }
}

/// A serving node's view of one share's home-node status.
#[derive(Debug, Default)]
struct Status {
    /// When a home node last answered, and what.
    answered_ms: Option<i64>,
    live: bool,
    /// When a home node last said it was live.
    live_ms: Option<i64>,
    /// When every home node last failed to answer.
    failed_ms: Option<i64>,
}

/// A share, named by its account and id.
type ShareKey = (AccountId, ShareId);

/// Most share statuses a serving node keeps; past this it forgets the stalest.
const MAX_STATUSES: usize = 10_000;

/// Most share grants one connection may hold at once.
const MAX_GRANTS_PER_CONNECTION: usize = 256;
/// Most objects one feed's grants may name on a connection, all its parts together.
const MAX_ALBUM_IDS: usize = 200_000;
/// Most offers an owner may leave here, all its albums together.
const MAX_OFFERS: usize = 2_000;
/// Most open album invite links per owner.
const MAX_DOORS: usize = 200;
/// Most people waiting to be let in to one owner's albums. All of them go in one answer, under
/// the header's limit, and strangers can't fill the disk.
const MAX_KNOCKS: usize = 30;

/// What a connection has established: an account (after `auth`), and the share grants it has
/// presented (the gateway's connections have only those).
#[derive(Default)]
struct Session {
    account: Option<AccountId>,
    /// What `account` authenticated with ([`Node::remember_cert`]).
    cert: Option<Box<DeviceCert>>,
    shares: HashMap<ShareId, Arc<Presented>>,
}

/// A grant that checked out when it was presented.
struct Presented {
    account: AccountId,
    home: Vec<NodeRef>,
    ids: HashSet<ObjectId>,
    max_bytes: u64,
    expires_ms: i64,
    /// An album grant's `rev`: more parts with the same one add to `ids`.
    rev: Option<i64>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node").field("store", &self.store.describe()).finish_non_exhaustive()
    }
}

impl Node {
    pub async fn new(store: Store, node_id: String, claim_code: String) -> Result<Self> {
        let owners = store.owners().await?;
        let grants = store.grants().await?;
        let usage = store.usage().await?;
        let now = now_ms();
        let revoked = store
            .revoked_shares()
            .await?
            .into_iter()
            .filter(|r| r.until_ms > now)
            .map(|r| ((r.account, r.share), r.until_ms))
            .collect();
        let live = store
            .live_shares()
            .await?
            .into_iter()
            .filter(|l| l.until_ms > now)
            .map(|l| ((l.account, l.share), l.until_ms))
            .collect();
        info!(owners = owners.len(), grants = grants.len(), accounts_with_data = usage.len(), "store opened");
        let mut uptime = store.uptime().await?;
        uptime.start(now_ms());
        store.set_uptime(&uptime).await?;
        let node = Self {
            inner: Arc::new(Inner {
                store,
                node_id,
                claim_code,
                owners: RwLock::new(owners),
                grants: RwLock::new(grants),
                usage: Mutex::new(usage),
                heads: Mutex::new(()),
                uptime: Mutex::new(uptime),
                capacity: OnceLock::new(),
                revoked: RwLock::new(revoked),
                served: Mutex::new(HashMap::new()),
                live: RwLock::new(live),
                status: Mutex::new(HashMap::new()),
                albums: Mutex::new(()),
                certs: Mutex::new(HashSet::new()),
                endpoint: OnceLock::new(),
                timing: OnceLock::new(),
            }),
        };
        // Extend the current span once a minute, so a stop shows as a gap.
        let weak = Arc::downgrade(&node.inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(HEARTBEAT_MS as u64)).await;
                let Some(inner) = weak.upgrade() else { break };
                let u = {
                    let mut u = inner.uptime.lock().await;
                    u.beat(now_ms());
                    u.clone()
                };
                if let Err(e) = inner.store.set_uptime(&u).await {
                    warn!("save uptime: {e:#}");
                }
            }
        });
        Ok(node)
    }

    /// Sets [`Inner::capacity`], once. (Not through `Arc::get_mut`: the heartbeat task's `Weak`
    /// makes that always fail, which once left `URSA_CAPACITY` silently ignored.)
    pub fn with_capacity(self, capacity: Option<u64>) -> Self {
        if let Some(c) = capacity {
            let _ = self.inner.capacity.set(c);
        }
        self
    }

    /// Sets how share statuses are checked, once.
    pub fn with_status_timing(self, timing: StatusTiming) -> Self {
        let _ = self.inner.timing.set(timing);
        self
    }

    fn timing(&self) -> StatusTiming {
        self.inner.timing.get().copied().unwrap_or_default()
    }

    /// The endpoint the node is served on, which it also dials home nodes from.
    pub fn set_endpoint(&self, endpoint: Endpoint) {
        let _ = self.inner.endpoint.set(endpoint);
    }

    pub async fn claimed(&self) -> bool {
        !self.inner.owners.read().await.is_empty()
    }

    async fn role(&self, account: &AccountId) -> (Role, Option<u64>) {
        if self.inner.owners.read().await.contains(account) {
            return (Role::Owner, None);
        }
        match self.inner.grants.read().await.get(account) {
            Some(q) => (Role::Granted, Some(*q)),
            None => (Role::None, None),
        }
    }

    async fn info(&self, account: Option<&AccountId>) -> NodeInfo {
        let (role, quota) = match account {
            Some(a) => self.role(a).await,
            None => (Role::None, None),
        };
        let usage = self.inner.usage.lock().await;
        let used = account.and_then(|a| usage.get(a).copied()).unwrap_or(0);
        let stored: u64 = usage.values().sum();
        let grants = if role == Role::Owner {
            self.inner
                .grants
                .read()
                .await
                .iter()
                .map(|(a, q)| GrantInfo {
                    account: *a,
                    quota_bytes: *q,
                    used_bytes: usage.get(a).copied().unwrap_or(0),
                })
                .collect()
        } else {
            Vec::new()
        };
        let up_30d = {
            let mut u = self.inner.uptime.lock().await;
            u.beat(now_ms());
            u.fraction(now_ms())
        };
        let (disk_total_bytes, disk_free_bytes) = match role {
            Role::Owner => space(self.inner.store.disk_space(), self.inner.capacity.get().copied(), stored).unzip(),
            _ => (None, None),
        };
        NodeInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            backend: self.inner.store.kind().to_string(),
            node_id: self.inner.node_id.clone(),
            claimed: self.claimed().await,
            role,
            used_bytes: used,
            quota_bytes: quota,
            grants,
            up_30d,
            disk_total_bytes,
            disk_free_bytes,
        }
    }

    async fn is_revoked(&self, account: &AccountId, share: &ShareId) -> bool {
        self.inner.revoked.read().await.get(&(*account, *share)).is_some_and(|until| *until > now_ms())
    }

    /// Refuses the share here until every grant for it has expired, and stops answering for it
    /// as its home node.
    /// `longest_ms`: the longest a grant for it may live.
    async fn record_revoked(&self, account: AccountId, share: ShareId, longest_ms: i64) -> Result<()> {
        let now = now_ms();
        {
            let mut revoked = self.inner.revoked.write().await;
            let mut next = revoked.clone();
            next.retain(|_, until| *until > now);
            // Every grant for it ends by then (`ShareGrant::check`).
            next.insert((account, share), now + longest_ms + CLOCK_SKEW_MS);
            let list: Vec<RevokedShare> = next
                .iter()
                .map(|((account, share), until_ms)| RevokedShare {
                    account: *account,
                    share: *share,
                    until_ms: *until_ms,
                })
                .collect();
            self.inner.store.set_revoked_shares(&list).await?;
            *revoked = next;
        }
        if self.inner.live.read().await.contains_key(&(account, share)) {
            self.set_live(account, share, None).await?;
        }
        Ok(())
    }

    /// As a home node: records a share as live until `until`, or (`None`) no longer.
    async fn set_live(&self, account: AccountId, share: ShareId, until: Option<i64>) -> Result<()> {
        let now = now_ms();
        let mut live = self.inner.live.write().await;
        let mut next = live.clone();
        next.retain(|_, until| *until > now);
        match until {
            Some(u) => next.insert((account, share), u),
            None => next.remove(&(account, share)),
        };
        let list: Vec<LiveShare> = next
            .iter()
            .map(|((account, share), until_ms)| LiveShare { account: *account, share: *share, until_ms: *until_ms })
            .collect();
        self.inner.store.set_live_shares(&list).await?;
        *live = next;
        Ok(())
    }

    /// As a home node: whether one of its owners' shares is live. Anything it was not told is not.
    async fn answers_live(&self, account: &AccountId, share: &ShareId) -> bool {
        self.role(account).await.0 == Role::Owner
            && self.inner.live.read().await.get(&(*account, *share)).is_some_and(|until| *until > now_ms())
            && !self.is_revoked(account, share).await
    }

    /// As a node serving a share: whether one of its home nodes says it is still live, from a
    /// recent answer or by asking. Fails closed: with no home node answering, a share is served
    /// on its last "live" for [`StatusTiming::grace_ms`], and then refused.
    async fn confirm_live(&self, account: AccountId, share: ShareId, home: &[NodeRef]) -> Result<(), String> {
        const STOPPED: &str = "this share was stopped";
        if home.iter().any(|h| h.id.eq_ignore_ascii_case(&self.inner.node_id)) {
            return if self.answers_live(&account, &share).await { Ok(()) } else { Err(STOPPED.into()) };
        }
        let t = self.timing();
        let entry = {
            let mut map = self.inner.status.lock().await;
            if map.len() >= MAX_STATUSES && !map.contains_key(&(account, share)) {
                let now = now_ms();
                map.retain(|_, s| s.try_lock().map_or(true, |s| s.answered_ms.is_some_and(|a| now - a < t.grace_ms)));
            }
            map.entry((account, share)).or_default().clone()
        };
        // One ask at a time per share: the others wait for its answer.
        let mut st = entry.lock().await;
        let now = now_ms();
        let fresh = st.answered_ms.is_some_and(|a| now - a < t.check_every_ms);
        let backing_off = st.failed_ms.is_some_and(|f| now - f < t.retry_ms);
        if !fresh && !backing_off {
            match self.ask_home(account, share, home).await {
                Ok(live) => {
                    st.answered_ms = Some(now);
                    st.live = live;
                    st.failed_ms = None;
                    // "Not live" is only cached, never kept as a revocation: a home node that has
                    // not been told of the share yet, or lost its table, must not stop it for a month.
                    if live {
                        st.live_ms = Some(now);
                    } else {
                        debug!(account = %account.short(), share = %share.short(), "home node says the share is not live");
                    }
                }
                Err(e) => {
                    warn!(account = %account.short(), share = %share.short(), "no home node answered: {e:#}");
                    st.failed_ms = Some(now);
                }
            }
            let fresh = st.answered_ms.is_some_and(|a| now - a < t.check_every_ms);
            if fresh {
                return if st.live { Ok(()) } else { Err(STOPPED.into()) };
            }
        } else if fresh {
            return if st.live { Ok(()) } else { Err(STOPPED.into()) };
        }
        // No current answer: serve on a recent "live", or refuse.
        if st.live && st.live_ms.is_some_and(|l| now - l < t.grace_ms) {
            Ok(())
        } else {
            Err("cannot confirm the share with its home node".into())
        }
    }

    /// Asks the home nodes in turn; the first answer counts.
    async fn ask_home(&self, account: AccountId, share: ShareId, home: &[NodeRef]) -> Result<bool> {
        let endpoint = self.inner.endpoint.get().ok_or_else(|| anyhow!("the node has no endpoint yet"))?;
        let mut last = anyhow!("no home nodes");
        for h in home {
            let addr = match parse_addr(h.ticket.as_deref().unwrap_or(&h.id)) {
                Ok(a) => a,
                Err(e) => {
                    last = e;
                    continue;
                }
            };
            let ask = async {
                let c = NodeClient::connect_anonymous(endpoint, addr).await?;
                let live = c.share_status(account, share).await;
                c.connection().close(0u32.into(), b"done");
                live
            };
            match tokio::time::timeout(self.timing().ask_timeout, ask).await {
                Ok(Ok(live)) => return Ok(live),
                Ok(Err(e)) => last = e.context(format!("home node {}", h.id)),
                Err(_) => last = anyhow!("home node {} did not answer in time", h.id),
            }
        }
        Err(last)
    }

    /// Checks a share grant and keeps it for the rest of the connection. `direct`: presented by
    /// an app the grant's gateway let in, not by the gateway itself.
    async fn present(
        &self,
        who: &str,
        session: &Mutex<Session>,
        grant: &ShareGrant,
        direct: Option<(&DirectPermit, &DirectPass)>,
    ) -> Response {
        let b = &grant.body;
        let now = now_ms();
        // The grant is always checked against the endpoint it names; a pass from that endpoint,
        // where the account permits passes, lets this connection stand in for it.
        let mut expires_ms = b.expires_ms;
        let presenter = match direct {
            None => who,
            Some((_, pass)) => {
                if !pass.check(&b.audience, &b.share, who, now) {
                    warn!(%who, share = %b.share.short(), "direct pass refused");
                    return Response::err("the pass is not for this connection, or has expired");
                }
                expires_ms = expires_ms.min(pass.expires_ms);
                &b.audience
            }
        };
        if let Err(e) = grant.check(&self.inner.node_id, presenter, now) {
            warn!(%who, share = %b.share.short(), "share grant refused: {e}");
            return Response::err(e);
        }
        // After the grant, whose signature shows `b.account` is the account's own keys.
        if direct.is_some_and(|(permit, _)| !permit.check(&b.account, &b.share, &b.audience, now)) {
            warn!(%who, share = %b.share.short(), "direct permit refused");
            return Response::err("the account does not allow direct download of this share");
        }
        let account = b.account.id;
        if self.role(&account).await.0 == Role::None {
            return Response::err("this node does not store for that account");
        }
        if self.is_revoked(&account, &b.share).await {
            return Response::err("this share was stopped");
        }
        if let Err(e) = self.confirm_live(account, b.share, &b.home).await {
            return Response::err(e);
        }
        let mut s = session.lock().await;
        if !s.shares.contains_key(&b.share) && s.shares.len() >= MAX_GRANTS_PER_CONNECTION {
            return Response::err("too many share grants on one connection");
        }
        s.shares.insert(
            b.share,
            Arc::new(Presented {
                account,
                home: b.home.clone(),
                ids: b.ids.iter().copied().collect(),
                max_bytes: b.max_bytes,
                expires_ms,
                rev: None,
            }),
        );
        debug!(%who, account = %account.short(), share = %b.share.short(), objects = b.ids.len(), "share grant");
        Response::ok()
    }

    /// Checks an album grant for the account this connection is authenticated as, and keeps it.
    async fn present_album(&self, reader: AccountId, session: &Mutex<Session>, grant: &AlbumGrant) -> Response {
        let b = &grant.body;
        if let Err(e) = grant.check(&self.inner.node_id, &reader, now_ms()) {
            warn!(reader = %reader.short(), feed = %b.feed.short(), "album grant refused: {e}");
            return Response::err(e);
        }
        let account = b.account.id;
        if self.role(&account).await.0 == Role::None {
            return Response::err("this node does not store for that account");
        }
        if self.is_revoked(&account, &b.feed).await {
            return Response::err("this share was stopped");
        }
        if let Err(e) = self.confirm_live(account, b.feed, &b.home).await {
            return Response::err(e);
        }
        let mut s = session.lock().await;
        let mut ids: HashSet<ObjectId> = b.ids.iter().copied().collect();
        match s.shares.get(&b.feed) {
            // Another part of the same publishing.
            Some(p) if p.account == account && p.rev == Some(b.rev) => ids.extend(p.ids.iter().copied()),
            None if s.shares.len() >= MAX_GRANTS_PER_CONNECTION => {
                return Response::err("too many share grants on one connection");
            }
            _ => {}
        }
        if ids.len() > MAX_ALBUM_IDS {
            return Response::err("that album is too big");
        }
        s.shares.insert(
            b.feed,
            Arc::new(Presented {
                account,
                home: b.home.clone(),
                ids,
                // People in an album are its owner's choice, by name; only links, which can be
                // passed around, have a budget.
                max_bytes: u64::MAX,
                expires_ms: b.expires_ms,
                rev: Some(b.rev),
            }),
        );
        Response::ok()
    }

    /// Keeps a granted account's certificate, so this node's owner can learn its keys.
    async fn remember_cert(&self, cert: &DeviceCert) -> Result<()> {
        let account = cert.account.id;
        if self.role(&account).await.0 != Role::Granted || self.inner.certs.lock().await.contains(&account) {
            return Ok(());
        }
        if self.inner.store.cert(&account).await?.is_none() {
            self.inner.store.set_cert(cert).await?;
        }
        self.inner.certs.lock().await.insert(account);
        Ok(())
    }

    async fn album_put(&self, account: AccountId, feed: AlbumFeed, body: Vec<u8>) -> Result<Response> {
        if feed.account.id != account || !feed.verify() {
            return Ok(Response::err("the feed is not signed by your account"));
        }
        if !feed.body.matches(&body) {
            return Ok(Response::err("the feed's body is not the one it names"));
        }
        if self.is_revoked(&account, &feed.id).await {
            return Ok(Response::err("this share was stopped"));
        }
        let _one = self.inner.albums.lock().await;
        if self.inner.store.feed(&account, &feed.id).await?.is_some_and(|f| f.seq >= feed.seq) {
            return Ok(Response::err("a newer feed is already here"));
        }
        self.inner.store.set_feed(&feed, body).await?;
        debug!(account = %account.short(), feed = %feed.id.short(), readers = feed.readers.len(), "album feed");
        Ok(Response::ok())
    }

    async fn album_offer(&self, account: AccountId, album: &str, new: Vec<AlbumOffer>) -> Result<Response> {
        if new.len() > MAX_ALBUM_READERS || new.iter().any(|o| o.album != album || o.from.id != account) {
            return Ok(Response::err("malformed offers"));
        }
        let _one = self.inner.albums.lock().await;
        let mut offers = self.inner.store.offers(&account).await?;
        offers.retain(|o| o.album != album);
        offers.extend(new);
        if offers.len() > MAX_OFFERS {
            return Ok(Response::err("too many album offers"));
        }
        self.inner.store.set_offers(&account, &offers).await?;
        Ok(Response::ok())
    }

    /// Sets which of an owner's invite links are open, and says who is waiting at them.
    async fn album_doors(&self, account: AccountId, open: Vec<AlbumDoor>) -> Result<Response> {
        if open.len() > MAX_DOORS {
            return Ok(Response::err("too many album invite links"));
        }
        let _one = self.inner.albums.lock().await;
        let was = self.inner.store.doors(&account).await?;
        let mut d = was.clone();
        d.open = open;
        d.knocks.retain(|k| d.open.iter().any(|o| o.id == k.door));
        if d != was {
            self.inner.store.set_doors(&account, &d).await?;
        }
        Ok(Response { knocks: d.knocks, ..Response::ok() })
    }

    /// Someone with an invite link asks to be let in. Any account may, so everything here is
    /// bounded, and a door that is not open answers as one that never was.
    async fn album_knock(
        &self,
        cert: DeviceCert,
        owner: AccountId,
        door: ShareId,
        sealed: Vec<u8>,
    ) -> Result<Response> {
        let closed = "this invite link is not open any more";
        if sealed.len() > MAX_KNOCK {
            return Ok(Response::err("malformed request"));
        }
        if !self.inner.owners.read().await.contains(&owner) {
            return Ok(Response::err(closed));
        }
        let _one = self.inner.albums.lock().await;
        let mut d = self.inner.store.doors(&owner).await?;
        let now = now_ms();
        if !d.open.iter().any(|o| o.id == door && now < o.until_ms) {
            return Ok(Response::err(closed));
        }
        let who = cert.account.id;
        d.knocks.retain(|k| k.door != door || k.cert.account.id != who);
        if d.knocks.len() >= MAX_KNOCKS {
            return Ok(Response::err("too many people are waiting to be let in; try again later"));
        }
        d.knocks.push(AlbumKnock { door, cert, sealed, at_ms: now });
        self.inner.store.set_doors(&owner, &d).await?;
        info!(owner = %owner.short(), account = %who.short(), door = %door.short(), "asked to join an album");
        Ok(Response::ok())
    }

    async fn album_answered(
        &self,
        owner: AccountId,
        door: ShareId,
        who: AccountId,
        cert: Option<Box<DeviceCert>>,
    ) -> Result<Response> {
        if let Some(c) = &cert {
            if c.account.id != who || !c.verify_for(&c.device) {
                return Ok(Response::err("certificate does not verify"));
            }
            self.inner.store.set_cert(c).await?;
        }
        let _one = self.inner.albums.lock().await;
        let mut d = self.inner.store.doors(&owner).await?;
        let n = d.knocks.len();
        d.knocks.retain(|k| k.door != door || k.cert.account.id != who);
        if d.knocks.len() != n {
            self.inner.store.set_doors(&owner, &d).await?;
        }
        Ok(Response::ok())
    }

    /// The offers this node's owners have left for `account`.
    async fn offers_for(&self, account: &AccountId) -> Result<Vec<AlbumOffer>> {
        let owners = self.inner.owners.read().await.clone();
        let mut out = Vec::new();
        for o in owners {
            out.extend(self.inner.store.offers(&o).await?.into_iter().filter(|x| x.to == *account));
        }
        // Each is about 6 KB: the header's limit is near 170.
        out.truncate(150);
        Ok(out)
    }

    async fn album_get(
        &self,
        reader: AccountId,
        send: &mut SendStream,
        account: AccountId,
        id: ShareId,
        have: Option<i64>,
    ) -> Result<()> {
        let feed = match self.inner.store.feed(&account, &id).await? {
            Some(f) if !self.is_revoked(&account, &id).await => f,
            _ => return reply(send, &Response::ok()).await,
        };
        if reader != account && !feed.readers.contains(&reader) {
            // The same answer as for no feed: an outsider learns nothing.
            return reply(send, &Response::ok()).await;
        }
        let body = if have == Some(feed.seq) { None } else { self.inner.store.feed_body(&feed).await? };
        let len = body.as_ref().map(|b| b.len() as u64);
        write_header(send, &Response { feed: Some(Box::new(feed)), len, ..Response::ok() }).await?;
        if let Some(b) = body {
            send.write_all(&b).await?;
        }
        send.finish()?;
        Ok(())
    }

    /// Serves an object under a grant presented on this connection, if it is still good.
    async fn get_shared(
        &self,
        session: &Mutex<Session>,
        send: &mut SendStream,
        share: ShareId,
        id: ObjectId,
    ) -> Result<()> {
        let Some(p) = session.lock().await.shares.get(&share).cloned() else {
            return reply(send, &Response::err("present a grant for this share first")).await;
        };
        // Checked again on every request: the grant may have lapsed, the share been stopped or the
        // account lost its space since it was presented.
        let refusal = if now_ms() >= p.expires_ms {
            Some("the grant has expired".to_string())
        } else if !p.ids.contains(&id) {
            Some(format!("the grant does not cover {id}"))
        } else if self.is_revoked(&p.account, &share).await {
            Some("this share was stopped".to_string())
        } else if self.role(&p.account).await.0 == Role::None {
            Some("this node does not store for that account".to_string())
        } else {
            self.confirm_live(p.account, share, &p.home).await.err()
        };
        if let Some(e) = refusal {
            return reply(send, &Response::err(e)).await;
        }
        let Some(body) = self.inner.store.get(&p.account, &id).await? else {
            return reply(send, &Response::err(format!("no object {id}"))).await;
        };
        {
            let mut served = self.inner.served.lock().await;
            let used = served.entry((p.account, share)).or_default();
            if used.saturating_add(body.len() as u64) > p.max_bytes {
                return reply(send, &Response::err("the share's byte budget here is spent")).await;
            }
            *used += body.len() as u64;
        }
        write_header(send, &Response { len: Some(body.len() as u64), ..Response::ok() }).await?;
        send.write_all(&body).await?;
        send.finish()?;
        Ok(())
    }

    async fn handle(
        &self,
        who: &str,
        session: &Mutex<Session>,
        send: &mut SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        let req: Request = read_header(recv).await?;
        let store = &self.inner.store;

        // Requests that do not need an account.
        match &req {
            Request::Auth { cert } => {
                let resp = if cert.verify_for(who) {
                    {
                        let mut s = session.lock().await;
                        s.account = Some(cert.account.id);
                        s.cert = Some(cert.clone());
                    }
                    debug!(%who, account = %cert.account.id.short(), "authenticated");
                    if let Err(e) = self.remember_cert(cert).await {
                        warn!("keep a certificate: {e:#}");
                    }
                    Response::ok()
                } else {
                    warn!(%who, "a certificate that does not verify for this connection");
                    Response::err("certificate does not verify for this device")
                };
                return reply(send, &resp).await;
            }
            Request::Info => {
                let account = session.lock().await.account;
                return reply(send, &Response { info: Some(self.info(account.as_ref()).await), ..Response::ok() })
                    .await;
            }
            Request::ShareGrant { grant } => {
                let resp = self.present(who, session, grant, None).await;
                return reply(send, &resp).await;
            }
            Request::ShareGrantDirect { grant, permit, pass } => {
                let resp = self.present(who, session, grant, Some((permit, pass))).await;
                return reply(send, &resp).await;
            }
            Request::GetShared { share, id } => return self.get_shared(session, send, *share, *id).await,
            Request::ShareStatus { account, share } => {
                let live = self.answers_live(account, share).await;
                return reply(send, &Response { live: Some(live), ..Response::ok() }).await;
            }
            _ => {}
        }
        let Some(account) = session.lock().await.account else {
            return reply(send, &Response::err("authenticate first")).await;
        };
        // For any account: what a feed or an offer says about it decides.
        match &req {
            Request::AlbumGet { account: whose, id, have } => {
                return self.album_get(account, send, *whose, *id, *have).await;
            }
            Request::AlbumOffers => {
                // It may have connected before it was granted space here, when its certificate
                // wasn't kept; without that the owner has no key to seal an offer to.
                let cert = session.lock().await.cert.clone();
                if let Some(cert) = cert
                    && let Err(e) = self.remember_cert(&cert).await
                {
                    warn!("keep a certificate: {e:#}");
                }
                let offers = self.offers_for(&account).await?;
                return reply(send, &Response { offers, ..Response::ok() }).await;
            }
            Request::AlbumKnock { owner, door, sealed } => {
                let Some(cert) = session.lock().await.cert.clone() else {
                    return reply(send, &Response::err("authenticate first")).await;
                };
                let resp = self.album_knock(*cert, *owner, *door, sealed.clone()).await?;
                return reply(send, &resp).await;
            }
            Request::AlbumGrant { grant } => {
                let resp = self.present_album(account, session, grant).await;
                return reply(send, &resp).await;
            }
            _ => {}
        }
        let (role, quota) = self.role(&account).await;

        let resp = match req {
            Request::Auth { .. }
            | Request::Info
            | Request::ShareGrant { .. }
            | Request::ShareGrantDirect { .. }
            | Request::GetShared { .. }
            | Request::AlbumGet { .. }
            | Request::AlbumOffers
            | Request::AlbumKnock { .. }
            | Request::AlbumGrant { .. }
            | Request::ShareStatus { .. } => unreachable!(),
            Request::Claim { code } => {
                if !constant_time_eq(code.as_bytes(), self.inner.claim_code.as_bytes()) {
                    warn!(%who, "claim with a wrong code");
                    Response::err("wrong claim code")
                } else {
                    let mut owners = self.inner.owners.write().await;
                    if !owners.contains(&account) {
                        let mut next = owners.clone();
                        next.push(account);
                        store.set_owners(&next).await?;
                        *owners = next;
                        info!(account = %account.short(), "claimed: a new owner");
                    }
                    Response::ok()
                }
            }
            Request::Grant { account: to, quota_bytes } => {
                if role != Role::Owner {
                    Response::err("only an owner can grant space")
                } else {
                    let mut grants = self.inner.grants.write().await;
                    let mut next = grants.clone();
                    next.insert(to, quota_bytes);
                    store.set_grants(&next).await?;
                    *grants = next;
                    info!(to = %to.short(), quota_bytes, "granted");
                    Response::ok()
                }
            }
            Request::Revoke { account: from } => {
                if role != Role::Owner {
                    Response::err("only an owner can revoke space")
                } else {
                    let mut grants = self.inner.grants.write().await;
                    let mut next = grants.clone();
                    next.remove(&from);
                    store.set_grants(&next).await?;
                    *grants = next;
                    Response::ok()
                }
            }
            _ if role == Role::None => Response::err("this node has not granted your account any space"),
            Request::RevokeShare { share } => {
                self.record_revoked(account, share, MAX_GRANT_MS).await?;
                info!(account = %account.short(), share = %share.short(), "share stopped");
                Response::ok()
            }
            Request::AlbumPut { .. }
            | Request::AlbumOffer { .. }
            | Request::AlbumEnd { .. }
            | Request::AlbumDoors { .. }
            | Request::AlbumAnswered { .. }
            | Request::AccountCert { .. }
                if role != Role::Owner =>
            {
                Response::err("only an owner keeps shared albums here")
            }
            Request::AlbumPut { feed, len } => {
                if len > MAX_OBJECT {
                    Response::err(format!("an album feed of {len} bytes exceeds {MAX_OBJECT}"))
                } else {
                    let body = read_body(recv, len).await?;
                    self.album_put(account, *feed, body).await?
                }
            }
            Request::AlbumOffer { album, offers } => self.album_offer(account, &album, offers).await?,
            Request::AlbumEnd { id } => {
                self.record_revoked(account, id, MAX_ALBUM_GRANT_MS).await?;
                let _one = self.inner.albums.lock().await;
                store.delete_feed(&account, &id).await?;
                info!(account = %account.short(), feed = %id.short(), "album feed ended");
                Response::ok()
            }
            Request::AlbumDoors { doors } => self.album_doors(account, doors).await?,
            Request::AlbumAnswered { door, account: who, cert } => {
                self.album_answered(account, door, who, cert).await?
            }
            Request::AccountCert { account: whose } => {
                Response { cert: store.cert(&whose).await?.map(Box::new), ..Response::ok() }
            }
            Request::ShareLive { share, until_ms } => {
                if role != Role::Owner {
                    Response::err("only an owner's home node answers for its shares")
                } else if until_ms <= now_ms() {
                    Response::err("that share has already expired")
                } else if self.is_revoked(&account, &share).await {
                    Response::err("this share was stopped")
                } else {
                    self.set_live(account, share, Some(until_ms)).await?;
                    debug!(account = %account.short(), share = %share.short(), until_ms, "share live");
                    Response::ok()
                }
            }
            Request::Put { id, len } => {
                if len > MAX_OBJECT {
                    Response::err(format!("object of {len} bytes exceeds {MAX_OBJECT}"))
                } else {
                    // Check the quota before reading the body, and again with the real size.
                    let used = self.inner.usage.lock().await.get(&account).copied().unwrap_or(0);
                    if quota.is_some_and(|q| used + len > q) {
                        // Drain nothing: the client sees the refusal and the stream is reset.
                        Response::err(format!("over quota: {used} + {len} > {} bytes", quota.unwrap()))
                    } else {
                        let body = read_body(recv, len).await?;
                        if !id.matches(&body) {
                            Response::err(format!("bytes do not hash to {id}"))
                        } else {
                            let added = store.put(&account, &id, body).await?;
                            *self.inner.usage.lock().await.entry(account).or_default() += added;
                            Response::ok()
                        }
                    }
                }
            }
            Request::Get { id } => match store.get(&account, &id).await? {
                Some(body) => {
                    write_header(send, &Response { len: Some(body.len() as u64), ..Response::ok() }).await?;
                    send.write_all(&body).await?;
                    send.finish()?;
                    return Ok(());
                }
                None => Response::err(format!("no object {id}")),
            },
            Request::Has { ids } => {
                let mut have = Vec::with_capacity(ids.len());
                for id in &ids {
                    have.push(store.has(&account, id).await?);
                }
                Response { have, ..Response::ok() }
            }
            Request::Delete { ids, older_than_ms } => {
                let (mut freed, mut deleted) = (0, 0);
                for id in &ids {
                    if let Some(f) = store.delete(&account, id, older_than_ms).await? {
                        freed += f;
                        deleted += 1;
                    }
                }
                let mut usage = self.inner.usage.lock().await;
                let u = usage.entry(account).or_default();
                *u = u.saturating_sub(freed);
                Response { deleted: Some(deleted), freed: Some(freed), ..Response::ok() }
            }
            Request::List { after, limit } => {
                let objects = store.list(&account, after, limit.min(ursa_proto::LIST_PAGE) as usize).await?;
                Response { objects, ..Response::ok() }
            }
            Request::HeadGet => {
                let head = match store.head(&account).await? {
                    Some(b) => Some(Box::new(Head::from_json(&b).map_err(|e| anyhow!("stored head: {e}"))?)),
                    None => None,
                };
                Response { head, ..Response::ok() }
            }
            Request::HeadPut { head, expected_seq } => {
                if head.account.id != account || !head.verify() {
                    Response::err("head is not signed by your account")
                } else {
                    let _guard = self.inner.heads.lock().await;
                    let current = match store.head(&account).await? {
                        Some(b) => Some(Head::from_json(&b).map_err(|e| anyhow!("stored head: {e}"))?),
                        None => None,
                    };
                    let current_seq = current.as_ref().map(|h| h.seq);
                    if current_seq != expected_seq || current_seq.is_some_and(|s| head.seq <= s) {
                        Response {
                            conflict: current.map(Box::new),
                            error: Some("head changed".into()),
                            ..Default::default()
                        }
                    } else {
                        store.set_head(&account, head.to_json()).await?;
                        debug!(account = %account.short(), seq = head.seq, "head stored");
                        Response::ok()
                    }
                }
            }
        };
        reply(send, &resp).await
    }
}

async fn reply(send: &mut SendStream, resp: &Response) -> Result<()> {
    write_header(send, resp).await?;
    send.finish()?;
    Ok(())
}

impl ProtocolHandler for Node {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let who = conn.remote_id().to_string();
        debug!(%who, "connection");
        let session: Arc<Mutex<Session>> = Arc::new(Mutex::new(Session::default()));
        loop {
            let (mut send, mut recv) = match conn.accept_bi().await {
                Ok(s) => s,
                Err(_) => return Ok(()),
            };
            let node = self.clone();
            let who = who.clone();
            let session = session.clone();
            tokio::spawn(async move {
                if let Err(e) = node.handle(&who, &session, &mut send, &mut recv).await {
                    debug!(%who, "request failed: {e:#}");
                    let _ = write_header(&mut send, &Response::err(format!("{e:#}"))).await;
                    let _ = send.finish();
                }
            });
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A claim code: 20 random characters from an unambiguous alphabet (~100 bits).
/// The space an owner sees: the filesystem's (disk backend), the configured capacity (a
/// bucket), or the smaller of the two, as (total, free). `stored` is every account's bytes here.
fn space(disk: Option<(u64, u64)>, capacity: Option<u64>, stored: u64) -> Option<(u64, u64)> {
    match (disk, capacity) {
        (Some(d), None) => Some(d),
        (Some((total, free)), Some(cap)) => Some((total.min(cap), free.min(cap.saturating_sub(stored)))),
        (None, Some(cap)) => Some((cap, cap.saturating_sub(stored))),
        (None, None) => None,
    }
}

pub fn new_claim_code() -> String {
    const ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";
    let mut bytes = [0u8; 20];
    getrandom::fill(&mut bytes).expect("OS randomness");
    bytes.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect()
}

pub fn check_claim_code(code: &str) -> Result<()> {
    if code.len() < 16 {
        bail!("a claim code must be at least 16 characters");
    }
    if code.contains('@') || code.contains(char::is_whitespace) {
        bail!("a claim code cannot contain '@' or spaces");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::space;

    const G: u64 = 1_000_000_000;

    #[test]
    fn a_bucket_reports_its_capacity() {
        assert_eq!(space(None, None, 10 * G), None);
        assert_eq!(space(None, Some(500 * G), 120 * G), Some((500 * G, 380 * G)));
        // Over capacity (it was lowered): nothing free, never an underflow.
        assert_eq!(space(None, Some(100 * G), 120 * G), Some((100 * G, 0)));
    }

    #[test]
    fn a_disk_reports_itself_or_the_cap() {
        assert_eq!(space(Some((2000 * G, 800 * G)), None, 0), Some((2000 * G, 800 * G)));
        // The cap is the binding limit.
        assert_eq!(space(Some((2000 * G, 800 * G)), Some(500 * G), 100 * G), Some((500 * G, 400 * G)));
        // The disk is fuller than the cap allows for.
        assert_eq!(space(Some((2000 * G, 50 * G)), Some(500 * G), 100 * G), Some((500 * G, 50 * G)));
    }

    mod shares {
        use iroh::endpoint::{RelayMode, presets};
        use iroh::protocol::Router;
        use iroh::{Endpoint, EndpointAddr};
        use std::time::Duration;
        use ursa_core::ObjectId;
        use ursa_core::account::{Account, AccountId, DeviceCert};
        use ursa_core::albums::{
            AlbumFeed, AlbumGrant, AlbumGrantBody, AlbumKey, AlbumOffer, AlbumRole, OfferBody, feed_id,
        };

        use ursa_core::head::NodeRef;
        use ursa_core::share::{GrantBody, ShareGrant, ShareId, ShareSecret};
        use ursa_proto::{ALPN, NodeClient, ticket_of};

        use crate::server::{Node, StatusTiming, now_ms};
        use crate::store::Store;

        const CODE: &str = "test-claim-code-0123456789";

        async fn endpoint() -> Endpoint {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).bind().await.unwrap()
        }

        struct World {
            node_id: String,
            addr: EndpointAddr,
            router: Router,
            owner: std::sync::Arc<Account>,
            device: NodeClient,
            device_ep: Endpoint,
            /// The home nodes grants name: this node, unless a test says otherwise.
            home: Vec<NodeRef>,
        }

        impl World {
            fn node_ref(&self) -> NodeRef {
                NodeRef { id: self.node_id.clone(), ticket: Some(ticket_of(&self.addr)), label: String::new() }
            }

            /// Another node for the same owner, checking shares with `timing`.
            async fn another_node(&self, timing: StatusTiming) -> World {
                let (node_id, addr, router) = serve(timing).await;
                let cert = DeviceCert::issue(&self.owner, &self.device_ep.id().to_string(), "test", "test", now_ms());
                let device = NodeClient::connect(&self.device_ep, addr.clone(), &cert).await.unwrap();
                device.claim(CODE).await.unwrap();
                World {
                    node_id,
                    addr,
                    router,
                    owner: self.owner.clone(),
                    device,
                    device_ep: self.device_ep.clone(),
                    home: self.home.clone(),
                }
            }
        }

        async fn serve(timing: StatusTiming) -> (String, EndpointAddr, Router) {
            let dir = std::env::temp_dir().join(format!("ursa-share-test-{}", crate::server::new_claim_code()));
            let ep = endpoint().await;
            let node_id = ep.id().to_string();
            let node =
                Node::new(Store::disk(dir), node_id.clone(), CODE.into()).await.unwrap().with_status_timing(timing);
            node.set_endpoint(ep.clone());
            let router = Router::builder(ep.clone()).accept(ALPN, node).spawn();
            (node_id, ep.addr(), router)
        }

        async fn world() -> World {
            let (node_id, addr, router) = serve(StatusTiming::default()).await;
            let owner = std::sync::Arc::new(Account::generate());
            let device_ep = endpoint().await;
            let cert = DeviceCert::issue(&owner, &device_ep.id().to_string(), "test", "test", now_ms());
            let device = NodeClient::connect(&device_ep, addr.clone(), &cert).await.unwrap();
            device.claim(CODE).await.unwrap();
            let mut w = World { node_id, addr, router, owner, device, device_ep, home: Vec::new() };
            w.home = vec![w.node_ref()];
            w
        }

        /// A share its home node (this one) answers for, for an hour.
        async fn live_share(w: &World) -> ShareId {
            let share = ShareSecret::generate().id();
            w.device.share_live(share, now_ms() + 3_600_000).await.unwrap();
            share
        }

        fn grant(w: &World, share: ShareId, audience: &str, ids: Vec<ObjectId>, max_bytes: u64) -> ShareGrant {
            let now = now_ms();
            ShareGrant::issue(
                &w.owner,
                GrantBody {
                    v: 0,
                    share,
                    account: w.owner.public().clone(),
                    node: w.node_id.clone(),
                    audience: audience.into(),
                    home: w.home.clone(),
                    not_before_ms: now - 1000,
                    expires_ms: now + 3_600_000,
                    ids,
                    max_bytes,
                },
            )
        }

        async fn refused<T: std::fmt::Debug>(r: anyhow::Result<T>, why: &str) {
            let e = format!("{:#}", r.expect_err(why));
            assert!(e.contains(why), "expected {why:?}, got {e:?}");
        }

        /// A device of `who`'s, connected and authenticated; its endpoint must outlive the client.
        async fn device_of(w: &World, who: &Account) -> (Endpoint, NodeClient) {
            let ep = endpoint().await;
            let cert = DeviceCert::issue(who, &ep.id().to_string(), "test", "test", now_ms());
            let c = NodeClient::connect(&ep, w.addr.clone(), &cert).await.unwrap();
            (ep, c)
        }

        fn album_grant(w: &World, feed: ShareId, readers: Vec<AccountId>, rev: i64, ids: Vec<ObjectId>) -> AlbumGrant {
            let now = now_ms();
            let body = AlbumGrantBody {
                v: 0,
                feed,
                account: w.owner.public().clone(),
                node: w.node_id.clone(),
                readers,
                home: w.home.clone(),
                not_before_ms: now - 60_000,
                expires_ms: now + 3_600_000,
                rev,
                ids,
            };
            AlbumGrant::issue(&w.owner, body)
        }

        #[tokio::test]
        async fn an_album_is_for_its_readers_only_and_ends_at_once() {
            let w = world().await;
            let (reader, outsider) = (Account::generate(), Account::generate());
            let ((_re, r), (_oe, o)) = (device_of(&w, &reader).await, device_of(&w, &outsider).await);
            let feed = feed_id(&ShareId([7; 32]), &w.owner.id());
            let body = b"sealed".to_vec();
            w.device.share_live(feed, now_ms() + 3_600_000).await.unwrap();
            let f = AlbumFeed::issue(&w.owner, feed, 5, vec![reader.id()], &body);
            w.device.album_put(&f, &body).await.unwrap();
            assert!(w.device.album_put(&f, &body).await.is_err(), "not over one as new");
            assert!(r.album_put(&f, &body).await.is_err(), "nor by anyone else");

            let me = w.owner.id();
            assert_eq!(r.album_get(me, feed, None).await.unwrap(), Some((f.clone(), Some(body))));
            assert_eq!(r.album_get(me, feed, Some(5)).await.unwrap(), Some((f, None)), "nothing new");
            assert_eq!(o.album_get(me, feed, None).await.unwrap(), None, "an outsider is told of no such feed");

            // Two parts of one publishing add up; a later one replaces them.
            let (x, y, z) = (b"x".to_vec(), b"y".to_vec(), b"z".to_vec());
            for b in [&x, &y, &z] {
                w.device.put(ObjectId::of(b), b).await.unwrap();
            }
            let ids = |b: &Vec<u8>| vec![ObjectId::of(b)];
            r.album_grant(&album_grant(&w, feed, vec![reader.id()], 1, ids(&x))).await.unwrap();
            r.album_grant(&album_grant(&w, feed, vec![reader.id()], 1, ids(&y))).await.unwrap();
            assert_eq!(r.get_shared(feed, ObjectId::of(&x)).await.unwrap(), x);
            assert_eq!(r.get_shared(feed, ObjectId::of(&y)).await.unwrap(), y);
            assert!(r.get_shared(feed, ObjectId::of(&z)).await.is_err(), "not in the album");
            r.album_grant(&album_grant(&w, feed, vec![reader.id()], 2, ids(&y))).await.unwrap();
            assert!(r.get_shared(feed, ObjectId::of(&x)).await.is_err(), "taken out since");
            let theirs = album_grant(&w, feed, vec![reader.id()], 2, ids(&y));
            assert!(o.album_grant(&theirs).await.is_err(), "a stolen grant is useless");

            w.device.album_end(feed).await.unwrap();
            assert!(r.get_shared(feed, ObjectId::of(&y)).await.is_err(), "ended for a connection already open");
            assert_eq!(r.album_get(me, feed, None).await.unwrap(), None);
            assert!(r.album_grant(&theirs).await.is_err());
            assert!(w.device.share_live(feed, now_ms() + 1000).await.is_err(), "for good");
        }

        #[tokio::test]
        async fn album_offers_and_certificates_reach_whom_they_should() {
            let w = world().await;
            let (friend, other, early) = (Account::generate(), Account::generate(), Account::generate());
            w.device.grant(friend.id(), 1000).await.unwrap();
            assert_eq!(w.device.account_cert(friend.id()).await.unwrap(), None, "not seen yet");
            let ((_fe, f), (_oe, o)) = (device_of(&w, &friend).await, device_of(&w, &other).await);
            // Connected before it was granted anything: kept when it next asks for offers.
            let (_ee, e) = device_of(&w, &early).await;
            w.device.grant(early.id(), 1000).await.unwrap();
            assert_eq!(w.device.account_cert(early.id()).await.unwrap(), None);
            assert!(e.album_offers().await.unwrap().is_empty());
            assert!(w.device.account_cert(early.id()).await.unwrap().is_some());
            let cert = w.device.account_cert(friend.id()).await.unwrap().expect("kept when it connected");
            assert_eq!(&cert.account, friend.public());
            assert!(o.album_offers().await.unwrap().is_empty());
            assert_eq!(w.device.account_cert(other.id()).await.unwrap(), None, "strangers are not kept");
            assert!(f.account_cert(other.id()).await.is_err(), "for the owner to ask");

            let body = OfferBody {
                key: AlbumKey::generate(),
                role: AlbumRole::Viewer,
                name: "Trip".into(),
                changed_ms: 1,
                since_ms: 1,
            };
            let album = "a1".to_string();
            let offer = AlbumOffer::issue(&w.owner, &album, friend.public(), &body).unwrap();
            assert!(f.album_offer(&album, vec![offer.clone()]).await.is_err(), "only an owner offers here");
            w.device.album_offer(&album, vec![offer.clone()]).await.unwrap();
            assert_eq!(f.album_offers().await.unwrap(), vec![offer]);
            assert!(o.album_offers().await.unwrap().is_empty());
            w.device.album_offer(&album, vec![]).await.unwrap();
            assert!(f.album_offers().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn strangers_knock_only_at_open_doors() {
            use ursa_core::albums::{AlbumDoor, MAX_KNOCK};
            let w = world().await;
            let (ann, ben) = (Account::generate(), Account::generate());
            let ((_ae, a), (_be, b)) = (device_of(&w, &ann).await, device_of(&w, &ben).await);
            let (owner, door, shut) = (w.owner.id(), ShareId([7; 32]), ShareId([8; 32]));
            let until_ms = now_ms() + 60_000;
            assert!(a.album_knock(owner, door, vec![1]).await.is_err(), "nothing is open yet");
            assert!(a.album_doors(vec![]).await.is_err(), "for the owner to say");
            let open = vec![AlbumDoor { id: door, until_ms }, AlbumDoor { id: shut, until_ms: now_ms() - 1 }];
            assert!(w.device.album_doors(open.clone()).await.unwrap().is_empty());

            a.album_knock(owner, door, vec![1]).await.unwrap();
            a.album_knock(owner, door, vec![2]).await.unwrap();
            b.album_knock(owner, door, vec![3]).await.unwrap();
            assert!(b.album_knock(owner, shut, vec![3]).await.is_err(), "it has expired");
            assert!(b.album_knock(ben.id(), door, vec![3]).await.is_err(), "he owns nothing here");
            assert!(b.album_knock(owner, door, vec![0; MAX_KNOCK + 1]).await.is_err(), "too much");

            let mut at: Vec<_> = w.device.album_doors(open.clone()).await.unwrap();
            at.sort_by_key(|k| k.sealed.clone());
            let seen: Vec<_> = at.iter().map(|k| (k.cert.account.id, k.sealed.clone())).collect();
            assert_eq!(seen, [(ann.id(), vec![2]), (ben.id(), vec![3])], "the last from each");

            // Let in: her keys are kept. Turned down: his are not.
            assert!(b.album_answered(door, ann.id(), None).await.is_err(), "not for him to say");
            w.device.album_answered(door, ann.id(), Some(&at[0].cert)).await.unwrap();
            w.device.album_answered(door, ben.id(), None).await.unwrap();
            assert!(w.device.album_doors(open).await.unwrap().is_empty());
            assert_eq!(&w.device.account_cert(ann.id()).await.unwrap().unwrap().account, ann.public());
            assert!(w.device.account_cert(ben.id()).await.unwrap().is_none());

            // Closing a door drops who was at it.
            b.album_knock(owner, door, vec![3]).await.unwrap();
            assert!(w.device.album_doors(vec![]).await.unwrap().is_empty());
            assert!(b.album_knock(owner, door, vec![3]).await.is_err());
        }

        #[tokio::test]
        async fn a_gateway_gets_exactly_what_its_grant_names() {
            let w = world().await;
            let (x, y) = (b"shard x".to_vec(), b"shard y, not shared".to_vec());
            let (xid, yid) = (ObjectId::of(&x), ObjectId::of(&y));
            w.device.put(xid, &x).await.unwrap();
            w.device.put(yid, &y).await.unwrap();
            let share = live_share(&w).await;

            let gw_ep = endpoint().await;
            let gw = NodeClient::connect_anonymous(&gw_ep, w.addr.clone()).await.unwrap();
            refused(gw.get_shared(share, xid).await, "present a grant").await;

            gw.share_grant(&grant(&w, share, &gw_ep.id().to_string(), vec![xid], 2 * x.len() as u64)).await.unwrap();
            assert_eq!(gw.get_shared(share, xid).await.unwrap(), x);
            refused(gw.get_shared(share, yid).await, "does not cover").await;
            // Nothing an account could do.
            refused(gw.get(xid).await, "authenticate first").await;
            refused(gw.list().await, "authenticate first").await;
            refused(gw.head_get().await, "authenticate first").await;

            // The byte budget: twice the share, then no more.
            assert_eq!(gw.get_shared(share, xid).await.unwrap(), x);
            refused(gw.get_shared(share, xid).await, "budget").await;
        }

        #[tokio::test]
        async fn a_stolen_grant_is_useless_elsewhere() {
            let w = world().await;
            let x = b"shard x".to_vec();
            let xid = ObjectId::of(&x);
            w.device.put(xid, &x).await.unwrap();
            let share = live_share(&w).await;
            let gw_ep = endpoint().await;
            let g = grant(&w, share, &gw_ep.id().to_string(), vec![xid], 1 << 20);

            let thief_ep = endpoint().await;
            let thief = NodeClient::connect_anonymous(&thief_ep, w.addr.clone()).await.unwrap();
            refused(thief.share_grant(&g).await, "another endpoint").await;
            refused(thief.get_shared(share, xid).await, "present a grant").await;

            // Nor can it widen one.
            let mut wider = grant(&w, share, &thief_ep.id().to_string(), vec![xid], 1 << 20);
            wider.body.max_bytes = u64::MAX;
            refused(thief.share_grant(&wider).await, "signature").await;
        }

        #[tokio::test]
        async fn stopping_a_share_cuts_off_a_live_gateway() {
            let w = world().await;
            let x = b"shard x".to_vec();
            let xid = ObjectId::of(&x);
            w.device.put(xid, &x).await.unwrap();
            let share = live_share(&w).await;
            let gw_ep = endpoint().await;
            let gw = NodeClient::connect_anonymous(&gw_ep, w.addr.clone()).await.unwrap();
            let g = grant(&w, share, &gw_ep.id().to_string(), vec![xid], 1 << 20);
            gw.share_grant(&g).await.unwrap();
            assert_eq!(gw.get_shared(share, xid).await.unwrap(), x);

            w.device.revoke_share(share).await.unwrap();
            refused(gw.get_shared(share, xid).await, "stopped").await;
            refused(gw.share_grant(&g).await, "stopped").await;
            // An anonymous connection cannot stop anything.
            refused(gw.revoke_share(share).await, "authenticate first").await;
        }

        #[tokio::test]
        async fn grants_from_strangers_are_refused() {
            let w = world().await;
            let stranger = Account::generate();
            let gw_ep = endpoint().await;
            let gw = NodeClient::connect_anonymous(&gw_ep, w.addr.clone()).await.unwrap();
            let mut g = grant(&w, ShareSecret::generate().id(), &gw_ep.id().to_string(), vec![ObjectId::of(b"x")], 1);
            g = ShareGrant::issue(&stranger, g.body);
            refused(gw.share_grant(&g).await, "does not store for that account").await;
        }

        #[tokio::test]
        async fn a_share_its_home_node_was_never_told_of_is_refused() {
            let w = world().await;
            let x = b"shard x".to_vec();
            let xid = ObjectId::of(&x);
            w.device.put(xid, &x).await.unwrap();
            let share = ShareSecret::generate().id();
            let gw_ep = endpoint().await;
            let gw = NodeClient::connect_anonymous(&gw_ep, w.addr.clone()).await.unwrap();
            refused(gw.share_grant(&grant(&w, share, &gw_ep.id().to_string(), vec![xid], 1 << 20)).await, "stopped")
                .await;
            // Only an authenticated owner can make one live; anyone may ask.
            refused(gw.share_live(share, now_ms() + 60_000).await, "authenticate first").await;
            assert!(!gw.share_status(w.owner.id(), share).await.unwrap());
            w.device.share_live(share, now_ms() + 60_000).await.unwrap();
            assert!(gw.share_status(w.owner.id(), share).await.unwrap());
            // A stopped share cannot be made live again.
            w.device.revoke_share(share).await.unwrap();
            assert!(!gw.share_status(w.owner.id(), share).await.unwrap());
            refused(w.device.share_live(share, now_ms() + 60_000).await, "stopped").await;
        }

        #[tokio::test]
        async fn stopping_a_share_on_its_home_node_reaches_the_other_nodes() {
            let home = world().await;
            let timing = StatusTiming { check_every_ms: 200, retry_ms: 0, ..StatusTiming::default() };
            let pool = home.another_node(timing).await;
            let x = b"shard x".to_vec();
            let xid = ObjectId::of(&x);
            pool.device.put(xid, &x).await.unwrap();
            let share = ShareSecret::generate().id();
            let gw_ep = endpoint().await;
            let gw = NodeClient::connect_anonymous(&gw_ep, pool.addr.clone()).await.unwrap();
            let g = grant(&pool, share, &gw_ep.id().to_string(), vec![xid], 1 << 20);

            // The home node has not been told: the pool node refuses, and asks again later.
            refused(gw.share_grant(&g).await, "stopped").await;
            home.device.share_live(share, now_ms() + 3_600_000).await.unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
            gw.share_grant(&g).await.unwrap();
            assert_eq!(gw.get_shared(share, xid).await.unwrap(), x);

            // Stopped on the home node alone: the pool node serves out its cached answer, then refuses.
            home.device.revoke_share(share).await.unwrap();
            assert_eq!(gw.get_shared(share, xid).await.unwrap(), x);
            tokio::time::sleep(Duration::from_millis(250)).await;
            refused(gw.get_shared(share, xid).await, "stopped").await;
        }

        #[tokio::test]
        async fn with_the_home_node_gone_a_share_ends_after_the_grace() {
            let home = world().await;
            let timing = StatusTiming {
                check_every_ms: 100,
                grace_ms: 1500,
                retry_ms: 0,
                ask_timeout: Duration::from_millis(300),
            };
            let pool = home.another_node(timing).await;
            let x = b"shard x".to_vec();
            let xid = ObjectId::of(&x);
            pool.device.put(xid, &x).await.unwrap();
            let share = live_share(&home).await;
            let gw_ep = endpoint().await;
            let gw = NodeClient::connect_anonymous(&gw_ep, pool.addr.clone()).await.unwrap();
            gw.share_grant(&grant(&pool, share, &gw_ep.id().to_string(), vec![xid], 1 << 20)).await.unwrap();

            home.router.shutdown().await.unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            // Unanswered, but inside the grace.
            assert_eq!(gw.get_shared(share, xid).await.unwrap(), x);
            tokio::time::sleep(Duration::from_millis(1500)).await;
            refused(gw.get_shared(share, xid).await, "cannot confirm").await;
        }
    }
}
