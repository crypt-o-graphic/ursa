//! Albums, and albums shared between accounts. The model is [`ursa_core::albums`]
//! (`docs/design.md`, "Albums" and "Shared albums").
//!
//! [`Session::sync_albums`] is what keeps shared ones going: it picks up what the owners of the
//! albums this account is in have changed, then publishes this account's part of each again if
//! anything in it moved. Every call that changes a shared album ends with the same publishing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::future::join_all;
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{info, warn};
use ursa_core::ObjectId;
use ursa_core::account::{AccountId, AccountPublic, DeviceCert};
use ursa_core::albums::{
    self, AlbumAbout, AlbumDoor, AlbumFeed, AlbumGrant, AlbumGrantBody, AlbumId, AlbumKey, AlbumKnock, AlbumLink,
    AlbumMember, AlbumOffer, AlbumRole, AskedAlbum, EndedFeed, FeedBody, FeedItem, InviteCode, KnockBody,
    MAX_ALBUM_GRANT_MS, MAX_ALBUM_READERS, MAX_INVITE_MS, OfferBody, SharedAlbum, door_id, feed_id, joined_id,
};
use ursa_core::folders::check_name;
use ursa_core::head::{AccountState, LibraryIndex, NodeRef};
use ursa_core::manifest::{ShardRef, ShardSet};
use ursa_core::share::{MAX_GRANT_HOMES, MAX_GRANT_IDS, ShareId, SharedFile};
use ursa_proto::{MAX_OBJECT, NodeClient};

use crate::objects::gather;
use crate::remote::{Imported, Piece, Source};
use crate::shares::unlabelled;
use crate::{Session, now_ms, short};

/// How long someone's nodes get to offer a newer copy of their part than the one here.
const WITH_A_COPY: Duration = Duration::from_secs(4);
/// How long after an invite link expired this account still looks for an answer to having used it.
const KEEP_ASKING_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Longest name taken from someone at a door, in characters.
const MAX_PERSON_NAME: usize = 60;

/// An album as a list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumInfo {
    pub id: String,
    pub name: String,
    pub created_ms: i64,
    /// This account's part in it.
    pub role: AlbumRole,
    /// The owner's name; empty: this account's own album.
    pub owner: String,
    /// Whether anyone else is in it.
    pub shared: bool,
    /// Everyone in it but its owner.
    pub members: Vec<AlbumPerson>,
    pub count: u32,
    /// The [`AlbumFile::key`] of the file on its front.
    pub cover: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumPerson {
    /// Account id, hex.
    pub account: String,
    #[serde(default)]
    pub name: String,
    /// `contributor` or `viewer`.
    pub role: AlbumRole,
}

/// A file in an album.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumFile {
    /// Names it in the other album calls, for as long as it is in the album.
    pub key: String,
    /// Its id in this account's library; `None`: someone else added it.
    pub file_id: Option<String>,
    /// Who added it; empty: this account.
    pub by: String,
    pub added_ms: i64,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub created_ms: i64,
    pub modified_ms: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub has_thumb: bool,
    /// Whether this account's library has it: its own files, and those known to have been copied.
    #[serde(default)]
    pub have: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumView {
    pub album: AlbumInfo,
    /// Newest first.
    pub files: Vec<AlbumFile>,
    /// People whose part could not be read now, by name.
    pub missing: Vec<String>,
}

/// An album someone wants to share with this account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumInvite {
    /// What [`Session::join_album`] and [`Session::leave_album`] take.
    pub id: String,
    pub name: String,
    pub owner: String,
    pub role: AlbumRole,
}

/// What a sync found.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AlbumSync {
    pub invites: Vec<AlbumInvite>,
    /// People asking to be let in to this account's albums, for it to answer
    /// ([`Session::answer_album_request`]).
    #[serde(default)]
    pub requests: Vec<AlbumRequest>,
    /// Albums this account asked to be let in to, still unanswered.
    #[serde(default)]
    pub asked: Vec<AlbumAsk>,
    /// Names of albums it asked for and is in now.
    #[serde(default)]
    pub joined: Vec<String>,
    /// Whether something may come at any time: someone at an open invite link, or the answer to
    /// this account having used one. Worth syncing often while the app is open.
    #[serde(default)]
    pub expecting: bool,
    /// Names of albums this account was in and no longer is.
    pub ended: Vec<String>,
    /// What could not be brought up to date, in words. The next sync tries again.
    pub problems: Vec<String>,
}

/// How to make an invite link.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumLinkOptions {
    /// `contributor` or `viewer`.
    pub role: AlbumRole,
    /// At most 30 days.
    pub expires_in_ms: i64,
    /// How many people it lets in; `None`: any number until it expires.
    #[serde(default)]
    pub uses: Option<u32>,
    /// Whether each person waits for a yes.
    #[serde(default = "yes")]
    pub approve: bool,
}

fn yes() -> bool {
    true
}

/// An invite link to one of this account's albums.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumLinkInfo {
    /// What [`Session::stop_album_link`] takes.
    pub id: String,
    pub album: String,
    pub link: String,
    pub role: AlbumRole,
    pub created_ms: i64,
    pub expires_ms: i64,
    pub uses: Option<u32>,
    /// How many it has let in.
    pub joined: u32,
    pub approve: bool,
    /// Whether it still lets anyone in.
    pub open: bool,
}

/// Someone with an invite link, waiting to be let in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumRequest {
    pub album: String,
    pub album_name: String,
    /// Account id, hex.
    pub account: String,
    /// What they call themself.
    pub name: String,
    pub role: AlbumRole,
    pub asked_ms: i64,
}

/// An album this account asked to be let in to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumAsk {
    /// What [`Session::cancel_album_ask`] takes, and the album's id once it is in.
    pub id: String,
    pub name: String,
    pub owner: String,
    pub asked_ms: i64,
}

/// What an invite link says, before using it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvitePeek {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub role: AlbumRole,
    pub expires_ms: i64,
    /// `open`, `expired`, `yours`, `joined`, or `asked` (and unanswered).
    pub status: String,
}

/// Someone who may offer this account albums, their nodes, and which albums it wants to hear about.
type Offerer = (AccountId, Vec<NodeRef>, Option<HashSet<AlbumId>>);

/// An offer of an album, opened.
#[derive(Clone)]
struct Offered {
    owner: AccountId,
    owner_name: String,
    body: OfferBody,
}

/// One person's part of an open album.
struct Part {
    feed: ShareId,
    mine: bool,
    nodes: Vec<NodeRef>,
    grants: Vec<AlbumGrant>,
    /// Per node, the connection (by its stable id) the grants were presented on.
    presented: Mutex<HashMap<String, Arc<Mutex<Option<usize>>>>>,
}

pub(crate) struct OpenAlbum {
    parts: Vec<Part>,
    files: Vec<SharedFile>,
    /// For each of `files`: its part, and where its pieces are.
    at: Vec<(usize, FeedItem)>,
    keys: HashMap<String, usize>,
}

/// What a session keeps about albums between calls.
#[derive(Default)]
pub(crate) struct Albums {
    /// One sync or publish at a time: two would race each other's feeds.
    busy: Mutex<()>,
    offers: std::sync::Mutex<HashMap<AlbumId, Offered>>,
    open: std::sync::Mutex<HashMap<AlbumId, Arc<OpenAlbum>>>,
    /// Who was waiting at the last look, by album and account.
    waiting: std::sync::Mutex<HashMap<(AlbumId, AccountId), Waiting>>,
}

#[derive(Clone)]
struct Waiting {
    door: ShareId,
    role: AlbumRole,
    cert: DeviceCert,
    body: KnockBody,
}

/// What someone at a door calls themself, fit to show.
fn person_name(name: &str, who: &AccountId) -> String {
    let n: String = name.chars().filter(|c| !c.is_control()).take(MAX_PERSON_NAME).collect();
    if n.trim().is_empty() { who.short() } else { n.trim().to_string() }
}

fn file_key(by: &AccountId, file: &ObjectId) -> String {
    format!("{by}/{file}")
}

fn parse_files(files: &[String]) -> Result<Vec<ObjectId>> {
    files.iter().map(|f| f.parse().map_err(|e| anyhow!("{f}: {e}"))).collect()
}

fn role_word(r: AlbumRole) -> &'static str {
    match r {
        AlbumRole::Owner => "owner",
        AlbumRole::Contributor => "contributor",
        AlbumRole::Viewer => "viewer",
    }
}

/// Notes that this account's feed under `key` ended.
fn end_feed(s: &mut AccountState, key: &AlbumKey, me: &AccountId, album: Option<AlbumId>, now: i64) {
    let feed = feed_id(&key.epoch, me);
    if !s.ended_feeds.iter().any(|e| e.feed == feed) {
        s.ended_feeds.push(EndedFeed { feed, ended_ms: now, album });
    }
}

/// Takes an album this account is in out of its state.
fn drop_joined(s: &mut AccountState, id: &AlbumId, me: &AccountId, now: i64) {
    if let Some(i) = s.shared_albums.iter().position(|a| a.album == *id && a.owner != *me) {
        let a = s.shared_albums.remove(i);
        if a.role == AlbumRole::Contributor {
            end_feed(s, &a.key, me, None, now);
        }
    }
}

impl Session {
    // -----------------------------------------------------------------------------------------
    // Albums in the library

    /// Every album: this account's own, then those it is in, each newest first. Reads only what
    /// this device already has of other people's parts.
    pub async fn albums(&self) -> Result<Vec<AlbumInfo>> {
        let (state, idx) = (self.state().await, self.index().await?);
        let mut out: Vec<AlbumInfo> = idx
            .albums
            .iter()
            .filter(|(_, a)| !a.deleted && !a.joined)
            .map(|(id, _)| self.album_info(id, &state, &idx))
            .collect::<Result<_>>()?;
        for a in state.shared_albums.iter().filter(|a| a.owner != self.account_id()) {
            out.push(self.album_info(&a.album, &state, &idx)?);
        }
        out.sort_by_key(|a| (!a.owner.is_empty(), std::cmp::Reverse(a.created_ms)));
        Ok(out)
    }

    fn album_info(&self, id: &AlbumId, state: &AccountState, idx: &LibraryIndex) -> Result<AlbumInfo> {
        let me = self.account_id();
        let own = idx.albums.get(id).filter(|a| !a.deleted);
        let shared = state.shared_albums.iter().find(|a| a.album == *id);
        let mine = idx.album_files(id);
        let mut count = mine.len();
        // The newest with a picture to show; whether this account's own have one is not known here.
        let mut newest = mine.iter().map(|(f, at)| (true, *at, file_key(&me, f))).max();
        let mut about = None;
        if let Some(a) = shared {
            if a.owner != me {
                about = self.cached_body(&a.key, &a.owner).and_then(|(_, b)| b.about);
            }
            for (who, _) in self.writers(a, about.as_ref(), state) {
                let Some((_, b)) = self.cached_body(&a.key, &who) else { continue };
                count += b.items.len();
                newest = newest
                    .max(b.items.iter().map(|i| (i.file.thumb.is_some(), i.added_ms, file_key(&who, &i.id))).max());
            }
        }
        let cover = match (own.filter(|a| !a.joined), &about, shared) {
            (Some(a), ..) => a.cover.filter(|c| mine.iter().any(|(f, _)| f == c)).map(|c| file_key(&me, &c)),
            (_, Some(ab), Some(a)) => ab.cover.map(|c| file_key(&a.owner, &c)),
            _ => None,
        };
        let members: &[AlbumMember] = match (&about, shared) {
            (Some(ab), _) => &ab.members,
            (None, Some(a)) => &a.members,
            _ => &[],
        };
        let (name, role, owner) = match (own.filter(|a| !a.joined), shared) {
            (Some(a), _) => (a.name.clone(), AlbumRole::Owner, String::new()),
            (None, Some(a)) => (a.name.clone(), a.role, self.person(&a.owner, state)),
            (None, None) => bail!("no such album"),
        };
        Ok(AlbumInfo {
            id: id.clone(),
            name,
            created_ms: about.as_ref().map(|a| a.created_ms).or(own.map(|a| a.created_ms)).unwrap_or(0),
            role,
            owner,
            shared: shared.is_some(),
            members: members
                .iter()
                .map(|m| AlbumPerson { account: m.account.to_string(), name: m.name.clone(), role: m.role })
                .collect(),
            count: count as u32,
            cover: cover.or(newest.map(|(.., k)| k)),
        })
    }

    /// What this account calls someone.
    fn person(&self, who: &AccountId, state: &AccountState) -> String {
        match state.friends.iter().find(|f| f.account == *who) {
            Some(f) if !f.name.is_empty() => f.name.clone(),
            _ => {
                let theirs = state.shared_albums.iter().find(|a| a.owner == *who && !a.owner_name.is_empty());
                theirs.map_or_else(|| who.short(), |a| a.owner_name.clone())
            }
        }
    }

    /// Everyone but this account who adds to an album, and the nodes their feed is on.
    fn writers(
        &self,
        a: &SharedAlbum,
        about: Option<&AlbumAbout>,
        state: &AccountState,
    ) -> Vec<(AccountId, Vec<NodeRef>)> {
        let me = self.account_id();
        let members = if a.owner == me { Some(&a.members) } else { about.map(|ab| &ab.members) };
        let mut out = Vec::new();
        if a.owner != me {
            out.push((a.owner, self.nodes_of(&a.owner, state)));
        }
        for m in members.into_iter().flatten() {
            if m.role == AlbumRole::Contributor && m.account != me && m.account != a.owner {
                out.push((m.account, m.nodes.clone()));
            }
        }
        out
    }

    fn nodes_of(&self, who: &AccountId, state: &AccountState) -> Vec<NodeRef> {
        match state.friends.iter().find(|f| f.account == *who) {
            Some(f) => f.nodes.clone(),
            None => {
                let theirs = state.shared_albums.iter().filter(|a| a.owner == *who);
                theirs.max_by_key(|a| a.changed_ms).map(|a| a.owner_nodes.clone()).unwrap_or_default()
            }
        }
    }

    pub async fn create_album(&self, name: &str, files: &[String]) -> Result<String> {
        let name = check_name(name).map_err(|e| anyhow!(e))?;
        let (id, files, now) = (albums::new_album_id(), parse_files(files)?, now_ms());
        let new = id.clone();
        self.change_index(move |idx| {
            idx.name_album(&new, &name, now);
            for f in &files {
                idx.put_in_album(&new, *f, true, now);
            }
        })
        .await?;
        Ok(id)
    }

    /// This account's own album, or why it is not.
    async fn own_album(&self, id: &str) -> Result<albums::Album> {
        let a = self.index().await?.albums.get(id).filter(|a| !a.deleted).cloned();
        match a {
            Some(a) if !a.joined => Ok(a),
            _ if self.state().await.shared_albums.iter().any(|a| a.album == id) => {
                bail!("only the album's owner can do that")
            }
            _ => bail!("no such album"),
        }
    }

    pub async fn rename_album(&self, id: &str, name: &str) -> Result<()> {
        let name = check_name(name).map_err(|e| anyhow!(e))?;
        self.own_album(id).await?;
        let (album, to, now) = (id.to_string(), name.clone(), now_ms());
        self.change_index(move |idx| idx.name_album(&album, &to, now)).await?;
        if self.state().await.shared_albums.iter().any(|a| a.album == id) {
            let id = id.to_string();
            self.update(move |s| {
                if let Some(a) = s.shared_albums.iter_mut().find(|a| a.album == id) {
                    a.name = name.clone();
                    a.changed_ms = now.max(a.changed_ms + 1);
                }
            })
            .await?;
        }
        self.publish_one(id).await
    }

    /// Chooses the file on the front (one of this account's in the album); `None`: the newest.
    pub async fn set_album_cover(&self, id: &str, file: Option<&str>) -> Result<()> {
        self.own_album(id).await?;
        let file = file.map(|f| f.parse::<ObjectId>().map_err(|e| anyhow!("{f}: {e}"))).transpose()?;
        let (album, now) = (id.to_string(), now_ms());
        self.change_index(move |idx| idx.set_album_cover(&album, file, now)).await?;
        self.publish_one(id).await
    }

    /// Deletes an album, and stops sharing it. Its files stay in the library.
    pub async fn delete_album(&self, id: &str) -> Result<()> {
        self.own_album(id).await?;
        for l in self.album_links(id).await? {
            self.stop_album_link(&l.id).await?;
        }
        self.set_album_members(id, &[]).await?;
        let album = id.to_string();
        self.change_index(move |idx| idx.delete_album(&album)).await
    }

    /// Puts files of this account's library in an album: its own, or one it may add to.
    pub async fn add_to_album(&self, id: &str, files: &[String]) -> Result<()> {
        let files = parse_files(files)?;
        let idx = self.index().await?;
        if files.iter().any(|f| !idx.entries.get(f).is_some_and(|e| !e.deleted)) {
            bail!("no such file in the library");
        }
        self.change_album_files(id, files, true).await
    }

    /// Takes this account's files out of an album. They stay in the library.
    pub async fn remove_from_album(&self, id: &str, files: &[String]) -> Result<()> {
        self.change_album_files(id, parse_files(files)?, false).await
    }

    async fn change_album_files(&self, id: &str, files: Vec<ObjectId>, add: bool) -> Result<()> {
        let mut shared = self.state().await.shared_albums.into_iter().find(|a| a.album == id);
        let joined = shared.as_ref().is_some_and(|a| a.owner != self.account_id());
        if joined {
            // The owner may have changed the key or the people since: add under what is true now.
            let sync = self.sync_albums().await?;
            shared = self.state().await.shared_albums.into_iter().find(|a| a.album == id);
            match shared.as_ref().map(|a| a.role) {
                Some(AlbumRole::Contributor) => {}
                Some(_) if add => bail!("the album's owner lets you look, not add"),
                Some(_) => {}
                None => {
                    bail!("you are no longer in that album{}", if sync.ended.is_empty() { "" } else { " (it ended)" })
                }
            }
        } else {
            self.own_album(id).await?;
        }
        let (album, now) = (id.to_string(), now_ms());
        self.change_index(move |idx| {
            if joined {
                let a = idx.albums.entry(album.clone()).or_default();
                a.joined = true;
            }
            for f in &files {
                idx.put_in_album(&album, *f, add, now);
            }
        })
        .await?;
        if shared.is_some() { self.publish_one(id).await } else { Ok(()) }
    }

    // -----------------------------------------------------------------------------------------
    // Looking inside

    /// This account's files in an album, as a feed lists them: where every piece is now.
    async fn album_items(&self, id: &AlbumId) -> Result<Vec<FeedItem>> {
        let idx = self.index().await?;
        let idx = &idx;
        let mut out: Vec<FeedItem> = stream::iter(idx.album_files(id))
            .map(|(f, added)| async move {
                let e = &idx.entries[&f];
                let m = self.manifest(&f, e).await?;
                let name = e.name.clone().unwrap_or_else(|| m.name.clone());
                FeedItem::from_manifest(f, added, &name, &m).ok_or_else(|| {
                    anyhow!("{name} is stored the old way (whole, on the home node); repair the library first")
                })
            })
            .buffer_unordered(8)
            .filter_map(|r: Result<FeedItem>| async move { r.map_err(|e| warn!("album: skipping a file: {e:#}")).ok() })
            .collect()
            .await;
        out.sort_by_key(|i| i.id);
        Ok(out)
    }

    /// Opens an album: everyone's files in it.
    pub async fn open_album(&self, id: &str) -> Result<AlbumView> {
        self.look_in_album(id, true).await
    }

    async fn look_in_album(&self, id: &str, online: bool) -> Result<AlbumView> {
        let id = id.to_string();
        let me = self.account_id();
        let state = self.state().await;
        let idx = self.index().await?;
        // Whether it exists at all, before asking anyone.
        self.album_info(&id, &state, &idx)?;
        let mut open = OpenAlbum { parts: Vec::new(), files: Vec::new(), at: Vec::new(), keys: HashMap::new() };
        let mut files = Vec::new();
        let mut missing = Vec::new();
        let have = self.copied().await?;
        open.add(&me, "", true, ShareId([0; 32]), vec![], vec![], self.album_items(&id).await?, &have, &mut files);
        if let Some(a) = state.shared_albums.iter().find(|a| a.album == id) {
            let get = async |who: AccountId, nodes: Vec<NodeRef>| {
                if online {
                    self.fetch_feed(&a.key, &who, &nodes).await
                } else {
                    Ok(self.cached_body(&a.key, &who).map(|(_, b)| b))
                }
            };
            let mut about = None;
            let mut theirs = HashMap::new();
            if a.owner != me {
                match get(a.owner, self.nodes_of(&a.owner, &state)).await {
                    Ok(Some(b)) => {
                        about = b.about.clone();
                        theirs.insert(a.owner, Ok(Some(b)));
                    }
                    other => {
                        theirs.insert(a.owner, other);
                    }
                }
            }
            let writers = self.writers(a, about.as_ref(), &state);
            let rest = writers.iter().filter(|(w, _)| *w != a.owner);
            let got = join_all(rest.map(|(w, n)| async { (*w, get(*w, n.clone()).await) })).await;
            theirs.extend(got);
            let members = about.as_ref().map(|ab| &ab.members).unwrap_or(&a.members);
            for (who, _) in &writers {
                // This account's own name for them, else what the owner calls them.
                let name = state
                    .friends
                    .iter()
                    .find(|f| f.account == *who && !f.name.is_empty())
                    .map(|f| f.name.clone())
                    .or_else(|| members.iter().find(|m| m.account == *who).map(|m| m.name.clone()))
                    .or_else(|| (*who == a.owner).then(|| self.person(who, &state)))
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| who.short());
                match theirs.remove(who) {
                    Some(Ok(Some(b))) => {
                        let feed = feed_id(&a.key.epoch, who);
                        open.add(who, &name, false, feed, b.nodes, b.grants, b.items, &have, &mut files);
                    }
                    // Someone who may add and has not yet has no feed; the owner always does.
                    Some(Ok(None)) if *who != a.owner => {}
                    Some(Err(e)) => {
                        warn!(who = %who.short(), "album: a part could not be read: {e:#}");
                        missing.push(name);
                    }
                    _ => missing.push(name),
                }
            }
        }
        // What was fetched is cached now, so the figures agree with the files.
        let album = self.album_info(&id, &state, &idx)?;
        files.sort_by_key(|f: &AlbumFile| (std::cmp::Reverse(f.created_ms), f.key.clone()));
        self.albums.open.lock().expect("open albums").insert(id, Arc::new(open));
        Ok(AlbumView { album, files, missing })
    }

    /// The album as last opened; opened from what this device has if it was not.
    async fn opened(&self, id: &str) -> Result<Arc<OpenAlbum>> {
        let get = || self.albums.open.lock().expect("open albums").get(id).cloned();
        if let Some(o) = get() {
            return Ok(o);
        }
        self.look_in_album(id, false).await?;
        get().context("no such album")
    }

    /// The album as last opened with every one of `keys` in it, looking again if one is not.
    async fn opened_with(&self, id: &str, keys: &[String]) -> Result<(Arc<OpenAlbum>, Vec<usize>)> {
        let find = |o: &OpenAlbum| keys.iter().map(|k| o.keys.get(k).copied()).collect::<Option<Vec<usize>>>();
        let o = self.opened(id).await?;
        if let Some(which) = find(&o) {
            return Ok((o, which));
        }
        self.look_in_album(id, true).await?;
        let o = self.opened(id).await?;
        let which = find(&o).context("that is no longer in the album")?;
        Ok((o, which))
    }

    /// The thumbnail of a file in an album (by [`AlbumFile::key`]), cached on this device.
    pub async fn album_thumb(&self, id: &str, key: &str) -> Result<PathBuf> {
        let (o, which) = self.opened_with(id, &[key.to_string()]).await?;
        self.remote_thumb(&*o, which[0]).await
    }

    /// Saves files from an album (by key; none: all of them) into a folder on this device.
    pub async fn download_album(
        &self,
        id: &str,
        keys: &[String],
        out_dir: &Path,
        progress: impl Fn(u64, u64) + Sync,
    ) -> Result<Vec<PathBuf>> {
        let (o, which) = self.opened_with(id, keys).await?;
        self.save_remote(&*o, &which, out_dir, progress).await
    }

    /// Copies other people's files from an album (by key; none: all of theirs) into this
    /// account's library, in `dir` (`None`: the root). Those it already has are not added again.
    pub async fn import_album(
        &self,
        id: &str,
        keys: &[String],
        dir: Option<String>,
        progress: impl Fn(u64, u64) + Sync,
    ) -> Result<Imported> {
        let (o, mut which) = self.opened_with(id, keys).await?;
        if keys.is_empty() {
            which = (0..o.files.len()).collect();
        }
        which.retain(|i| !o.parts[o.at[*i].0].mine);
        if which.is_empty() {
            bail!("those files are already yours");
        }
        self.import_remote(&*o, &which, dir, progress).await
    }

    // -----------------------------------------------------------------------------------------
    // Who is in it

    /// Sets who is in one of this account's albums, all of them at once; nobody: stops sharing
    /// it. They must be friends, or in it already (let in by an invite link). Taking someone out gives the album a new key: they keep what
    /// they already saved, and can read nothing published from then on.
    pub async fn set_album_members(&self, id: &str, people: &[AlbumPerson]) -> Result<()> {
        let album = self.own_album(id).await?;
        let state = self.state().await;
        let me = self.account_id();
        let before = state.shared_albums.iter().find(|a| a.album == id);
        if people.is_empty() && before.is_none() {
            return Ok(());
        }
        if people.len() > MAX_ALBUM_READERS {
            bail!("an album holds at most {MAX_ALBUM_READERS} people");
        }
        if state.home_nodes.is_empty() {
            bail!("sharing an album needs a node of your own to keep it on");
        }
        let now = now_ms();
        let mut members: Vec<AlbumMember> = Vec::with_capacity(people.len());
        for p in people {
            let account: AccountId = p.account.parse().map_err(|e| anyhow!("{}: {e}", p.account))?;
            let known = before.and_then(|b| b.members.iter().find(|m| m.account == account));
            let (name, nodes) = match (state.friends.iter().find(|f| f.account == account), known) {
                (Some(f), _) => (f.name.clone(), f.nodes.iter().map(unlabelled).collect()),
                (None, Some(m)) => (m.name.clone(), m.nodes.clone()),
                (None, None) => bail!("add them as a friend first, or send them an invite link"),
            };
            if p.role == AlbumRole::Owner {
                bail!("an album has one owner");
            }
            if members.iter().any(|m| m.account == account) {
                bail!("{name} is there twice");
            }
            self.keys_of(&account).await.with_context(|| {
                format!(
                    "{} has to open Ursa once more before you can share with them (and have you as a friend)",
                    if name.is_empty() { account.short() } else { name.clone() }
                )
            })?;
            members.push(AlbumMember {
                account,
                name,
                role: p.role,
                nodes,
                since_ms: known.map_or(now, |m| m.since_ms),
            });
        }
        let stays = |m: &AlbumMember| members.iter().any(|n| n.account == m.account);
        let rotate = before.is_none_or(|b| !b.members.iter().all(stays));
        // An invite link they still have must not let them back in.
        let out: Vec<AccountId> =
            before.into_iter().flat_map(|b| b.members.iter().filter(|m| !stays(m)).map(|m| m.account)).collect();
        let (album_id, fresh) = (id.to_string(), AlbumKey::generate());
        let shared = !members.is_empty();
        self.update(move |s| {
            let old = s.shared_albums.iter().position(|a| a.album == album_id).map(|i| s.shared_albums.remove(i));
            for l in s.album_links.iter_mut().filter(|l| l.album == album_id) {
                l.refused.extend(out.iter().filter(|a| !l.refused.contains(a)).copied().collect::<Vec<_>>());
            }
            if let Some(o) = &old
                && rotate
            {
                end_feed(s, &o.key, &me, (!shared).then(|| album_id.clone()), now);
            }
            if shared {
                s.shared_albums.push(SharedAlbum {
                    album: album_id.clone(),
                    key: old.as_ref().filter(|_| !rotate).map_or_else(|| fresh.clone(), |o| o.key.clone()),
                    role: AlbumRole::Owner,
                    owner: me,
                    name: album.name.clone(),
                    changed_ms: old.as_ref().map_or(now, |o| now.max(o.changed_ms + 1)),
                    since_ms: old.as_ref().map_or(now, |o| o.since_ms),
                    owner_name: String::new(),
                    owner_nodes: vec![],
                    members: members.clone(),
                });
            }
        })
        .await?;
        info!(album = %short(id), people = people.len(), new_key = rotate, "album members set");
        self.publish_one(id).await
    }

    /// A friend's public keys: from this device, else as they last showed them to one of this
    /// account's nodes.
    async fn keys_of(&self, who: &AccountId) -> Result<AccountPublic> {
        let dir = self.device.data_dir().join("cache").join("certs");
        let path = dir.join(format!("{who}.json"));
        let good = |c: &DeviceCert| c.account.id == *who && c.verify_for(&c.device);
        if let Some(c) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<DeviceCert>(&b).ok())
            && good(&c)
        {
            return Ok(c.account);
        }
        for n in self.state().await.home_nodes {
            match async { self.node(&n).await?.account_cert(*who).await }.await {
                Ok(Some(c)) if good(&c) => {
                    self.keep_cert(&c);
                    return Ok(c.account);
                }
                Ok(_) => {}
                Err(e) => warn!(node = %short(&n.id), "ask for a friend's keys: {e:#}"),
            }
        }
        bail!("none of your nodes has seen them yet")
    }

    fn keep_cert(&self, c: &DeviceCert) {
        let dir = self.device.data_dir().join("cache").join("certs");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{}.json", c.account.id)), serde_json::to_vec(c).expect("json"));
    }

    // -----------------------------------------------------------------------------------------
    // Invite links: letting in someone who is not a friend

    fn link_info(&self, l: &AlbumLink, state: &AccountState, name: &str) -> AlbumLinkInfo {
        let code = InviteCode {
            v: albums::VERSION,
            album: l.album.clone(),
            name: name.to_string(),
            owner: self.account_id(),
            owner_name: state.name.clone(),
            nodes: state.home_nodes.iter().take(MAX_GRANT_HOMES).map(unlabelled).collect(),
            secret: l.secret,
            role: l.role,
            expires_ms: l.expires_ms,
        };
        AlbumLinkInfo {
            id: l.door().to_hex(),
            album: l.album.clone(),
            link: code.encode(),
            role: l.role,
            created_ms: l.created_ms,
            expires_ms: l.expires_ms,
            uses: l.uses,
            joined: l.joined.len() as u32,
            approve: l.approve,
            open: l.is_open(now_ms()),
        }
    }

    /// The invite links to one of this account's albums, newest first.
    pub async fn album_links(&self, id: &str) -> Result<Vec<AlbumLinkInfo>> {
        let album = self.own_album(id).await?;
        let state = self.state().await;
        let links = state.album_links.iter().filter(|l| l.album == id);
        let mut out: Vec<AlbumLinkInfo> = links.map(|l| self.link_info(l, &state, &album.name)).collect();
        out.sort_by_key(|l| std::cmp::Reverse(l.created_ms));
        Ok(out)
    }

    /// Makes a link that lets whoever opens it in Ursa ask to join one of this account's albums,
    /// without being a friend. They get no space on this account's nodes.
    pub async fn create_album_link(&self, id: &str, opts: AlbumLinkOptions) -> Result<AlbumLinkInfo> {
        let album = self.own_album(id).await?;
        if opts.role == AlbumRole::Owner {
            bail!("an album has one owner");
        }
        if opts.expires_in_ms <= 0 || opts.expires_in_ms > MAX_INVITE_MS {
            bail!("an invite link lasts at most 30 days");
        }
        if opts.uses == Some(0) {
            bail!("an invite link has to let someone in");
        }
        if self.state().await.home_nodes.is_empty() {
            bail!("sharing an album needs a node of your own to keep it on");
        }
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).expect("OS randomness");
        let now = now_ms();
        let link = AlbumLink {
            album: id.to_string(),
            secret,
            role: opts.role,
            created_ms: now,
            expires_ms: now + opts.expires_in_ms,
            uses: opts.uses,
            approve: opts.approve,
            joined: vec![],
            refused: vec![],
        };
        let new = link.clone();
        let state = self.update(move |s| s.album_links.push(new.clone())).await?;
        if let Err(e) = self.open_doors(&state).await {
            self.update(move |s| s.album_links.retain(|l| l.secret != secret)).await?;
            return Err(e.context("your nodes did not take the link (they may need a newer version of Ursa)"));
        }
        info!(album = %short(id), door = %link.door().short(), approve = link.approve, "album invite link made");
        Ok(self.link_info(&link, &state, &album.name))
    }

    /// Stops an invite link. Who is already in stays in.
    pub async fn stop_album_link(&self, link: &str) -> Result<()> {
        let id = link.to_string();
        let state = self.update(move |s| s.album_links.retain(|l| l.door().to_hex() != id)).await?;
        // Not reached now: nobody is let in by it anyway, and the next sync closes it there.
        if let Err(e) = self.open_doors(&state).await {
            warn!("album: close an invite link: {e:#}");
        }
        Ok(())
    }

    /// Tells the home nodes which links are open. Returns who is waiting.
    async fn open_doors(&self, state: &AccountState) -> Result<Vec<AlbumKnock>> {
        let now = now_ms();
        let doors: Vec<AlbumDoor> = state
            .album_links
            .iter()
            .filter(|l| l.is_open(now))
            .map(|l| AlbumDoor { id: l.door(), until_ms: l.expires_ms })
            .collect();
        let got = join_all(state.home_nodes.iter().map(|n| {
            let doors = doors.clone();
            async move { self.node(n).await?.album_doors(doors).await }
        }))
        .await;
        let mut knocks: HashMap<(ShareId, AccountId), AlbumKnock> = HashMap::new();
        let mut failed = None;
        let mut any = false;
        for r in got {
            match r {
                Ok(ks) => {
                    any = true;
                    for k in ks {
                        let at = (k.door, k.cert.account.id);
                        if knocks.get(&at).is_none_or(|x| x.at_ms < k.at_ms) {
                            knocks.insert(at, k);
                        }
                    }
                }
                Err(e) => failed = Some(e),
            }
        }
        match failed {
            Some(e) if !any => Err(e),
            _ => Ok(knocks.into_values().collect()),
        }
    }

    /// Drops a knock from the home nodes; with `cert`, they keep the person's keys.
    async fn answered(&self, door: ShareId, who: AccountId, cert: Option<&DeviceCert>) {
        for r in join_all(
            self.state()
                .await
                .home_nodes
                .iter()
                .map(async |n| self.node(n).await?.album_answered(door, who, cert).await),
        )
        .await
        {
            if let Err(e) = r {
                warn!("album: answer a request: {e:#}");
            }
        }
    }

    /// Looks who is at the doors: lets in those a link lets in by itself, and lists the others.
    async fn answer_doors(&self, out: &mut AlbumSync) {
        let state = self.state().await;
        if state.album_links.is_empty() {
            self.albums.waiting.lock().expect("waiting").clear();
            return;
        }
        let knocks = match self.open_doors(&state).await {
            Ok(k) => k,
            Err(e) => {
                warn!("album: look who is waiting: {e:#}");
                out.problems.push(format!("couldn't check who asked to join your albums: {e:#}"));
                return;
            }
        };
        let idx = self.index().await.unwrap_or_default();
        let mut waiting = HashMap::new();
        for k in knocks {
            let who = k.cert.account.id;
            // Again each time: letting one person in may have used the link up.
            let state = self.state().await;
            let Some(l) = state.album_links.iter().find(|l| l.door() == k.door).cloned() else { continue };
            let member =
                state.shared_albums.iter().any(|a| a.album == l.album && a.members.iter().any(|m| m.account == who));
            let body = KnockBody::open(&l.secret, &who, &k.sealed);
            let (true, Ok(body)) = (k.cert.verify_for(&k.cert.device) && who != self.account_id(), body) else {
                self.answered(k.door, who, None).await;
                continue;
            };
            if !member && (l.refused.contains(&who) || !l.is_open(now_ms())) {
                self.answered(k.door, who, None).await;
                continue;
            }
            let w = Waiting { door: k.door, role: l.role, cert: k.cert, body };
            if member || !l.approve {
                if let Err(e) = self.admit(&l.album, &w).await {
                    warn!(who = %who.short(), "album: let someone in: {e:#}");
                    out.problems.push(format!("{}: {e:#}", person_name(&w.body.name, &who)));
                }
                continue;
            }
            out.requests.push(AlbumRequest {
                album: l.album.clone(),
                album_name: idx.albums.get(&l.album).map(|a| a.name.clone()).unwrap_or_default(),
                account: who.to_string(),
                name: match state.friends.iter().find(|f| f.account == who && !f.name.is_empty()) {
                    Some(f) => f.name.clone(),
                    None => person_name(&w.body.name, &who),
                },
                role: l.role,
                asked_ms: k.at_ms,
            });
            waiting.insert((l.album.clone(), who), w);
        }
        out.requests.sort_by(|a, b| (a.asked_ms, &a.account).cmp(&(b.asked_ms, &b.account)));
        *self.albums.waiting.lock().expect("waiting") = waiting;
    }

    /// Puts someone who came with an invite link in the album (or, if they are in it, notes where
    /// their nodes are now), and publishes that.
    async fn admit(&self, album: &AlbumId, w: &Waiting) -> Result<()> {
        let who = w.cert.account.id;
        let own = self.own_album(album).await?;
        self.keep_cert(&w.cert);
        let state = self.state().await;
        if let Some(a) = state.shared_albums.iter().find(|a| a.album == *album)
            && a.members.len() >= MAX_ALBUM_READERS
            && !a.members.iter().any(|m| m.account == who)
        {
            bail!("an album holds at most {MAX_ALBUM_READERS} people");
        }
        let friend = state.friends.iter().find(|f| f.account == who);
        let name = friend.map(|f| f.name.clone()).filter(|n| !n.is_empty());
        let member = AlbumMember {
            account: who,
            name: name.unwrap_or_else(|| person_name(&w.body.name, &who)),
            role: w.role,
            nodes: friend.map_or(&w.body.nodes, |f| &f.nodes).iter().map(unlabelled).collect(),
            since_ms: now_ms(),
        };
        let (id, door, me, now, fresh) = (album.clone(), w.door, self.account_id(), now_ms(), AlbumKey::generate());
        let state = self
            .update(move |s| {
                if let Some(l) = s.album_links.iter_mut().find(|l| l.door() == door)
                    && !l.joined.contains(&who)
                {
                    l.joined.push(who);
                }
                if !s.shared_albums.iter().any(|a| a.album == id) {
                    s.shared_albums.push(SharedAlbum {
                        album: id.clone(),
                        key: fresh.clone(),
                        role: AlbumRole::Owner,
                        owner: me,
                        name: own.name.clone(),
                        changed_ms: now,
                        since_ms: now,
                        owner_name: String::new(),
                        owner_nodes: vec![],
                        members: vec![],
                    });
                }
                let a = s.shared_albums.iter_mut().find(|a| a.album == id).expect("just made");
                match a.members.iter_mut().find(|m| m.account == who) {
                    Some(m) if m.nodes == member.nodes => return,
                    Some(m) => m.nodes = member.nodes.clone(),
                    None => a.members.push(member.clone()),
                }
                a.changed_ms = now.max(a.changed_ms + 1);
            })
            .await?;
        info!(album = %short(album), who = %who.short(), "album: let someone in");
        self.answered(w.door, who, Some(&w.cert)).await;
        if state.album_links.iter().any(|l| l.door() == w.door && !l.is_open(now))
            && let Err(e) = self.open_doors(&state).await
        {
            warn!("album: close a used-up invite link: {e:#}");
        }
        self.publish_one(album).await
    }

    /// Lets someone who asked ([`AlbumSync::requests`]) in to an album, or turns them down: the
    /// link they used then no longer works for them.
    pub async fn answer_album_request(&self, album: &str, account: &str, accept: bool) -> Result<()> {
        let who: AccountId = account.parse().map_err(|e| anyhow!("{account}: {e}"))?;
        let at = (album.to_string(), who);
        let get = || self.albums.waiting.lock().expect("waiting").get(&at).cloned();
        let w = match get() {
            Some(w) => w,
            None => {
                self.answer_doors(&mut AlbumSync::default()).await;
                get().context("they are no longer asking")?
            }
        };
        if accept {
            self.admit(&at.0, &w).await?;
        } else {
            let door = w.door;
            self.update(move |s| {
                if let Some(l) = s.album_links.iter_mut().find(|l| l.door() == door)
                    && !l.refused.contains(&who)
                {
                    l.refused.push(who);
                }
            })
            .await?;
            self.answered(door, who, None).await;
        }
        self.albums.waiting.lock().expect("waiting").remove(&at);
        Ok(())
    }

    /// What an invite link is to, without telling anyone it was opened.
    pub async fn peek_album_link(&self, link: &str) -> Result<InvitePeek> {
        let c = InviteCode::decode(link).map_err(|_| anyhow!("that is not a whole album invite link"))?;
        let state = self.state().await;
        let id = joined_id(&c.owner, &c.album);
        let status = if c.owner == self.account_id() {
            "yours"
        } else if state.shared_albums.iter().any(|a| a.album == id) {
            "joined"
        } else if c.expires_ms <= now_ms() {
            "expired"
        } else if state.asked_albums.iter().any(|a| a.album == id) {
            "asked"
        } else {
            "open"
        };
        Ok(InvitePeek {
            id,
            name: person_name(&c.name, &c.owner),
            owner: person_name(&c.owner_name, &c.owner),
            role: c.role,
            expires_ms: c.expires_ms,
            status: status.to_string(),
        })
    }

    /// Uses an invite link: asks the album's owner to be let in. The owner learns this account's
    /// id, name and nodes; once let in, so do the others in the album. The album turns up in
    /// [`Session::sync_albums`] once the owner's app has let this account in.
    pub async fn ask_for_album(&self, link: &str) -> Result<InvitePeek> {
        let peek = self.peek_album_link(link).await?;
        match peek.status.as_str() {
            "yours" => bail!("that is one of your own albums"),
            "joined" => bail!("you are already in that album"),
            "expired" => bail!("this invite link has expired"),
            _ => {}
        }
        let c = InviteCode::decode(link).map_err(|e| anyhow!("{e}"))?;
        let (me, state) = (self.account_id(), self.state().await);
        if c.role == AlbumRole::Contributor && state.home_nodes.is_empty() {
            bail!("adding to an album needs a node of your own to keep your files on");
        }
        let nodes = state.home_nodes.iter().take(MAX_GRANT_HOMES).map(unlabelled).collect();
        let sealed = KnockBody { name: state.name.clone(), nodes }.seal(&c.secret, &me);
        let door = door_id(&c.secret);
        let got = join_all(c.nodes.iter().map(|n| {
            let sealed = sealed.clone();
            async move { self.node(n).await?.album_knock(c.owner, door, sealed).await }
        }))
        .await;
        if !got.iter().any(Result::is_ok) {
            let e = got.into_iter().find_map(Result::err).context("the link names no nodes")?;
            return Err(e.context("couldn't ask to join"));
        }
        let ask = AskedAlbum {
            album: peek.id.clone(),
            name: peek.name.clone(),
            owner: c.owner,
            owner_name: peek.owner.clone(),
            nodes: c.nodes.clone(),
            asked_ms: now_ms(),
            until_ms: c.expires_ms.min(now_ms() + MAX_INVITE_MS) + KEEP_ASKING_MS,
        };
        self.update(move |s| {
            s.declined_albums.remove(&ask.album);
            s.asked_albums.retain(|a| a.album != ask.album);
            s.asked_albums.push(ask.clone());
        })
        .await?;
        info!(album = %short(&peek.id), "asked to join an album");
        Ok(InvitePeek { status: "asked".into(), ..peek })
    }

    /// Stops waiting to be let in to an album.
    pub async fn cancel_album_ask(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.update(move |s| s.asked_albums.retain(|a| a.album != id)).await.map(|_| ())
    }

    /// Joins an album offered to this account.
    pub async fn join_album(&self, id: &str) -> Result<()> {
        let known = self.albums.offers.lock().expect("offers").get(id).cloned();
        let o = match known {
            Some(o) => o,
            None => {
                self.sync_albums().await?;
                self.albums
                    .offers
                    .lock()
                    .expect("offers")
                    .get(id)
                    .cloned()
                    .context("that album is no longer offered")?
            }
        };
        let a = SharedAlbum {
            album: id.to_string(),
            key: o.body.key,
            role: o.body.role,
            owner: o.owner,
            name: o.body.name,
            changed_ms: o.body.changed_ms,
            since_ms: o.body.since_ms,
            owner_name: String::new(),
            owner_nodes: vec![],
            members: vec![],
        };
        self.update(move |s| {
            s.declined_albums.remove(&a.album);
            if !s.shared_albums.iter().any(|x| x.album == a.album) {
                s.shared_albums.push(a.clone());
            }
        })
        .await?;
        info!(album = %short(id), "joined an album");
        Ok(())
    }

    /// Leaves someone's album (what this account added goes with it, and stays in its library),
    /// or turns down an offer of one.
    pub async fn leave_album(&self, id: &str) -> Result<()> {
        let me = self.account_id();
        let joined = self.state().await.shared_albums.into_iter().find(|a| a.album == id);
        let since = match &joined {
            Some(a) if a.owner == me => bail!("that album is yours: delete it, or stop sharing it"),
            Some(a) => a.since_ms,
            None => {
                let o = self.albums.offers.lock().expect("offers");
                o.get(id).context("no such album")?.body.since_ms
            }
        };
        let (album, now) = (id.to_string(), now_ms());
        self.update(move |s| {
            drop_joined(s, &album, &me, now);
            s.declined_albums.insert(album.clone(), since);
        })
        .await?;
        self.forget_joined(&[id.to_string()]).await?;
        let _one = self.albums.busy.lock().await;
        self.tell_ended().await;
        Ok(())
    }

    /// Empties what this account was adding to albums it is no longer in, so nothing of it comes
    /// back if it is let in again.
    async fn forget_joined(&self, ids: &[AlbumId]) -> Result<()> {
        let idx = self.index().await?;
        let had: Vec<AlbumId> = ids.iter().filter(|i| !idx.album_files(i).is_empty()).cloned().collect();
        for i in ids {
            self.albums.open.lock().expect("open albums").remove(i);
        }
        if had.is_empty() {
            return Ok(());
        }
        let now = now_ms();
        self.change_index(move |idx| {
            for id in &had {
                for (f, _) in idx.album_files(id) {
                    idx.put_in_album(id, f, false, now);
                }
            }
        })
        .await
    }

    // -----------------------------------------------------------------------------------------
    // Keeping up

    /// Whose nodes may hold offers for this account, and which of their albums it wants to hear
    /// about (`None`: any). Friends offer what they like; anyone else, only an album this account
    /// is in or asked for.
    fn offerers(&self, state: &AccountState) -> Vec<Offerer> {
        let mut out: Vec<Offerer> = state.friends.iter().map(|f| (f.account, f.nodes.clone(), None)).collect();
        let me = self.account_id();
        let joined = state.shared_albums.iter().filter(|a| a.owner != me).map(|a| (a.owner, &a.owner_nodes, &a.album));
        let asked = state.asked_albums.iter().map(|a| (a.owner, &a.nodes, &a.album));
        for (owner, nodes, album) in joined.chain(asked) {
            match out.iter_mut().find(|(w, ..)| *w == owner) {
                Some((_, _, None)) => {}
                Some((_, have, Some(wanted))) => {
                    wanted.insert(album.clone());
                    for n in nodes {
                        if !have.iter().any(|h| h.id == n.id) {
                            have.push(n.clone());
                        }
                    }
                }
                None => out.push((owner, nodes.clone(), Some(HashSet::from([album.clone()])))),
            }
        }
        out
    }

    /// The offers for this account on those people's nodes, newest of each album, and the people
    /// every node of whom answered (what they do not offer, they do not share).
    async fn find_offers(&self, state: &AccountState) -> (HashMap<AlbumId, Offered>, HashSet<AccountId>) {
        let from = self.offerers(state);
        let asked = join_all(from.iter().map(|(who, nodes, _)| async move {
            let got = join_all(nodes.iter().map(|n| async move { self.node(n).await?.album_offers().await })).await;
            let all = !got.is_empty() && got.iter().all(Result::is_ok);
            (*who, all, got.into_iter().flatten().flatten().collect::<Vec<AlbumOffer>>())
        }))
        .await;
        let mut found: HashMap<AlbumId, Offered> = HashMap::new();
        let mut answered = HashSet::new();
        for (who, all, offers) in asked {
            if all {
                answered.insert(who);
            }
            for o in offers {
                // A node may hold offers of others who own it too.
                let Some((owner, _, wanted)) = from.iter().find(|(w, ..)| *w == o.from.id) else { continue };
                let id = joined_id(owner, &o.album);
                if wanted.as_ref().is_some_and(|w| !w.contains(&id)) {
                    continue;
                }
                let Ok(body) = o.open(&self.account, owner) else {
                    warn!(from = %owner.short(), "an album offer that does not open");
                    continue;
                };
                if body.role == AlbumRole::Owner {
                    continue;
                }
                if found.get(&id).is_none_or(|x| x.body.changed_ms < body.changed_ms) {
                    let owner_name = self.person(owner, state);
                    found.insert(id, Offered { owner: *owner, owner_name, body });
                }
            }
        }
        (found, answered)
    }

    /// Brings shared albums up to date, both ways: new offers, new keys and people from the
    /// owners of the albums this account is in, then this account's own parts.
    pub async fn sync_albums(&self) -> Result<AlbumSync> {
        let mut out = AlbumSync::default();
        // Before taking the lock: letting someone in publishes the album, which takes it.
        self.answer_doors(&mut out).await;
        let _one = self.albums.busy.lock().await;
        let me = self.account_id();
        let state = self.state().await;
        out.expecting = !state.asked_albums.is_empty() || state.album_links.iter().any(|l| l.is_open(now_ms()));
        if state.friends.is_empty()
            && state.shared_albums.is_empty()
            && state.ended_feeds.is_empty()
            && state.asked_albums.is_empty()
        {
            return Ok(out);
        }
        let (found, answered) = self.find_offers(&state).await;
        let mut newer: Vec<(AlbumId, OfferBody)> = Vec::new();
        let mut gone: Vec<AlbumId> = Vec::new();
        for a in state.shared_albums.iter().filter(|a| a.owner != me) {
            match found.get(&a.album) {
                Some(o) if o.body.changed_ms > a.changed_ms => newer.push((a.album.clone(), o.body.clone())),
                Some(_) => {}
                None if answered.contains(&a.owner) => {
                    gone.push(a.album.clone());
                    out.ended.push(a.name.clone());
                }
                None => {}
            }
        }
        if !newer.is_empty() || !gone.is_empty() {
            info!(changed = newer.len(), ended = gone.len(), "albums: changed by their owners");
            let (gone_too, now) = (gone.clone(), now_ms());
            self.update(move |s| {
                for id in &gone_too {
                    drop_joined(s, id, &me, now);
                }
                for (id, b) in &newer {
                    let Some(i) = s.shared_albums.iter().position(|a| a.album == *id) else { continue };
                    let old = s.shared_albums[i].clone();
                    if old.role == AlbumRole::Contributor
                        && (b.role != AlbumRole::Contributor || old.key.epoch != b.key.epoch)
                    {
                        end_feed(s, &old.key, &me, None, now);
                    }
                    let a = &mut s.shared_albums[i];
                    (a.key, a.role) = (b.key.clone(), b.role);
                    (a.name, a.changed_ms, a.since_ms) = (b.name.clone(), b.changed_ms, b.since_ms);
                }
            })
            .await?;
            self.forget_joined(&gone).await?;
        }
        self.settle_asked(&found, &mut out).await?;
        let state = self.state().await;
        out.invites = found
            .iter()
            .filter(|(id, o)| {
                !state.shared_albums.iter().any(|a| a.album == **id)
                    && state.declined_albums.get(*id).is_none_or(|t| *t < o.body.since_ms)
            })
            .map(|(id, o)| AlbumInvite {
                id: id.clone(),
                name: o.body.name.clone(),
                owner: o.owner_name.clone(),
                role: o.body.role,
            })
            .collect();
        out.invites.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
        *self.albums.offers.lock().expect("offers") = found;
        for a in state.shared_albums.iter().filter(|a| a.role != AlbumRole::Viewer) {
            if let Err(e) = self.publish(a, false).await {
                warn!(album = %short(&a.album), "album: publish: {e:#}");
                out.problems.push(format!("{}: {e:#}", a.name));
            }
        }
        self.tell_ended().await;
        Ok(out)
    }

    /// Joins the albums this account asked for and has been let in to, gives up on asks nobody
    /// answered, and notes where the owners of albums joined by link keep them now.
    async fn settle_asked(&self, found: &HashMap<AlbumId, Offered>, out: &mut AlbumSync) -> Result<()> {
        let (state, me, now) = (self.state().await, self.account_id(), now_ms());
        let mut let_in: Vec<SharedAlbum> = Vec::new();
        for a in &state.asked_albums {
            let Some(o) = found.get(&a.album).filter(|o| o.owner == a.owner) else { continue };
            out.joined.push(o.body.name.clone());
            let_in.push(SharedAlbum {
                album: a.album.clone(),
                key: o.body.key.clone(),
                role: o.body.role,
                owner: a.owner,
                name: o.body.name.clone(),
                changed_ms: o.body.changed_ms,
                since_ms: o.body.since_ms,
                owner_name: a.owner_name.clone(),
                owner_nodes: a.nodes.clone(),
                members: vec![],
            });
        }
        let moved: Vec<(AlbumId, Vec<NodeRef>)> = state
            .shared_albums
            .iter()
            .filter(|a| a.owner != me && !a.owner_nodes.is_empty())
            .filter_map(|a| {
                let nodes = self.cached_body(&a.key, &a.owner)?.1.about?.owner_nodes;
                (!nodes.is_empty() && nodes != a.owner_nodes).then(|| (a.album.clone(), nodes))
            })
            .collect();
        let stale = state.asked_albums.iter().any(|a| a.until_ms <= now);
        if !let_in.is_empty() || !moved.is_empty() || stale {
            info!(joined = let_in.len(), "albums: asked for");
            self.update(move |s| {
                s.asked_albums.retain(|a| a.until_ms > now && !let_in.iter().any(|l| l.album == a.album));
                for l in &let_in {
                    s.declined_albums.remove(&l.album);
                    if !s.shared_albums.iter().any(|x| x.album == l.album) {
                        s.shared_albums.push(l.clone());
                    }
                }
                for (id, nodes) in &moved {
                    if let Some(a) = s.shared_albums.iter_mut().find(|a| a.album == *id) {
                        a.owner_nodes = nodes.clone();
                    }
                }
            })
            .await?;
        }
        out.asked = self
            .state()
            .await
            .asked_albums
            .iter()
            .map(|a| AlbumAsk {
                id: a.album.clone(),
                name: a.name.clone(),
                owner: a.owner_name.clone(),
                asked_ms: a.asked_ms,
            })
            .collect();
        Ok(())
    }

    /// Publishes one album's part after a change here.
    async fn publish_one(&self, id: &str) -> Result<()> {
        let _one = self.albums.busy.lock().await;
        let r = match self.state().await.shared_albums.iter().find(|a| a.album == id) {
            Some(a) if a.role != AlbumRole::Viewer => self.publish(a, false).await,
            _ => Ok(()),
        };
        self.tell_ended().await;
        r.context("saved, but the others can't see it yet (it is tried again later)")
    }

    /// After the library changed in a way albums may show (files deleted, renamed, or their
    /// pieces moved): publishes the shared albums it touched. Never fails the change itself.
    pub(crate) async fn republish_albums(&self) {
        let state = self.state().await;
        for a in state.shared_albums.iter().filter(|a| a.role != AlbumRole::Viewer) {
            let _one = self.albums.busy.lock().await;
            if let Err(e) = self.publish(a, true).await {
                warn!(album = %short(&a.album), "album: publish after a library change: {e:#}");
            }
        }
    }

    /// Puts this account's part of an album on its home nodes, unless what is there already says
    /// the same. `quick`: trusts this device's copy about what is there.
    async fn publish(&self, a: &SharedAlbum, quick: bool) -> Result<()> {
        let me = self.account_id();
        let state = self.state().await;
        let now = now_ms();
        let homes = &state.home_nodes;
        if homes.is_empty() {
            bail!("sharing an album needs a node of your own to keep it on");
        }
        let (readers, about): (Vec<AccountId>, Option<AlbumAbout>) = if a.owner == me {
            let idx = self.index().await?;
            let album = idx.albums.get(&a.album).filter(|x| !x.deleted).context("that album was deleted")?;
            let about = AlbumAbout {
                name: album.name.clone(),
                created_ms: album.created_ms,
                cover: album.cover,
                owner_name: state.name.clone(),
                owner_nodes: homes.iter().take(MAX_GRANT_HOMES).map(unlabelled).collect(),
                members: a.members.clone(),
            };
            (a.members.iter().map(|m| m.account).collect(), Some(about))
        } else {
            let owners = match quick.then(|| self.cached_body(&a.key, &a.owner)).flatten() {
                Some((_, b)) => Some(b),
                None => self.fetch_feed(&a.key, &a.owner, &self.nodes_of(&a.owner, &state)).await?,
            };
            let about = owners.and_then(|b| b.about).context("the owner's part of the album is not there now")?;
            if !about.members.iter().any(|m| m.account == me && m.role == AlbumRole::Contributor) {
                bail!("the owner's list of people does not have you adding to it yet");
            }
            let others = about.members.iter().map(|m| m.account).filter(|m| *m != me);
            ([a.owner].into_iter().chain(others).collect(), None)
        };
        let items = self.album_items(&a.album).await?;
        let digest = ObjectId::of(&serde_json::to_vec(&(&items, &about, &readers))?).to_hex();
        let fid = feed_id(&a.key.epoch, &me);
        let same = |b: &FeedBody| b.digest == digest && b.until_ms - now > MAX_ALBUM_GRANT_MS / 2;

        let mut best = self.cached_feed(&fid);
        if quick && self.cached_body(&a.key, &me).is_some_and(|(_, b)| same(&b)) {
            return Ok(());
        }
        // What each home node has.
        let have = best.as_ref().map(|(f, _)| f.seq);
        let theirs = join_all(homes.iter().map(|n| async move {
            let c = self.node(n).await?;
            let got = c.album_get(me, fid, have).await?;
            Ok::<_, anyhow::Error>((c, got))
        }))
        .await;
        let mut reached: Vec<(NodeClient, Option<i64>)> = Vec::new();
        for (n, r) in homes.iter().zip(theirs) {
            match r {
                Ok((c, got)) => {
                    reached.push((c, got.as_ref().map(|(f, _)| f.seq)));
                    if let Some((f, Some(body))) = got
                        && best.as_ref().is_none_or(|(b, _)| f.seq > b.seq)
                    {
                        best = Some((f, body));
                    }
                }
                Err(e) => warn!(node = %short(&n.id), "album: a home node: {e:#}"),
            }
        }
        if reached.is_empty() {
            bail!("none of your nodes could be reached");
        }
        let standing = best.as_ref().and_then(|(f, b)| Some((f.seq, FeedBody::open(&a.key, &me, b).ok()?)));
        let (feed, sealed, until_ms) = match (&standing, best) {
            (Some((_, b)), Some((f, sealed))) if same(b) => (f, sealed, b.until_ms),
            // Nothing to add and nothing there: no feed yet.
            (None, None) if items.is_empty() && a.owner != me => return Ok(()),
            (_, last) => {
                let seq = now.max(last.map_or(0, |(f, _)| f.seq + 1));
                let until_ms = now + MAX_ALBUM_GRANT_MS - 120_000;
                let body = self.feed_body(&state, fid, seq, until_ms, digest, items, about, &readers);
                let sealed = body.seal(&a.key, &me);
                if sealed.len() as u64 > MAX_OBJECT {
                    bail!("the album is too big to share; split it in two");
                }
                (AlbumFeed::issue(&self.account, fid, seq, readers, &sealed), sealed, until_ms)
            }
        };
        self.cache_feed(&feed, &sealed);
        let behind: Vec<&NodeClient> =
            reached.iter().filter(|(_, seq)| *seq != Some(feed.seq)).map(|(c, _)| c).collect();
        if behind.is_empty() {
            return Ok(());
        }
        let mut offers = Vec::new();
        if a.owner == me {
            for m in &a.members {
                let body = OfferBody {
                    key: a.key.clone(),
                    role: m.role,
                    name: a.name.clone(),
                    changed_ms: a.changed_ms,
                    since_ms: m.since_ms,
                };
                let keys = self.keys_of(&m.account).await.with_context(|| format!("find {}'s keys", m.name))?;
                offers.push(AlbumOffer::issue(&self.account, &a.album, &keys, &body).map_err(|e| anyhow!("{e}"))?);
            }
        }
        // The feed last: a node that has it has the rest.
        let put = join_all(behind.iter().map(|c| {
            let (offers, feed, sealed) = (offers.clone(), &feed, &sealed);
            async move {
                c.share_live(fid, until_ms).await?;
                if a.owner == me {
                    c.album_offer(&a.album, offers).await?;
                }
                c.album_put(feed, sealed).await
            }
        }))
        .await;
        let failed: Vec<String> = put.iter().filter_map(|r| r.as_ref().err().map(|e| format!("{e:#}"))).collect();
        for f in &failed {
            warn!(album = %short(&a.album), "album: a home node did not take the feed: {f}");
        }
        if failed.len() == reached.len() {
            bail!("{}", failed[0]);
        }
        info!(album = %short(&a.album), readers = feed.readers.len(), bytes = sealed.len(), "album published");
        Ok(())
    }

    /// A feed's body: the items, and grants to everything they are made of.
    #[allow(clippy::too_many_arguments)]
    fn feed_body(
        &self,
        state: &AccountState,
        fid: ShareId,
        seq: i64,
        until_ms: i64,
        digest: String,
        items: Vec<FeedItem>,
        about: Option<AlbumAbout>,
        readers: &[AccountId],
    ) -> FeedBody {
        let mut per_node: BTreeMap<&str, BTreeSet<ObjectId>> = BTreeMap::new();
        for s in items.iter().flat_map(FeedItem::sets).flat_map(|s| &s.shards) {
            per_node.entry(&s.node).or_default().insert(s.id);
        }
        let pool = state.pool();
        let home: Vec<NodeRef> = state.home_nodes.iter().take(MAX_GRANT_HOMES).map(unlabelled).collect();
        let nodes = per_node
            .keys()
            .map(|id| match pool.iter().find(|n| n.id.eq_ignore_ascii_case(id)) {
                Some(n) => unlabelled(n),
                None => NodeRef { id: id.to_string(), ticket: None, label: String::new() },
            })
            .collect();
        let grants = per_node
            .iter()
            .flat_map(|(node, ids)| {
                let ids: Vec<ObjectId> = ids.iter().copied().collect();
                ids.chunks(MAX_GRANT_IDS).map(|c| (node.to_string(), c.to_vec())).collect::<Vec<_>>()
            })
            .map(|(node, ids)| {
                let body = AlbumGrantBody {
                    v: albums::VERSION,
                    feed: fid,
                    account: self.account.public().clone(),
                    node,
                    readers: readers.to_vec(),
                    home: home.clone(),
                    not_before_ms: until_ms + 120_000 - MAX_ALBUM_GRANT_MS - 60_000,
                    expires_ms: until_ms,
                    rev: seq,
                    ids,
                };
                AlbumGrant::issue(&self.account, body)
            })
            .collect();
        FeedBody { v: albums::VERSION, digest, items, nodes, grants, until_ms, about }
    }

    /// Tells the nodes about feeds that ended. What a home node was not told stays on the list.
    async fn tell_ended(&self) {
        let state = self.state().await;
        if state.ended_feeds.is_empty() {
            return;
        }
        let now = now_ms();
        let mut done: Vec<ShareId> = Vec::new();
        for e in &state.ended_feeds {
            let told = join_all(state.home_nodes.iter().map(async |n| {
                let c = self.node(n).await?;
                c.album_end(e.feed).await?;
                // Unless it was shared again since.
                if let Some(a) = e.album.as_ref().filter(|a| !state.shared_albums.iter().any(|x| x.album == **a)) {
                    c.album_offer(a, vec![]).await?;
                }
                Ok::<_, anyhow::Error>(())
            }))
            .await;
            // The other nodes ask the home nodes within a minute; told now, they stop at once.
            let homes = state.home_nodes.len();
            join_all(state.pool().iter().skip(homes).map(|n| async move {
                let _ = async { self.node(n).await?.revoke_share(e.feed).await }.await;
            }))
            .await;
            let _ = std::fs::remove_file(self.feed_path(&e.feed));
            if told.iter().all(Result::is_ok) || now - e.ended_ms > MAX_ALBUM_GRANT_MS {
                done.push(e.feed);
            } else {
                warn!(feed = %e.feed.short(), "album: a home node was not told a feed ended; trying again later");
            }
        }
        if !done.is_empty()
            && let Err(e) = self.update(move |s| s.ended_feeds.retain(|x| !done.contains(&x.feed))).await
        {
            warn!("album: {e:#}");
        }
    }

    // -----------------------------------------------------------------------------------------
    // Feeds

    fn feed_path(&self, id: &ShareId) -> PathBuf {
        self.device.data_dir().join("cache").join("feeds").join(id.to_hex())
    }

    /// A feed as this device last saw it: sealed as the nodes hold it.
    fn cached_feed(&self, id: &ShareId) -> Option<(AlbumFeed, Vec<u8>)> {
        let b = std::fs::read(self.feed_path(id)).ok()?;
        let split = b.iter().position(|c| *c == b'\n')?;
        let f: AlbumFeed = serde_json::from_slice(&b[..split]).ok()?;
        let body = b[split + 1..].to_vec();
        (f.id == *id && f.body.matches(&body)).then_some((f, body))
    }

    fn cache_feed(&self, f: &AlbumFeed, body: &[u8]) {
        let path = self.feed_path(&f.id);
        let mut b = serde_json::to_vec(f).expect("json");
        b.push(b'\n');
        b.extend_from_slice(body);
        let _ = std::fs::create_dir_all(path.parent().expect("has one"));
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, b).is_err() || std::fs::rename(&tmp, &path).is_err() {
            warn!("could not keep an album feed at {}", path.display());
        }
    }

    fn cached_body(&self, key: &AlbumKey, who: &AccountId) -> Option<(i64, FeedBody)> {
        let (f, b) = self.cached_feed(&feed_id(&key.epoch, who))?;
        Some((f.seq, FeedBody::open(key, who, &b).ok()?))
    }

    /// Someone's feed, the newest their nodes have. `None`: they have none.
    async fn fetch_feed(&self, key: &AlbumKey, who: &AccountId, nodes: &[NodeRef]) -> Result<Option<FeedBody>> {
        let id = feed_id(&key.epoch, who);
        let cached = self.cached_feed(&id);
        let have = cached.as_ref().map(|(f, _)| f.seq);
        // With a copy to show, a node that is off must not hold the album up for the whole dial.
        let wait = if cached.is_some() { WITH_A_COPY } else { Duration::from_secs(60) };
        let got = join_all(nodes.iter().map(|n| async move {
            tokio::time::timeout(wait, async { self.node(n).await?.album_get(*who, id, have).await })
                .await
                .unwrap_or_else(|_| Err(anyhow!("node {} is slow to answer", short(&n.id))))
        }))
        .await;
        let mut best = cached;
        let mut errors = Vec::new();
        let (mut answered, mut has_it) = (0, false);
        for r in got {
            match r {
                Ok(x) => {
                    answered += 1;
                    has_it |= x.is_some();
                    if let Some((f, Some(body))) = x
                        && best.as_ref().is_none_or(|(b, _)| f.seq > b.seq)
                    {
                        best = Some((f, body));
                    }
                }
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        if answered > 0 && !has_it && errors.is_empty() {
            // Every node of theirs says it is gone (or not for this account any more).
            let _ = std::fs::remove_file(self.feed_path(&id));
            return Ok(None);
        }
        let Some((f, sealed)) = best else {
            if errors.is_empty() {
                return Ok(None);
            }
            bail!("{}", errors.join("; "));
        };
        let body = FeedBody::open(key, who, &sealed).map_err(|e| anyhow!("{e}"))?;
        if Some(f.seq) != have {
            self.cache_feed(&f, &sealed);
        }
        Ok(Some(body))
    }
}

impl OpenAlbum {
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        who: &AccountId,
        name: &str,
        mine: bool,
        feed: ShareId,
        nodes: Vec<NodeRef>,
        grants: Vec<AlbumGrant>,
        items: Vec<FeedItem>,
        have: &HashSet<ObjectId>,
        out: &mut Vec<AlbumFile>,
    ) {
        let part = self.parts.len();
        self.parts.push(Part { feed, mine, nodes, grants, presented: Mutex::default() });
        for i in items {
            let key = file_key(who, &i.id);
            let f = &i.file;
            out.push(AlbumFile {
                key: key.clone(),
                file_id: mine.then(|| i.id.to_hex()),
                by: name.to_string(),
                added_ms: i.added_ms,
                name: f.name.clone(),
                size: f.size,
                mime: f.mime.clone(),
                created_ms: f.created_ms.unwrap_or(f.modified_ms),
                modified_ms: f.modified_ms,
                width: f.width,
                height: f.height,
                has_thumb: f.thumb.is_some(),
                have: mine || f.mark().is_some_and(|m| have.contains(&m)),
            });
            self.keys.insert(key, self.files.len());
            self.files.push(f.clone());
            self.at.push((part, i));
        }
    }

    /// A connection to a node with the part's grants for it presented.
    async fn node(&self, s: &Session, p: &Part, node: &str) -> Result<NodeClient> {
        let state = s.state().await;
        // This account's own address for it, if it has one, before the one someone else gave.
        let r = state
            .pool()
            .into_iter()
            .find(|n| n.id.eq_ignore_ascii_case(node))
            .or_else(|| p.nodes.iter().find(|n| n.id.eq_ignore_ascii_case(node)).cloned())
            .context("no address for that node")?;
        let c = s.node(&r).await?;
        let slot = p.presented.lock().await.entry(node.to_string()).or_default().clone();
        let mut on = slot.lock().await;
        let this = c.connection().stable_id();
        if *on != Some(this) {
            let mut any = false;
            for g in p.grants.iter().filter(|g| g.body.node.eq_ignore_ascii_case(node)) {
                c.album_grant(g).await?;
                any = true;
            }
            if !any {
                bail!("no grant for that node");
            }
            *on = Some(this);
        }
        Ok(c)
    }
}

impl Source for OpenAlbum {
    fn files(&self) -> &[SharedFile] {
        &self.files
    }

    async fn sealed(&self, s: &Session, file: usize, piece: Piece) -> Result<Vec<u8>> {
        let (part, item) = self.at.get(file).context("no such file")?;
        let p = &self.parts[*part];
        let (id, set): (ObjectId, &ShardSet) = match piece {
            Piece::Chunk(n) => {
                (item.file.chunks.get(n).context("no such piece")?.id, item.at.get(n).context("no such piece")?)
            }
            Piece::Thumb => (
                item.file.thumb.as_ref().context("this file has no thumbnail")?.id,
                item.thumb_at.as_ref().context("this file has no thumbnail")?,
            ),
        };
        if p.mine {
            return s.fetch_object(&id, set).await;
        }
        gather(
            &id,
            set,
            |node| s.is_down(node),
            |sh: &ShardRef| {
                let (node, id) = (sh.node.clone(), sh.id);
                async move { self.node(s, p, &node).await?.get_shared(p.feed, id).await }
            },
        )
        .await
    }
}

impl std::fmt::Display for AlbumInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let owner = if self.owner.is_empty() { "you" } else { &self.owner };
        write!(f, "{}\t{}\t{}\t{owner}\t{}", self.id, role_word(self.role), self.count, self.name)
    }
}
