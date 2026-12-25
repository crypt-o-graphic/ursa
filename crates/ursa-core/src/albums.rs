//! Albums: a view over the library's files, and sharing one with other accounts
//! (`docs/design.md`, "Shared albums").
//!
//! **An album** is a record in the library index: a name and which files are in it. A file can be
//! in any number of them, and leaving one deletes nothing. Merges as folders do: the newest change
//! to each part wins, and deleting the album is final.
//!
//! **A shared album** has a key, made anew for each *epoch*. Everyone who may add to it publishes
//! their own **feed** on their own home nodes: their files in the album, where the pieces are, and
//! grants for the nodes holding them, sealed under the album key. Nobody writes to anyone else's
//! storage, so there is nothing to merge between people. The owner's feed also says who is in the
//! album and what each may do. The owner gives each person the key in an **offer** sealed to their
//! X-Wing key. Taking someone out starts a new epoch, which they get no key or grant for.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::account::{Account, AccountId, AccountPublic, DeviceCert, HybridSig, seal_to};
use crate::coding::Code;
use crate::head::{LibraryIndex, NodeRef};
use crate::id::hex32;
use crate::manifest::{ChunkRef, FileManifest, ShardSet};
use crate::share::{CLOCK_SKEW_MS, MAX_GRANT_HOMES, MAX_GRANT_IDS, ShareId, SharedFile};
use crate::{Error, ObjectId, Result};

pub const VERSION: u32 = 1;

/// An album's id: 16 random bytes, hex.
pub type AlbumId = String;

pub fn new_album_id() -> AlbumId {
    crate::folders::new_folder_id()
}

// ---------------------------------------------------------------------------------------------
// Albums in the index

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Album {
    pub name: String,
    pub created_ms: i64,
    /// The file on its front; `None`: the newest in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<ObjectId>,
    /// When its name or cover last changed, ms; the newest wins a merge.
    #[serde(default)]
    pub changed_ms: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// What this account adds to someone else's album ([`joined_id`]), rather than an album of
    /// its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub joined: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub items: BTreeMap<ObjectId, AlbumItem>,
    /// Fields from a newer version, kept so writing the index here does not drop them.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AlbumItem {
    /// When it was last put in or taken out, ms; the newest wins a merge.
    pub changed_ms: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

impl Album {
    pub(crate) fn merge(&mut self, other: &Album) {
        self.deleted |= other.deleted;
        self.joined |= other.joined;
        if (other.changed_ms, &other.name, &other.cover) > (self.changed_ms, &self.name, &self.cover) {
            self.name = other.name.clone();
            self.cover = other.cover;
            self.changed_ms = other.changed_ms;
        }
        for (id, i) in &other.items {
            let mine = self.items.entry(*id).or_insert_with(|| i.clone());
            if *i > *mine {
                *mine = i.clone();
            }
        }
    }
}

impl LibraryIndex {
    /// Adds an album, or changes its name.
    pub fn name_album(&mut self, id: &AlbumId, name: &str, now_ms: i64) {
        let a = self.albums.entry(id.clone()).or_insert_with(|| Album { created_ms: now_ms, ..Album::default() });
        a.name = name.to_string();
        a.changed_ms = now_ms.max(a.changed_ms + 1);
    }

    pub fn delete_album(&mut self, id: &AlbumId) {
        if let Some(a) = self.albums.get_mut(id) {
            a.deleted = true;
            a.items.clear();
        }
    }

    pub fn set_album_cover(&mut self, id: &AlbumId, cover: Option<ObjectId>, now_ms: i64) {
        if let Some(a) = self.albums.get_mut(id) {
            a.cover = cover;
            a.changed_ms = now_ms.max(a.changed_ms + 1);
        }
    }

    /// Puts a file in an album, or takes it out.
    pub fn put_in_album(&mut self, id: &AlbumId, file: ObjectId, in_it: bool, now_ms: i64) {
        if let Some(a) = self.albums.get_mut(id) {
            let i = a.items.entry(file).or_insert(AlbumItem { changed_ms: 0, removed: true });
            if i.removed == in_it {
                *i = AlbumItem { changed_ms: now_ms.max(i.changed_ms + 1), removed: !in_it };
            }
        }
    }

    /// The files in an album that are still in the library, with when each was put in.
    pub fn album_files(&self, id: &AlbumId) -> Vec<(ObjectId, i64)> {
        let Some(a) = self.albums.get(id).filter(|a| !a.deleted) else { return Vec::new() };
        a.items
            .iter()
            .filter(|(f, i)| !i.removed && self.entries.get(f).is_some_and(|e| !e.deleted))
            .map(|(f, i)| (*f, i.changed_ms))
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Sharing one: who, and the key

/// The id an account knows someone else's album by. Not the owner's own id for it: that is the
/// owner's to choose, and choosing the id of one of this account's albums would have published it.
pub fn joined_id(owner: &AccountId, album: &str) -> AlbumId {
    let mut material = owner.0.to_vec();
    material.extend_from_slice(album.as_bytes());
    hex::encode(&blake3::derive_key("ursa v1 joined album id", &material)[..16])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlbumRole {
    Owner,
    /// Adds their own files, stored on their own nodes.
    Contributor,
    Viewer,
}

/// Someone in a shared album, as its owner lists them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumMember {
    pub account: AccountId,
    pub name: String,
    pub role: AlbumRole,
    /// Their home nodes: where their feed is, if they may add.
    pub nodes: Vec<NodeRef>,
    /// When they were let in, ms.
    #[serde(default)]
    pub since_ms: i64,
}

/// What everyone in a shared album holds: which epoch it is in, and that epoch's key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumKey {
    /// Names the epoch; [`feed_id`] derives each person's feed from it.
    pub epoch: ShareId,
    #[serde(with = "hex32")]
    pub key: [u8; 32],
}

impl std::fmt::Debug for AlbumKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AlbumKey({})", self.epoch.short())
    }
}

impl AlbumKey {
    pub fn generate() -> Self {
        let (mut epoch, mut key) = ([0u8; 32], [0u8; 32]);
        getrandom::fill(&mut epoch).expect("OS randomness");
        getrandom::fill(&mut key).expect("OS randomness");
        Self { epoch: ShareId(epoch), key }
    }

    fn body_key(&self, writer: &AccountId, nonce: &[u8; 16]) -> [u8; 32] {
        let mut material = self.key.to_vec();
        material.extend_from_slice(&writer.0);
        material.extend_from_slice(nonce);
        blake3::derive_key("ursa v1 album feed key", &material)
    }
}

/// The name of `writer`'s feed in an epoch: what nodes and grants know it by.
pub fn feed_id(epoch: &ShareId, writer: &AccountId) -> ShareId {
    let mut material = epoch.0.to_vec();
    material.extend_from_slice(&writer.0);
    ShareId(blake3::derive_key("ursa v1 album feed id", &material))
}

/// A shared album as an account remembers it (in its sealed head).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedAlbum {
    /// In the owner's account the album's id; in anyone else's, [`joined_id`].
    pub album: AlbumId,
    pub key: AlbumKey,
    /// This account's part in it.
    pub role: AlbumRole,
    /// The owner, as this account knows them.
    pub owner: AccountId,
    /// The album's name when last seen (the owner's index has the real one).
    pub name: String,
    /// When the owner last changed the name, the key or the people, ms: an older offer is stale.
    pub changed_ms: i64,
    /// When this account was let in, ms.
    #[serde(default)]
    pub since_ms: i64,
    /// What the owner calls themself and the nodes their feed is on, for an album joined with an
    /// invite link: the owner need not be a friend.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_nodes: Vec<NodeRef>,
    /// Everyone else in it. Kept by the owner; others read it from the owner's feed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<AlbumMember>,
}

/// A feed that ended (its key was replaced, or sharing it stopped), until every home node has
/// been told.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndedFeed {
    pub feed: ShareId,
    pub ended_ms: i64,
    /// The owner's album whose offers go too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<AlbumId>,
}

const OFFER_CONTEXT: &str = "ursa album offer v1";

/// An album's key on its way to one person: sealed to them, signed by the owner. It waits on the
/// owner's home nodes, which show each account only its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumOffer {
    pub album: AlbumId,
    pub to: AccountId,
    pub from: AccountPublic,
    /// [`OfferBody`], sealed to `to`'s X-Wing key.
    #[serde(with = "crate::account::b64")]
    pub sealed: Vec<u8>,
    pub sig: HybridSig,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferBody {
    pub key: AlbumKey,
    pub role: AlbumRole,
    pub name: String,
    /// As in [`SharedAlbum`].
    pub changed_ms: i64,
    pub since_ms: i64,
}

impl AlbumOffer {
    pub fn issue(owner: &Account, album: &AlbumId, to: &AccountPublic, body: &OfferBody) -> Result<Self> {
        let context = Self::context(album, &to.id, &owner.id());
        let sealed = seal_to(&to.xwing, &serde_json::to_vec(body).expect("json"), &context)?;
        let sig = owner.sign(OFFER_CONTEXT, &Self::message(&context, &sealed));
        Ok(Self { album: album.clone(), to: to.id, from: owner.public().clone(), sealed, sig })
    }

    /// Opens an offer made to `me` by `owner`; anyone else's is refused.
    pub fn open(&self, me: &Account, owner: &AccountId) -> Result<OfferBody> {
        let context = Self::context(&self.album, &self.to, &self.from.id);
        if self.to != me.id()
            || self.from.id != *owner
            || !self.from.verify(OFFER_CONTEXT, &Self::message(&context, &self.sealed), &self.sig)
        {
            return Err(Error::Malformed("album offer"));
        }
        serde_json::from_slice(&me.open_sealed(&self.sealed, &context)?).map_err(|_| Error::Malformed("album offer"))
    }

    fn context(album: &AlbumId, to: &AccountId, from: &AccountId) -> Vec<u8> {
        let mut c = b"ursa album offer v1\0".to_vec();
        c.extend_from_slice(&to.0);
        c.extend_from_slice(&from.0);
        c.extend_from_slice(album.as_bytes());
        c
    }

    fn message(context: &[u8], sealed: &[u8]) -> Vec<u8> {
        let mut m = blake3::hash(context).as_bytes().to_vec();
        m.extend_from_slice(blake3::hash(sealed).as_bytes());
        m
    }
}

// ---------------------------------------------------------------------------------------------
// Invite links: letting in someone who is not a friend
//
// A link carries a secret and where the owner's nodes are. While it is open, those nodes hold a
// *door* named by a hash of the secret. Whoever has the link leaves a *knock* at it: their
// certificate and, sealed under the secret, their name and nodes. The owner's app lets them in
// (then they are a member like any other, offered the album's key) or not. The nodes learn who
// knocked and never the secret, the album's name or its key.

const KNOCK_AAD: &[u8] = b"ursa album knock v1";
const CODE_PREFIX: &str = "ursa-album:";
/// Most sealed bytes in a knock: a name, and a few nodes with their tickets.
pub const MAX_KNOCK: usize = 8 << 10;
/// The longest an invite link may last.
pub const MAX_INVITE_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// What the link itself says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteCode {
    pub v: u32,
    /// The album's id in the owner's account.
    pub album: AlbumId,
    pub name: String,
    pub owner: AccountId,
    pub owner_name: String,
    pub nodes: Vec<NodeRef>,
    #[serde(with = "hex32")]
    pub secret: [u8; 32],
    pub role: AlbumRole,
    pub expires_ms: i64,
}

impl InviteCode {
    pub fn encode(&self) -> String {
        use base64::Engine;
        let json = serde_json::to_vec(self).expect("json");
        format!("{CODE_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json))
    }

    /// Whether `s` is meant as one, whole or not.
    pub fn looks_like(s: &str) -> bool {
        s.trim().starts_with(CODE_PREFIX)
    }

    pub fn decode(s: &str) -> Result<Self> {
        use base64::Engine;
        let bad = || Error::Malformed("album invite");
        let b = s.trim().strip_prefix(CODE_PREFIX).ok_or_else(bad)?;
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b).map_err(|_| bad())?;
        let c: Self = serde_json::from_slice(&json).map_err(|_| bad())?;
        if c.v != VERSION {
            return Err(Error::Version(c.v));
        }
        if c.role == AlbumRole::Owner || c.nodes.is_empty() || c.nodes.len() > MAX_GRANT_HOMES {
            return Err(bad());
        }
        Ok(c)
    }
}

/// The name nodes know an invite link by.
pub fn door_id(secret: &[u8; 32]) -> ShareId {
    ShareId(blake3::derive_key("ursa v1 album door", secret))
}

/// "Take knocks at this door until then", kept by the owner's home nodes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumDoor {
    pub id: ShareId,
    pub until_ms: i64,
}

/// Someone at a door, waiting on the owner's home node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumKnock {
    pub door: ShareId,
    /// What they authenticated to the node with.
    pub cert: DeviceCert,
    /// [`KnockBody`], sealed under the link's secret.
    #[serde(with = "crate::account::b64")]
    pub sealed: Vec<u8>,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnockBody {
    pub name: String,
    /// Their home nodes: where their part of the album will be, if they may add.
    pub nodes: Vec<NodeRef>,
}

impl KnockBody {
    /// Bound to who knocks, so it is no use under another account.
    pub fn seal(&self, secret: &[u8; 32], who: &AccountId) -> Vec<u8> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).expect("OS randomness");
        let json = serde_json::to_vec(self).expect("json");
        let mut out = nonce.to_vec();
        out.extend_from_slice(&crate::crypto::seal_with(&Self::key(secret, who, &nonce), &json, KNOCK_AAD));
        out
    }

    pub fn open(secret: &[u8; 32], who: &AccountId, sealed: &[u8]) -> Result<Self> {
        let bad = || Error::Malformed("album knock");
        if sealed.len() < 16 + crate::crypto::TAG_LEN || sealed.len() > MAX_KNOCK {
            return Err(bad());
        }
        let nonce: [u8; 16] = sealed[..16].try_into().unwrap();
        let json = crate::crypto::open_with(&Self::key(secret, who, &nonce), &sealed[16..], KNOCK_AAD)?;
        let b: Self = serde_json::from_slice(&json).map_err(|_| bad())?;
        if b.nodes.len() > MAX_GRANT_HOMES || b.name.chars().count() > 200 {
            return Err(bad());
        }
        Ok(b)
    }

    fn key(secret: &[u8; 32], who: &AccountId, nonce: &[u8; 16]) -> [u8; 32] {
        let mut material = secret.to_vec();
        material.extend_from_slice(&who.0);
        material.extend_from_slice(nonce);
        blake3::derive_key("ursa v1 album knock key", &material)
    }
}

/// An invite link as its owner remembers it (in the sealed head).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumLink {
    pub album: AlbumId,
    #[serde(with = "hex32")]
    pub secret: [u8; 32],
    pub role: AlbumRole,
    pub created_ms: i64,
    pub expires_ms: i64,
    /// How many people it may let in; `None`: any number until it expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uses: Option<u32>,
    /// Whether the owner says yes to each person.
    pub approve: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joined: Vec<AccountId>,
    /// People it no longer works for: turned down, or taken out of the album.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<AccountId>,
}

impl std::fmt::Debug for AlbumLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AlbumLink({})", self.door().short())
    }
}

impl AlbumLink {
    pub fn door(&self) -> ShareId {
        door_id(&self.secret)
    }

    pub fn is_open(&self, now_ms: i64) -> bool {
        now_ms < self.expires_ms && self.uses.is_none_or(|u| (self.joined.len() as u64) < u64::from(u))
    }
}

/// An album this account asked to be let in to, until its owner's offer comes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedAlbum {
    /// [`joined_id`].
    pub album: AlbumId,
    pub name: String,
    pub owner: AccountId,
    pub owner_name: String,
    pub nodes: Vec<NodeRef>,
    pub asked_ms: i64,
    /// When to stop looking for an answer.
    pub until_ms: i64,
}

// ---------------------------------------------------------------------------------------------
// Feeds

const FEED_CONTEXT: &str = "ursa album feed v1";
const FEED_AAD: &[u8] = b"ursa album feed body v1";
const ALBUM_GRANT_CONTEXT: &str = "ursa album grant v1";
/// The longest an album grant may live. Longer than a link's: a grant is only good while a home
/// node of its account says the feed is live, so the end is a backstop, and a contributor who does
/// not open Ursa for months keeps their photos in the album.
pub const MAX_ALBUM_GRANT_MS: i64 = 366 * 24 * 60 * 60 * 1000;
/// Largest sealed chunk a feed may name: well over what the chunker makes.
const MAX_SEALED: u64 = 64 << 20;
/// Most people in one album.
pub const MAX_ALBUM_READERS: usize = 200;

/// A file in a feed: how to decrypt it, and where its pieces are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedItem {
    /// The file's id in its owner's library: a name for it in the album, nothing more.
    pub id: ObjectId,
    pub added_ms: i64,
    pub file: SharedFile,
    /// Where each of `file.chunks` is, then the thumbnail.
    pub at: Vec<ShardSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_at: Option<ShardSet>,
}

impl FeedItem {
    /// `None` for a file stored the old way (whole, on the home node), which nobody else can read.
    pub fn from_manifest(id: ObjectId, added_ms: i64, name: &str, m: &FileManifest) -> Option<Self> {
        let mut file = SharedFile::from_manifest(m, "");
        file.name = name.to_string();
        let at = |c: &ChunkRef| c.shards.clone();
        let thumb_at = m.thumb.as_ref().and_then(at);
        if thumb_at.is_none() {
            file.thumb = None;
        }
        Some(Self { id, added_ms, file, at: m.chunks.iter().map(at).collect::<Option<_>>()?, thumb_at })
    }

    pub fn sets(&self) -> impl Iterator<Item = &ShardSet> {
        self.at.iter().chain(self.thumb_at.iter())
    }
}

/// What a feed says, sealed under the album key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedBody {
    pub v: u32,
    /// Of what is in it, without the grants: whether it needs publishing again.
    pub digest: String,
    pub items: Vec<FeedItem>,
    /// How to reach the nodes the pieces are on.
    pub nodes: Vec<NodeRef>,
    pub grants: Vec<AlbumGrant>,
    /// When the grants end, ms.
    pub until_ms: i64,
    /// The owner's feed only: the album's name, its cover and who is in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<AlbumAbout>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumAbout {
    pub name: String,
    pub created_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<ObjectId>,
    pub owner_name: String,
    /// The owner's home nodes now, for members who don't have the owner as a friend.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_nodes: Vec<NodeRef>,
    pub members: Vec<AlbumMember>,
}

impl FeedBody {
    pub fn seal(&self, key: &AlbumKey, writer: &AccountId) -> Vec<u8> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).expect("OS randomness");
        let json = serde_json::to_vec(self).expect("feed serializes");
        let mut out = nonce.to_vec();
        out.extend_from_slice(&crate::crypto::seal_with(&key.body_key(writer, &nonce), &json, FEED_AAD));
        out
    }

    pub fn open(key: &AlbumKey, writer: &AccountId, sealed: &[u8]) -> Result<Self> {
        if sealed.len() < 16 + crate::crypto::TAG_LEN {
            return Err(Error::Malformed("album feed"));
        }
        let nonce: [u8; 16] = sealed[..16].try_into().unwrap();
        let json = crate::crypto::open_with(&key.body_key(writer, &nonce), &sealed[16..], FEED_AAD)?;
        let b: Self = serde_json::from_slice(&json).map_err(|_| Error::Malformed("album feed"))?;
        if b.v != VERSION {
            return Err(Error::Version(b.v));
        }
        if b.items.iter().flat_map(FeedItem::sets).any(|s| {
            Code::new(s.code.k, s.code.n).is_err() || s.shards.len() > s.code.n as usize || s.sealed_len > MAX_SEALED
        }) {
            return Err(Error::Malformed("album feed"));
        }
        // Every piece has a place, so a reader can index one by the other.
        if b.items.iter().any(|i| i.at.len() != i.file.chunks.len() || i.thumb_at.is_some() != i.file.thumb.is_some()) {
            return Err(Error::Malformed("album feed"));
        }
        Ok(b)
    }
}

/// A feed as nodes hold it: whose, who may read it, and the hash of the sealed body beside it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumFeed {
    pub v: u32,
    /// [`feed_id`] of the epoch and the account.
    pub id: ShareId,
    pub account: AccountPublic,
    /// Goes up with every change (its time, ms).
    pub seq: i64,
    pub readers: Vec<AccountId>,
    pub body: ObjectId,
    pub sig: HybridSig,
}

#[derive(Serialize)]
struct FeedSigned<'a> {
    v: u32,
    id: &'a ShareId,
    account: &'a AccountId,
    seq: i64,
    readers: &'a [AccountId],
    body: &'a ObjectId,
}

impl AlbumFeed {
    pub fn issue(account: &Account, id: ShareId, seq: i64, readers: Vec<AccountId>, sealed_body: &[u8]) -> Self {
        let mut f = Self {
            v: VERSION,
            id,
            account: account.public().clone(),
            seq,
            readers,
            body: ObjectId::of(sealed_body),
            sig: HybridSig { ed25519: vec![], ml_dsa: vec![] },
        };
        f.sig = account.sign(FEED_CONTEXT, &f.message());
        f
    }

    pub fn verify(&self) -> bool {
        self.v == VERSION
            && self.readers.len() <= MAX_ALBUM_READERS
            && self.account.verify(FEED_CONTEXT, &self.message(), &self.sig)
    }

    fn message(&self) -> Vec<u8> {
        serde_json::to_vec(&FeedSigned {
            v: self.v,
            id: &self.id,
            account: &self.account.id,
            seq: self.seq,
            readers: &self.readers,
            body: &self.body,
        })
        .expect("json")
    }
}

// ---------------------------------------------------------------------------------------------
// Grants: what a node serves to the people in an album

/// The signed part of an [`AlbumGrant`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumGrantBody {
    pub v: u32,
    /// The feed it belongs to: what home nodes answer for, and what stopping it names.
    pub feed: ShareId,
    pub account: AccountPublic,
    pub node: String,
    /// The accounts that may present it.
    pub readers: Vec<AccountId>,
    pub home: Vec<NodeRef>,
    pub not_before_ms: i64,
    pub expires_ms: i64,
    /// Which publishing of the feed it is from; a node adds the ids of grants with one `rev`
    /// together, since a big album's do not fit in one.
    pub rev: i64,
    pub ids: Vec<ObjectId>,
}

/// "Node `node` may give the accounts `readers` these objects of mine", signed by the account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumGrant {
    #[serde(flatten)]
    pub body: AlbumGrantBody,
    pub sig: HybridSig,
}

impl AlbumGrant {
    pub fn issue(account: &Account, mut body: AlbumGrantBody) -> Self {
        body.v = VERSION;
        body.account = account.public().clone();
        let sig = account.sign(ALBUM_GRANT_CONTEXT, &serde_json::to_vec(&body).expect("json"));
        Self { body, sig }
    }

    /// Whether `node` may serve under it to a connection authenticated as `reader`.
    pub fn check(&self, node: &str, reader: &AccountId, now_ms: i64) -> std::result::Result<(), &'static str> {
        let b = &self.body;
        if b.v != VERSION {
            return Err("unsupported grant version");
        }
        if !b.node.eq_ignore_ascii_case(node) {
            return Err("the grant is for another node");
        }
        if !b.readers.contains(reader) {
            return Err("the grant is not for your account");
        }
        if now_ms + CLOCK_SKEW_MS < b.not_before_ms {
            return Err("the grant is not valid yet");
        }
        if now_ms >= b.expires_ms {
            return Err("the grant has expired");
        }
        if b.expires_ms.saturating_sub(b.not_before_ms) > MAX_ALBUM_GRANT_MS {
            return Err("the grant lives longer than a grant may");
        }
        if b.ids.is_empty() || b.ids.len() > MAX_GRANT_IDS || b.readers.len() > MAX_ALBUM_READERS {
            return Err("the grant names no objects, or too many");
        }
        if b.home.is_empty() || b.home.len() > MAX_GRANT_HOMES {
            return Err("the grant names no home node to check it with, or too many");
        }
        if !b.account.verify(ALBUM_GRANT_CONTEXT, &serde_json::to_vec(b).expect("json"), &self.sig) {
            return Err("the grant's signature does not verify");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn index(files: &[&str]) -> (LibraryIndex, Vec<ObjectId>) {
        let mut idx = LibraryIndex::default();
        let ids: Vec<ObjectId> = files.iter().map(|f| ObjectId::of(f.as_bytes())).collect();
        for id in &ids {
            idx.add(*id, 1, None);
        }
        (idx, ids)
    }

    #[test]
    fn an_album_holds_live_files_only_and_deletes_nothing() {
        let (mut idx, f) = index(&["a", "b", "c"]);
        let id = new_album_id();
        idx.name_album(&id, "Summer", 10);
        for x in &f {
            idx.put_in_album(&id, *x, true, 11);
        }
        idx.put_in_album(&id, f[0], false, 12);
        idx.delete(f[1]);
        assert_eq!(idx.album_files(&id), vec![(f[2], 11)]);
        assert!(!idx.entries[&f[0]].deleted, "taking a file out leaves it in the library");
        idx.delete_album(&id);
        assert!(idx.album_files(&id).is_empty());
        assert!(!idx.entries[&f[2]].deleted, "so does deleting the album");
    }

    #[test]
    fn album_changes_on_two_devices_merge() {
        let (mut base, f) = index(&["a", "b", "c"]);
        let id = new_album_id();
        base.name_album(&id, "Summer", 10);
        base.put_in_album(&id, f[0], true, 10);
        let (mut x, mut y) = (base.clone(), base);
        x.put_in_album(&id, f[1], true, 20);
        x.name_album(&id, "Summer 2026", 20);
        y.put_in_album(&id, f[0], false, 21);
        y.put_in_album(&id, f[2], true, 21);
        let (mut a, mut b) = (x.clone(), y.clone());
        a.merge(&y);
        b.merge(&x);
        assert_eq!(a, b, "either order");
        assert_eq!(a.albums[&id].name, "Summer 2026");
        let mut in_it: Vec<ObjectId> = a.album_files(&id).into_iter().map(|(f, _)| f).collect();
        in_it.sort();
        let mut want = vec![f[1], f[2]];
        want.sort();
        assert_eq!(in_it, want);
    }

    #[test]
    fn an_index_from_before_albums_reads_and_writes_the_same() {
        let (idx, _) = index(&["a"]);
        let json = serde_json::to_string(&idx).unwrap();
        assert!(!json.contains("albums"));
        assert_eq!(serde_json::from_str::<LibraryIndex>(&json).unwrap(), idx);
    }

    #[test]
    fn an_offer_opens_only_for_whom_it_was_made_by_whom_it_says() {
        let (owner, friend, other) = (Account::generate(), Account::generate(), Account::generate());
        let body = OfferBody {
            key: AlbumKey::generate(),
            role: AlbumRole::Viewer,
            name: "Summer".into(),
            changed_ms: NOW,
            since_ms: NOW,
        };
        let o = AlbumOffer::issue(&owner, &new_album_id(), friend.public(), &body).unwrap();
        assert_eq!(o.open(&friend, &owner.id()).unwrap(), body);
        assert!(o.open(&other, &owner.id()).is_err());
        assert!(o.open(&friend, &other.id()).is_err(), "offered by someone else");
        let mut moved = o.clone();
        moved.album = new_album_id();
        assert!(moved.open(&friend, &owner.id()).is_err(), "moved to another album");
    }

    #[test]
    fn a_feed_opens_with_its_epochs_key_only() {
        let (a, b) = (Account::generate(), Account::generate());
        let key = AlbumKey::generate();
        let body = FeedBody {
            v: VERSION,
            digest: "d".into(),
            items: vec![],
            nodes: vec![],
            grants: vec![],
            until_ms: NOW,
            about: None,
        };
        let sealed = body.seal(&key, &a.id());
        assert_eq!(FeedBody::open(&key, &a.id(), &sealed).unwrap(), body);
        assert!(FeedBody::open(&AlbumKey::generate(), &a.id(), &sealed).is_err(), "the next epoch's");
        assert!(FeedBody::open(&key, &b.id(), &sealed).is_err(), "passed off as another's");

        let f = AlbumFeed::issue(&a, feed_id(&key.epoch, &a.id()), 1, vec![b.id()], &sealed);
        assert!(f.verify());
        let mut wider = f.clone();
        wider.readers.push(Account::generate().id());
        assert!(!wider.verify());
        assert_ne!(feed_id(&key.epoch, &a.id()), feed_id(&key.epoch, &b.id()));
    }

    #[test]
    fn album_grants_are_for_their_readers_and_node() {
        let (a, reader) = (Account::generate(), Account::generate());
        let body = AlbumGrantBody {
            v: 0,
            feed: ShareId([1; 32]),
            account: a.public().clone(),
            node: "aa11".into(),
            readers: vec![reader.id()],
            home: vec![NodeRef { id: "dd44".into(), ticket: None, label: String::new() }],
            not_before_ms: NOW,
            expires_ms: NOW + 1000,
            rev: 1,
            ids: vec![ObjectId::of(b"x")],
        };
        let g = AlbumGrant::issue(&a, body);
        assert_eq!(g.check("AA11", &reader.id(), NOW), Ok(()));
        assert!(g.check("bb22", &reader.id(), NOW).is_err());
        assert!(g.check("aa11", &Account::generate().id(), NOW).is_err());
        assert!(g.check("aa11", &reader.id(), NOW + 1000).is_err());
        let mut wider = g.clone();
        wider.body.ids.push(ObjectId::of(b"y"));
        assert!(wider.check("aa11", &reader.id(), NOW).unwrap_err().contains("signature"));
    }

    #[test]
    fn an_invite_link_survives_the_trip_and_a_knock_is_one_persons() {
        let (owner, ann, ben) = (Account::generate(), Account::generate(), Account::generate());
        let node = NodeRef { id: "n".into(), ticket: None, label: String::new() };
        let c = InviteCode {
            v: VERSION,
            album: new_album_id(),
            name: "Trip".into(),
            owner: owner.id(),
            owner_name: "Olive".into(),
            nodes: vec![node.clone()],
            secret: [5; 32],
            role: AlbumRole::Viewer,
            expires_ms: NOW,
        };
        assert_eq!(InviteCode::decode(&format!("  {}\n", c.encode())).unwrap(), c);
        let cut = c.encode();
        assert!(InviteCode::looks_like(&cut[..30]) && InviteCode::decode(&cut[..cut.len() - 9]).is_err());
        assert!(InviteCode::decode(&InviteCode { role: AlbumRole::Owner, ..c.clone() }.encode()).is_err());

        let b = KnockBody { name: "Ann".into(), nodes: vec![node] };
        let sealed = b.seal(&c.secret, &ann.id());
        assert_eq!(KnockBody::open(&c.secret, &ann.id(), &sealed).unwrap(), b);
        assert!(KnockBody::open(&c.secret, &ben.id(), &sealed).is_err(), "not under another account");
        assert!(KnockBody::open(&[6; 32], &ann.id(), &sealed).is_err(), "not without the link");
    }

    #[test]
    fn a_link_closes_when_used_up_or_expired() {
        let mut l = AlbumLink {
            album: "a".into(),
            secret: [1; 32],
            role: AlbumRole::Viewer,
            created_ms: NOW,
            expires_ms: NOW + 10,
            uses: Some(1),
            approve: true,
            joined: vec![],
            refused: vec![],
        };
        assert!(l.is_open(NOW) && !l.is_open(NOW + 10));
        l.joined.push(Account::generate().id());
        assert!(!l.is_open(NOW));
    }
}
