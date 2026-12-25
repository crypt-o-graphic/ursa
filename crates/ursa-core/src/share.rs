//! Share links: files opened in a browser by someone with no account (`docs/design.md`, "Links
//! for people without Ursa").
//!
//! A link carries one secret, [`ShareSecret`], in its fragment. Everything the recipient needs is
//! derived from it, one way, under separate contexts:
//!
//! - the [`ShareId`], which names the share to the gateway and to nodes;
//! - the **access key**, an Ed25519 key whose public half the gateway keeps; the browser signs the
//!   gateway's challenge with it to open a session, so the key itself never travels;
//! - the **content key**, which opens the [`ShareManifest`] and never leaves the browser.
//!
//! The link reaches nothing else. The share manifest lists chunks as `{id, key, len}` with no
//! shard sets or node ids; where the bytes live is in the [`ShareGrant`]s, which go to the
//! gateway only, each naming one node and the one gateway endpoint that may present it.
//!
//! **Direct download** is the one exception, and the account's choice per link: a [`DirectPermit`]
//! lets the gateway hand an Ursa app that opened the link the grants and a [`DirectPass`] for the
//! app's own endpoint, so the bytes come from the nodes. That app learns the account id and nodes.

use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::Signer;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::account::{Account, AccountPublic, HybridSig};
use crate::id::hex32;
use crate::manifest::{ChunkRef, FileManifest};
use crate::{Error, ObjectId, Result};

pub const VERSION: u32 = 1;

/// The longest a grant may live, and so how long a node keeps a revocation.
pub const MAX_GRANT_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Clock difference tolerated between the device that signed a grant and the node checking it.
pub const CLOCK_SKEW_MS: i64 = 5 * 60 * 1000;
/// Most shard ids one grant may name (keeps a grant well under the protocol's header limit).
pub const MAX_GRANT_IDS: usize = 12_000;
/// Most home nodes one grant may name for the node to ask whether the share is live.
pub const MAX_GRANT_HOMES: usize = 8;

const MANIFEST_AAD: &[u8] = b"ursa share manifest v1";
const OPEN_CONTEXT: &[u8] = b"ursa share open v1";
const GRANT_CONTEXT: &str = "ursa share grant v1";
/// Argon2id for passphrase links: 64 MiB and 3 passes, as for key files. It runs in the
/// recipient's browser (wasm), so it cannot go much higher.
const PASSPHRASE_M_KIB: u32 = 64 * 1024;
const PASSPHRASE_T: u32 = 3;

// ---------------------------------------------------------------------------------------------
// The link secret and what it derives

/// The secret in a link's fragment. Whoever has it can open the share; nobody else is ever sent it.
#[derive(Clone)]
pub struct ShareSecret([u8; 32]);

impl ShareSecret {
    pub fn generate() -> Self {
        let mut s = [0u8; 32];
        getrandom::fill(&mut s).expect("OS randomness");
        Self(s)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// As it goes after the `#`: base64url, no padding.
    pub fn to_fragment(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn from_fragment(s: &str) -> Result<Self> {
        let s = s.trim().trim_start_matches('#');
        let bytes = URL_SAFE_NO_PAD.decode(s).map_err(|_| Error::Malformed("share link"))?;
        Ok(Self(bytes.try_into().map_err(|_| Error::Malformed("share link"))?))
    }

    /// The share's name. Not secret, and from the link alone (no passphrase), so the gateway can
    /// find the share before a passphrase is checked.
    pub fn id(&self) -> ShareId {
        ShareId(blake3::derive_key("ursa v1 share id", &self.0))
    }

    /// The keys, given the link's passphrase if it has one. A wrong passphrase gives keys that
    /// the gateway refuses and that open nothing.
    pub fn keys(&self, passphrase: Option<&str>) -> Result<ShareKeys> {
        self.keys_with(passphrase, PASSPHRASE_M_KIB, PASSPHRASE_T)
    }

    /// [`Self::keys`] with a cheap passphrase stretch, for other crates' tests.
    #[doc(hidden)]
    pub fn keys_for_test(&self, passphrase: Option<&str>) -> ShareKeys {
        self.keys_with(passphrase, 8, 1).expect("test keys")
    }

    pub(crate) fn keys_with(&self, passphrase: Option<&str>, m_kib: u32, t: u32) -> Result<ShareKeys> {
        let id = self.id();
        let base = match passphrase {
            None => self.0,
            Some(p) => {
                let stretched = crate::account::stretch(p, &id.0, m_kib, t, 1)?;
                let mut material = [0u8; 64];
                material[..32].copy_from_slice(&self.0);
                material[32..].copy_from_slice(&stretched);
                blake3::derive_key("ursa v1 share passphrase", &material)
            }
        };
        Ok(ShareKeys {
            id,
            access: ed25519_dalek::SigningKey::from_bytes(&blake3::derive_key("ursa v1 share access", &base)),
            content: blake3::derive_key("ursa v1 share content", &base),
        })
    }
}

impl fmt::Debug for ShareSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ShareSecret(..)")
    }
}

/// Everything derived from a link (and its passphrase).
#[derive(Clone)]
pub struct ShareKeys {
    pub id: ShareId,
    access: ed25519_dalek::SigningKey,
    content: [u8; 32],
}

impl ShareKeys {
    /// What the gateway stores to check opens. It opens nothing.
    pub fn access_public(&self) -> [u8; 32] {
        self.access.verifying_key().to_bytes()
    }

    /// Signs the gateway's challenge, binding the session key the browser made for this session.
    pub fn sign_open(&self, challenge: &[u8], session_public: &[u8; 32]) -> [u8; 64] {
        self.access.sign(&open_message(&self.id, challenge, session_public)).to_bytes()
    }
}

impl fmt::Debug for ShareKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShareKeys({})", self.id.short())
    }
}

/// The gateway's check of an open: `sig` is the share's access key over this challenge and
/// session key.
pub fn verify_open(
    id: &ShareId,
    access_public: &[u8; 32],
    challenge: &[u8],
    session_public: &[u8; 32],
    sig: &[u8; 64],
) -> bool {
    let Ok(pk) = ed25519_dalek::VerifyingKey::from_bytes(access_public) else { return false };
    pk.verify_strict(&open_message(id, challenge, session_public), &ed25519_dalek::Signature::from_bytes(sig)).is_ok()
}

fn open_message(id: &ShareId, challenge: &[u8], session_public: &[u8; 32]) -> Vec<u8> {
    let mut m = Vec::with_capacity(OPEN_CONTEXT.len() + 1 + 32 + 32 + challenge.len());
    m.extend_from_slice(OPEN_CONTEXT);
    m.push(0);
    m.extend_from_slice(&id.0);
    m.extend_from_slice(session_public);
    m.extend_from_slice(challenge);
    m
}

/// A share's name: derived from its link secret, so it says nothing about the account.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ShareId(pub [u8; 32]);

impl ShareId {
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn short(&self) -> String {
        self.to_hex()[..12].to_string()
    }
}

impl fmt::Display for ShareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ShareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShareId({})", self.short())
    }
}

impl FromStr for ShareId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let mut out = [0u8; 32];
        hex::decode_to_slice(s.trim(), &mut out).map_err(|_| Error::Malformed("share id"))?;
        Ok(Self(out))
    }
}

impl Serialize for ShareId {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ShareId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------------------------
// The share manifest: what the recipient decrypts

/// What a link shows: its files and how to decrypt them, sealed under the content key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareManifest {
    pub v: u32,
    /// The share's title: a file's name, or a folder's.
    pub name: String,
    pub created_ms: i64,
    pub files: Vec<SharedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFile {
    /// Where it sits in a shared folder, `/`-separated, empty at the top.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dir: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub modified_ms: i64,
    /// When the photo was taken, and its size: what a library that saves the file needs to show
    /// it where it belongs. Absent in links from before direct download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub chunks: Vec<SharedChunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<SharedChunk>,
}

/// A chunk as a recipient sees it: enough to check and decrypt it, nothing about where it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedChunk {
    /// The sealed chunk's id, to check what the gateway sends.
    pub id: ObjectId,
    #[serde(with = "hex32")]
    pub key: [u8; 32],
    /// Plaintext length.
    pub len: u64,
}

impl From<&ChunkRef> for SharedChunk {
    fn from(c: &ChunkRef) -> Self {
        Self { id: c.id, key: c.key, len: c.len }
    }
}

impl SharedFile {
    /// A file as shared: its manifest without shard sets or node ids.
    pub fn from_manifest(m: &FileManifest, dir: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            name: m.name.clone(),
            size: m.size,
            mime: m.mime.clone(),
            modified_ms: m.modified_ms,
            created_ms: Some(m.created_ms),
            width: m.width,
            height: m.height,
            chunks: m.chunks.iter().map(SharedChunk::from).collect(),
            thumb: m.thumb.as_ref().map(SharedChunk::from),
        }
    }

    /// Names what is in the file as its sharer keeps it: the same however often and under
    /// whatever name they share it. `None` for an empty file.
    pub fn mark(&self) -> Option<ObjectId> {
        let ids: Vec<u8> = self.chunks.iter().flat_map(|c| c.id.0).collect();
        (!ids.is_empty()).then(|| ObjectId::of(&ids))
    }
}

impl ShareManifest {
    pub fn new(name: impl Into<String>, created_ms: i64, files: Vec<SharedFile>) -> Self {
        Self { v: VERSION, name: name.into(), created_ms, files }
    }

    /// The chunks in the order the gateway numbers them (`/c/<n>`): each file's chunks, then the
    /// thumbnails.
    pub fn chunk_order(&self) -> Vec<&SharedChunk> {
        let mut out: Vec<&SharedChunk> = self.files.iter().flat_map(|f| f.chunks.iter()).collect();
        out.extend(self.files.iter().filter_map(|f| f.thumb.as_ref()));
        out
    }

    /// Seals under a key from the content key and a fresh nonce stored in front, so sealing an
    /// updated manifest never reuses a key.
    pub fn seal(&self, keys: &ShareKeys) -> Vec<u8> {
        let json = serde_json::to_vec(self).expect("share manifest serializes");
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).expect("OS randomness");
        let mut out = nonce.to_vec();
        out.extend_from_slice(&crate::crypto::seal_with(&manifest_key(&keys.content, &nonce), &json, MANIFEST_AAD));
        out
    }

    pub fn open(keys: &ShareKeys, sealed: &[u8]) -> Result<Self> {
        if sealed.len() < 16 + crate::crypto::TAG_LEN {
            return Err(Error::Malformed("sealed share manifest"));
        }
        let nonce: [u8; 16] = sealed[..16].try_into().unwrap();
        let json = crate::crypto::open_with(&manifest_key(&keys.content, &nonce), &sealed[16..], MANIFEST_AAD)?;
        let m: Self = serde_json::from_slice(&json).map_err(|_| Error::Malformed("share manifest"))?;
        if m.v != VERSION {
            return Err(Error::Version(m.v));
        }
        Ok(m)
    }
}

fn manifest_key(content: &[u8; 32], nonce: &[u8; 16]) -> [u8; 32] {
    let mut material = [0u8; 48];
    material[..32].copy_from_slice(content);
    material[32..].copy_from_slice(nonce);
    blake3::derive_key("ursa v1 share manifest key", &material)
}

// ---------------------------------------------------------------------------------------------
// Grants: what a node will serve, to whom

/// The signed part of a [`ShareGrant`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantBody {
    pub v: u32,
    pub share: ShareId,
    pub account: AccountPublic,
    /// The node that serves under it: endpoint id, hex.
    pub node: String,
    /// The only endpoint that may present it: the gateway's id, hex.
    pub audience: String,
    /// The account's home nodes: the node asks one of them whether the share is still live
    /// (`share_status`) before serving, and again every minute.
    pub home: Vec<crate::head::NodeRef>,
    pub not_before_ms: i64,
    pub expires_ms: i64,
    /// The objects on `node` it covers.
    pub ids: Vec<ObjectId>,
    /// The most the node serves under this share, all its objects together.
    pub max_bytes: u64,
}

/// "Node `node` may give the gateway `audience` these objects of mine, until `expires_ms`",
/// signed by the account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareGrant {
    #[serde(flatten)]
    pub body: GrantBody,
    pub sig: HybridSig,
}

/// Why a node refuses a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GrantError {
    #[error("unsupported grant version")]
    Version,
    #[error("the grant is for another node")]
    WrongNode,
    #[error("the grant is for another endpoint")]
    WrongAudience,
    #[error("the grant is not valid yet")]
    NotYet,
    #[error("the grant has expired")]
    Expired,
    #[error("the grant lives longer than a grant may")]
    TooLong,
    #[error("the grant names no objects, or too many")]
    BadIds,
    #[error("the grant names no home node to check it with, or too many")]
    BadHome,
    #[error("the grant's signature does not verify")]
    Signature,
}

impl ShareGrant {
    pub fn issue(account: &Account, mut body: GrantBody) -> Self {
        body.v = VERSION;
        body.account = account.public().clone();
        let sig = account.sign(GRANT_CONTEXT, &serde_json::to_vec(&body).expect("grant serializes"));
        Self { body, sig }
    }

    /// Whether `node` may serve under this grant to the connection from `peer`, at `now_ms`.
    /// Cheap checks first; the signature last.
    pub fn check(&self, node: &str, peer: &str, now_ms: i64) -> std::result::Result<(), GrantError> {
        let b = &self.body;
        if b.v != VERSION {
            return Err(GrantError::Version);
        }
        if !b.node.eq_ignore_ascii_case(node) {
            return Err(GrantError::WrongNode);
        }
        if !b.audience.eq_ignore_ascii_case(peer) {
            return Err(GrantError::WrongAudience);
        }
        if now_ms + CLOCK_SKEW_MS < b.not_before_ms {
            return Err(GrantError::NotYet);
        }
        if now_ms >= b.expires_ms {
            return Err(GrantError::Expired);
        }
        // With the check above, it ends within MAX_GRANT_MS (and the skew) of now, so a node's
        // revocations, kept that long, outlive every grant they refuse.
        if b.expires_ms - b.not_before_ms > MAX_GRANT_MS {
            return Err(GrantError::TooLong);
        }
        if b.ids.is_empty() || b.ids.len() > MAX_GRANT_IDS {
            return Err(GrantError::BadIds);
        }
        if b.home.is_empty() || b.home.len() > MAX_GRANT_HOMES {
            return Err(GrantError::BadHome);
        }
        if !b.account.verify(GRANT_CONTEXT, &serde_json::to_vec(b).expect("grant serializes"), &self.sig) {
            return Err(GrantError::Signature);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Direct download: an Ursa app fetching from the nodes, once the gateway has opened the link

const PERMIT_CONTEXT: &str = "ursa share direct permit v1";
const PASS_CONTEXT: &[u8] = b"ursa share direct pass v1";
/// The longest a pass may live. An app downloading for longer asks for another.
pub const MAX_PASS_MS: i64 = 60 * 60 * 1000;

/// "Whoever the gateway `audience` lets in may fetch this share from my nodes themselves", signed
/// by the account. A separate object rather than a field of the grant or the registration: both
/// are signed over their exact JSON, so a node or gateway that predates a new field would refuse
/// them outright.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectPermit {
    pub share: ShareId,
    pub audience: String,
    pub expires_ms: i64,
    pub sig: HybridSig,
}

impl DirectPermit {
    pub fn issue(account: &Account, share: ShareId, audience: &str, expires_ms: i64) -> Self {
        let sig = account.sign(PERMIT_CONTEXT, &Self::message(&share, audience, expires_ms));
        Self { share, audience: audience.to_string(), expires_ms, sig }
    }

    pub fn check(&self, account: &AccountPublic, share: &ShareId, audience: &str, now_ms: i64) -> bool {
        self.share == *share
            && self.audience.eq_ignore_ascii_case(audience)
            && now_ms < self.expires_ms
            && account.verify(PERMIT_CONTEXT, &Self::message(&self.share, &self.audience, self.expires_ms), &self.sig)
    }

    fn message(share: &ShareId, audience: &str, expires_ms: i64) -> Vec<u8> {
        let mut m = share.0.to_vec();
        m.extend_from_slice(&expires_ms.to_be_bytes());
        m.extend_from_slice(audience.as_bytes());
        m
    }
}

/// "The endpoint `peer` opened this share with me", signed by the gateway's endpoint key (the
/// `audience` of the share's grants). Useless to any other endpoint, and short-lived.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectPass {
    pub share: ShareId,
    /// The app's endpoint id, hex.
    pub peer: String,
    pub issued_ms: i64,
    pub expires_ms: i64,
    #[serde(with = "crate::account::b64")]
    pub sig: Vec<u8>,
}

impl DirectPass {
    /// `gateway_key` is the secret of the gateway's endpoint id.
    pub fn issue(gateway_key: &[u8; 32], share: ShareId, peer: &str, issued_ms: i64, expires_ms: i64) -> Self {
        let expires_ms = expires_ms.min(issued_ms + MAX_PASS_MS);
        let key = ed25519_dalek::SigningKey::from_bytes(gateway_key);
        let sig = key.sign(&Self::message(&share, peer, issued_ms, expires_ms)).to_bytes().to_vec();
        Self { share, peer: peer.to_string(), issued_ms, expires_ms, sig }
    }

    /// Whether `audience` (an endpoint id, hex) let `peer` in for `share`, and it still holds.
    pub fn check(&self, audience: &str, share: &ShareId, peer: &str, now_ms: i64) -> bool {
        if self.share != *share
            || !self.peer.eq_ignore_ascii_case(peer)
            || now_ms >= self.expires_ms
            || now_ms + CLOCK_SKEW_MS < self.issued_ms
            || self.expires_ms.saturating_sub(self.issued_ms) > MAX_PASS_MS
        {
            return false;
        }
        let mut pk = [0u8; 32];
        if hex::decode_to_slice(audience, &mut pk).is_err() {
            return false;
        }
        let (Ok(pk), Ok(sig)) =
            (ed25519_dalek::VerifyingKey::from_bytes(&pk), ed25519_dalek::Signature::from_slice(&self.sig))
        else {
            return false;
        };
        pk.verify_strict(&Self::message(&self.share, &self.peer, self.issued_ms, self.expires_ms), &sig).is_ok()
    }

    fn message(share: &ShareId, peer: &str, issued_ms: i64, expires_ms: i64) -> Vec<u8> {
        let mut m = PASS_CONTEXT.to_vec();
        m.push(0);
        m.extend_from_slice(&share.0);
        m.extend_from_slice(&issued_ms.to_be_bytes());
        m.extend_from_slice(&expires_ms.to_be_bytes());
        m.extend_from_slice(peer.as_bytes());
        m
    }
}

/// What the gateway hands an app that opened a link which allows direct download.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectAccess {
    pub permit: DirectPermit,
    pub pass: DirectPass,
    pub grants: Vec<ShareGrant>,
    pub nodes: Vec<crate::head::NodeRef>,
    /// In [`ShareManifest::chunk_order`], as in the registration.
    pub chunks: Vec<crate::manifest::StoredRef>,
}

// ---------------------------------------------------------------------------------------------
// Registering a link with the gateway, and stopping it

const REGISTRATION_CONTEXT: &str = "ursa share registration v1";
const STOP_CONTEXT: &str = "ursa share stop v1";
/// Most chunks one link may cover (about 400 GB of 4 MiB chunks).
pub const MAX_SHARE_CHUNKS: usize = 100_000;

/// What a device gives the gateway to serve a link. The gateway learns where the chunks are and
/// how big; it gets no key that opens anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationBody {
    pub v: u32,
    pub share: ShareId,
    pub account: AccountPublic,
    /// [`ShareKeys::access_public`]: checks opens.
    #[serde(with = "hex32")]
    pub access_public: [u8; 32],
    /// The [`ShareManifest`], sealed: handed to whoever opens the link.
    #[serde(with = "crate::account::b64")]
    pub sealed_manifest: Vec<u8>,
    pub expires_ms: i64,
    /// How many opens the link allows; `None`: until it expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uses: Option<u32>,
    /// The sealed chunks in [`ShareManifest::chunk_order`], each with where its shards are.
    pub chunks: Vec<crate::manifest::StoredRef>,
    /// How to reach the nodes the shards are on.
    pub nodes: Vec<crate::head::NodeRef>,
    /// One per node, each for this gateway.
    pub grants: Vec<ShareGrant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRegistration {
    #[serde(flatten)]
    pub body: RegistrationBody,
    pub sig: HybridSig,
    /// Allows direct download. Signed by itself, outside the body; an older gateway ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<DirectPermit>,
}

impl ShareRegistration {
    pub fn issue(account: &Account, mut body: RegistrationBody) -> Self {
        body.v = VERSION;
        body.account = account.public().clone();
        let sig = account.sign(REGISTRATION_CONTEXT, &serde_json::to_vec(&body).expect("registration serializes"));
        Self { body, sig, direct: None }
    }

    /// The gateway's check: signed by the account, every grant the account's, for this share and
    /// this gateway, and every shard covered by its node's grant.
    pub fn check(&self, gateway: &str, now_ms: i64) -> std::result::Result<(), String> {
        let b = &self.body;
        if b.v != VERSION {
            return Err("unsupported registration version".into());
        }
        if b.expires_ms <= now_ms {
            return Err("the link has already expired".into());
        }
        if b.chunks.is_empty() || b.chunks.len() > MAX_SHARE_CHUNKS {
            return Err("a link covers between 1 and 100000 chunks".into());
        }
        if b.uses == Some(0) {
            return Err("a link must allow at least one open".into());
        }
        if !b.account.verify(REGISTRATION_CONTEXT, &serde_json::to_vec(b).expect("registration serializes"), &self.sig)
        {
            return Err("the registration's signature does not verify".into());
        }
        if self.direct.as_ref().is_some_and(|d| !d.check(&b.account, &b.share, gateway, now_ms)) {
            return Err("the direct download permit does not verify".into());
        }
        let mut covered: std::collections::HashMap<&str, std::collections::HashSet<ObjectId>> = Default::default();
        for g in &b.grants {
            if g.body.account.id != b.account.id || g.body.share != b.share {
                return Err("a grant is for another account or share".into());
            }
            g.check(&g.body.node, gateway, now_ms).map_err(|e| format!("grant for node {}: {e}", g.body.node))?;
            covered.entry(g.body.node.as_str()).or_default().extend(g.body.ids.iter().copied());
        }
        for c in &b.chunks {
            for s in &c.shards.shards {
                if !covered.get(s.node.as_str()).is_some_and(|ids| ids.contains(&s.id)) {
                    return Err(format!("shard {} on node {} has no grant", s.id, s.node));
                }
            }
        }
        Ok(())
    }

    /// When the gateway stops serving it: the link's expiry, or its last grant's if that is sooner.
    pub fn serves_until(&self) -> i64 {
        let grants = self.body.grants.iter().map(|g| g.body.expires_ms).max().unwrap_or(0);
        self.body.expires_ms.min(grants)
    }
}

/// "Stop serving this link", from its account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareStop {
    pub share: ShareId,
    pub account: AccountPublic,
    pub at_ms: i64,
    pub sig: HybridSig,
}

impl ShareStop {
    pub fn issue(account: &Account, share: ShareId, at_ms: i64) -> Self {
        let sig = account.sign(STOP_CONTEXT, &Self::message(&share, at_ms));
        Self { share, account: account.public().clone(), at_ms, sig }
    }

    /// Signed by `owner`, recently (so an old stop cannot be replayed at a new link).
    pub fn check(&self, owner: &crate::account::AccountId, now_ms: i64) -> bool {
        self.account.id == *owner
            && (now_ms - self.at_ms).abs() <= CLOCK_SKEW_MS
            && self.account.verify(STOP_CONTEXT, &Self::message(&self.share, self.at_ms), &self.sig)
    }

    fn message(share: &ShareId, at_ms: i64) -> Vec<u8> {
        let mut m = share.0.to_vec();
        m.extend_from_slice(&at_ms.to_be_bytes());
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{AccountKey, seal_chunk};

    const NODE: &str = "aa11";
    const GATEWAY: &str = "bb22";
    const NOW: i64 = 1_800_000_000_000;

    fn grant(account: &Account, f: impl FnOnce(&mut GrantBody)) -> ShareGrant {
        let mut body = GrantBody {
            v: 0,
            share: ShareSecret::generate().id(),
            account: account.public().clone(),
            node: NODE.into(),
            audience: GATEWAY.into(),
            home: vec![crate::head::NodeRef { id: "dd44".into(), ticket: None, label: String::new() }],
            not_before_ms: NOW,
            expires_ms: NOW + 7 * 24 * 3600 * 1000,
            ids: vec![ObjectId::of(b"shard")],
            max_bytes: 1 << 20,
        };
        f(&mut body);
        ShareGrant::issue(account, body)
    }

    #[test]
    fn link_round_trips_and_derives_the_same_keys() {
        let s = ShareSecret::generate();
        let back = ShareSecret::from_fragment(&format!("#{}", s.to_fragment())).unwrap();
        assert_eq!(back.id(), s.id());
        let (a, b) = (s.keys(None).unwrap(), back.keys(None).unwrap());
        assert_eq!(a.access_public(), b.access_public());
        assert_eq!(a.content, b.content);
        assert!(ShareSecret::from_fragment("not base64!").is_err());
        assert!(ShareSecret::from_fragment("AAAA").is_err());
    }

    #[test]
    fn derived_keys_are_separate() {
        let s = ShareSecret::generate();
        let k = s.keys(None).unwrap();
        assert_ne!(k.id.0, k.content);
        assert_ne!(k.access_public(), k.content);
        assert_ne!(k.id.0, s.0);
    }

    #[test]
    fn a_passphrase_changes_the_keys_but_not_the_id() {
        let s = ShareSecret::generate();
        let plain = s.keys_with(None, 8, 1).unwrap();
        let right = s.keys_with(Some("correct horse"), 8, 1).unwrap();
        let wrong = s.keys_with(Some("wrong horse"), 8, 1).unwrap();
        assert_eq!(plain.id, right.id);
        assert_ne!(plain.access_public(), right.access_public());
        assert_ne!(right.access_public(), wrong.access_public());

        let sealed = ShareManifest::new("x", NOW, vec![]).seal(&right);
        assert!(ShareManifest::open(&right, &sealed).is_ok());
        assert!(matches!(ShareManifest::open(&wrong, &sealed), Err(Error::Decrypt)));
        assert!(matches!(ShareManifest::open(&plain, &sealed), Err(Error::Decrypt)));
    }

    #[test]
    fn open_signature_binds_share_challenge_and_session() {
        let k = ShareSecret::generate().keys(None).unwrap();
        let session = [9u8; 32];
        let sig = k.sign_open(b"nonce-1", &session);
        let pk = k.access_public();
        assert!(verify_open(&k.id, &pk, b"nonce-1", &session, &sig));
        assert!(!verify_open(&k.id, &pk, b"nonce-2", &session, &sig), "replayed against a new challenge");
        assert!(!verify_open(&k.id, &pk, b"nonce-1", &[8u8; 32], &sig), "moved to another session key");
        let other = ShareSecret::generate().id();
        assert!(!verify_open(&other, &pk, b"nonce-1", &session, &sig), "moved to another share");
    }

    #[test]
    fn manifest_carries_no_locations() {
        let account = AccountKey::generate();
        let c = seal_chunk(&account, b"pixels");
        let file = FileManifest {
            v: crate::manifest::VERSION,
            name: "a.jpg".into(),
            size: 6,
            mime: "image/jpeg".into(),
            created_ms: NOW,
            modified_ms: NOW,
            added_ms: NOW,
            width: None,
            height: None,
            chunks: vec![ChunkRef {
                id: c.id,
                key: c.key,
                len: 6,
                shards: Some(crate::manifest::ShardSet {
                    code: crate::coding::Code { k: 1, n: 2 },
                    sealed_len: 22,
                    shards: vec![crate::manifest::ShardRef {
                        i: 0,
                        id: ObjectId::of(b"s"),
                        node: "secret-node-id".into(),
                    }],
                }),
            }],
            thumb: None,
        };
        let m = ShareManifest::new("a.jpg", NOW, vec![SharedFile::from_manifest(&file, "")]);
        let json = serde_json::to_string(&m).unwrap();
        assert!(!json.contains("secret-node-id"));
        assert!(!json.contains("shards"));

        let keys = ShareSecret::generate().keys(None).unwrap();
        let sealed = m.seal(&keys);
        assert_ne!(sealed, m.seal(&keys), "every seal uses a fresh key");
        assert_eq!(ShareManifest::open(&keys, &sealed).unwrap(), m);
        assert_eq!(m.chunk_order()[0].id, c.id);
    }

    #[test]
    fn a_good_grant_passes() {
        let a = Account::generate();
        assert_eq!(grant(&a, |_| {}).check(NODE, GATEWAY, NOW + 1000), Ok(()));
        assert_eq!(grant(&a, |_| {}).check("AA11", "BB22", NOW), Ok(()), "hex case does not matter");
    }

    #[test]
    fn grants_are_refused() {
        let a = Account::generate();
        let g = grant(&a, |_| {});
        assert_eq!(g.check("cc33", GATEWAY, NOW), Err(GrantError::WrongNode));
        assert_eq!(g.check(NODE, "cc33", NOW), Err(GrantError::WrongAudience));
        assert_eq!(g.check(NODE, GATEWAY, NOW - CLOCK_SKEW_MS - 1), Err(GrantError::NotYet));
        assert_eq!(g.check(NODE, GATEWAY, g.body.expires_ms), Err(GrantError::Expired));
        assert_eq!(
            grant(&a, |b| b.expires_ms = b.not_before_ms + MAX_GRANT_MS + 1).check(NODE, GATEWAY, NOW),
            Err(GrantError::TooLong)
        );
        // Dated ahead: refused until its time comes.
        let later = grant(&a, |b| {
            b.not_before_ms = NOW + MAX_GRANT_MS;
            b.expires_ms = NOW + MAX_GRANT_MS + 1000;
        });
        assert_eq!(later.check(NODE, GATEWAY, NOW), Err(GrantError::NotYet));
        assert_eq!(later.check(NODE, GATEWAY, NOW + MAX_GRANT_MS), Ok(()));
        assert_eq!(grant(&a, |b| b.ids.clear()).check(NODE, GATEWAY, NOW), Err(GrantError::BadIds));
        assert_eq!(grant(&a, |b| b.home.clear()).check(NODE, GATEWAY, NOW), Err(GrantError::BadHome));
    }

    #[test]
    fn a_tampered_or_borrowed_grant_fails_its_signature() {
        let a = Account::generate();
        let mut g = grant(&a, |_| {});
        g.body.ids.push(ObjectId::of(b"something else of mine"));
        assert_eq!(g.check(NODE, GATEWAY, NOW), Err(GrantError::Signature));

        let mut g = grant(&a, |_| {});
        g.body.max_bytes *= 2;
        assert_eq!(g.check(NODE, GATEWAY, NOW), Err(GrantError::Signature));

        // Signed by one account, claiming to be another's.
        let mut g = grant(&a, |_| {});
        g.body.account = Account::generate().public().clone();
        assert_eq!(g.check(NODE, GATEWAY, NOW), Err(GrantError::Signature));
    }

    #[test]
    fn grant_json_round_trips() {
        let g = grant(&Account::generate(), |_| {});
        let back: ShareGrant = serde_json::from_str(&serde_json::to_string(&g).unwrap()).unwrap();
        assert_eq!(back, g);
        assert_eq!(back.check(NODE, GATEWAY, NOW), Ok(()));
    }

    fn registration(account: &Account, f: impl FnOnce(&mut RegistrationBody)) -> ShareRegistration {
        let share = ShareSecret::generate().id();
        let shard = ObjectId::of(b"shard");
        let g = grant(account, |b| {
            b.share = share;
            b.ids = vec![shard];
        });
        let mut body = RegistrationBody {
            v: 0,
            share,
            account: account.public().clone(),
            access_public: [1; 32],
            sealed_manifest: vec![1, 2, 3],
            expires_ms: NOW + 3_600_000,
            uses: Some(1),
            chunks: vec![crate::manifest::StoredRef {
                id: ObjectId::of(b"chunk"),
                shards: crate::manifest::ShardSet {
                    code: crate::coding::Code { k: 1, n: 1 },
                    sealed_len: 5,
                    shards: vec![crate::manifest::ShardRef { i: 0, id: shard, node: NODE.into() }],
                },
            }],
            nodes: vec![],
            grants: vec![g],
        };
        f(&mut body);
        ShareRegistration::issue(account, body)
    }

    #[test]
    fn registrations_are_checked() {
        let a = Account::generate();
        let r = registration(&a, |_| {});
        assert_eq!(r.check(GATEWAY, NOW), Ok(()));
        assert!(r.check("another-gateway", NOW).is_err(), "grants name this gateway");
        assert_eq!(r.serves_until(), NOW + 3_600_000);

        let mut tampered = r.clone();
        tampered.body.uses = None;
        assert!(tampered.check(GATEWAY, NOW).unwrap_err().contains("signature"));

        let uncovered = registration(&a, |b| b.chunks[0].shards.shards[0].id = ObjectId::of(b"other"));
        assert!(uncovered.check(GATEWAY, NOW).unwrap_err().contains("no grant"));

        // A grant from someone else's account cannot be slipped in.
        let other = grant(&Account::generate(), |b| b.share = r.body.share);
        let borrowed = registration(&a, |b| b.grants = vec![other]);
        assert!(borrowed.check(GATEWAY, NOW).unwrap_err().contains("another account"));

        assert!(registration(&a, |b| b.expires_ms = NOW).check(GATEWAY, NOW).is_err());
        assert!(registration(&a, |b| b.uses = Some(0)).check(GATEWAY, NOW).is_err());
    }

    #[test]
    fn a_direct_permit_is_the_accounts_for_one_share_and_gateway() {
        let a = Account::generate();
        let r = registration(&a, |_| {});
        let share = r.body.share;
        let p = DirectPermit::issue(&a, share, GATEWAY, NOW + 1000);
        assert!(p.check(a.public(), &share, GATEWAY, NOW));
        assert!(!p.check(a.public(), &share, GATEWAY, NOW + 1000), "expired");
        assert!(!p.check(a.public(), &share, "cc33", NOW), "another gateway");
        assert!(!p.check(a.public(), &ShareSecret::generate().id(), GATEWAY, NOW), "another share");
        assert!(!p.check(Account::generate().public(), &share, GATEWAY, NOW), "another account");

        let mut with = r.clone();
        with.direct = Some(p);
        assert_eq!(with.check(GATEWAY, NOW), Ok(()));
        with.direct = Some(DirectPermit::issue(&Account::generate(), share, GATEWAY, NOW + 1000));
        assert!(with.check(GATEWAY, NOW).unwrap_err().contains("permit"));
    }

    /// What a gateway from before direct download does with a registration that allows it.
    #[test]
    fn an_older_gateway_still_accepts_a_registration_with_a_permit() {
        #[derive(Deserialize)]
        struct Older {
            #[serde(flatten)]
            body: RegistrationBody,
            sig: HybridSig,
        }
        let a = Account::generate();
        let mut r = registration(&a, |_| {});
        r.direct = Some(DirectPermit::issue(&a, r.body.share, GATEWAY, NOW + 1000));
        let old: Older = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        let seen = ShareRegistration { body: old.body, sig: old.sig, direct: None };
        assert_eq!(seen.check(GATEWAY, NOW), Ok(()));
    }

    #[test]
    fn a_direct_pass_is_for_one_endpoint_for_a_while() {
        let key = [7u8; 32];
        let gateway = hex::encode(ed25519_dalek::SigningKey::from_bytes(&key).verifying_key().to_bytes());
        let share = ShareSecret::generate().id();
        let p = DirectPass::issue(&key, share, "ee55", NOW, NOW + 10 * MAX_PASS_MS);
        assert_eq!(p.expires_ms, NOW + MAX_PASS_MS, "capped");
        assert!(p.check(&gateway, &share, "EE55", NOW));
        assert!(!p.check(&gateway, &share, "ff66", NOW), "another endpoint");
        assert!(!p.check(&gateway, &ShareSecret::generate().id(), "ee55", NOW), "another share");
        assert!(!p.check(&gateway, &share, "ee55", p.expires_ms), "expired");
        assert!(!p.check(&gateway, &share, "ee55", NOW - CLOCK_SKEW_MS - 1), "from the future");
        assert!(!p.check(&hex::encode([9u8; 32]), &share, "ee55", NOW), "another gateway");
        let mut longer = p.clone();
        longer.expires_ms += 1;
        longer.issued_ms += 1;
        assert!(!longer.check(&gateway, &share, "ee55", NOW), "tampered");
    }

    #[test]
    fn stops_are_the_owners_and_recent() {
        let a = Account::generate();
        let share = ShareSecret::generate().id();
        let stop = ShareStop::issue(&a, share, NOW);
        assert!(stop.check(&a.id(), NOW + 1000));
        assert!(!stop.check(&Account::generate().id(), NOW), "another account's link");
        assert!(!stop.check(&a.id(), NOW + CLOCK_SKEW_MS + 1), "replayed later");
        let mut moved = stop.clone();
        moved.share = ShareSecret::generate().id();
        assert!(!moved.check(&a.id(), NOW), "moved to another link");
    }
}
