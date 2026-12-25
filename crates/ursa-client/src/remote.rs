//! Files that are someone else's: behind a share link ([`crate::links`]) or in a shared album
//! ([`crate::albums`]). Saving them to this device, importing them into the library, and their
//! thumbnails are the same whichever they came from; only where a sealed chunk is fetched differs
//! ([`Source`]).
//!
//! What a [`SharedFile`] says was written by another person's device: names are made safe before
//! they are used as names here, and sizes are checked against what arrives.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use ursa_core::ObjectId;
use ursa_core::crypto::{SealedChunk, open_chunk, seal_chunk};
use ursa_core::folders::{name_key, new_folder_id, numbered};
use ursa_core::share::{SharedChunk, SharedFile};

use crate::folders::{Edit, disk_name};
use crate::library::{IN_FLIGHT, Item, NewFile, write_file};
use crate::objects::codes_for;
use crate::{Session, now_ms};

/// Files handled at once: a photo is a chunk or two, so one at a time would mostly wait.
const FILES_AT_ONCE: usize = 4;
/// Imported files are written into the library this many at a time, so a stop keeps what went before.
const COMMIT_EVERY: usize = 50;
/// Longest name kept, in characters: under every file system's 255 bytes for most scripts.
const MAX_NAME: usize = 120;

/// Which sealed chunk of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    Chunk(usize),
    Thumb,
}

/// Where another person's files come from.
pub(crate) trait Source: Sync {
    fn files(&self) -> &[SharedFile];
    /// The sealed bytes of a piece of `files()[file]`. Checked by the caller.
    fn sealed(&self, s: &Session, file: usize, piece: Piece) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

/// A name from another person as a file name anywhere.
fn safe_name(name: &str) -> String {
    let n = disk_name(name);
    if n.chars().count() <= MAX_NAME {
        return n;
    }
    // Shorten the stem, keep a short extension.
    let (stem, ext) = match n.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && e.chars().count() <= 10 => (s, format!(".{e}")),
        _ => (n.as_str(), String::new()),
    };
    let keep = MAX_NAME - ext.chars().count();
    disk_name(&format!("{}{ext}", stem.chars().take(keep).collect::<String>()))
}

/// A shared folder path as safe names; `..` and empty parts can't survive it.
fn safe_dir(dir: &str) -> Vec<String> {
    dir.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").map(safe_name).collect()
}

/// Checks a file's chunks add up to its size before anything is made from them.
fn check(f: &SharedFile) -> Result<()> {
    let sum = f.chunks.iter().try_fold(0u64, |a, c| a.checked_add(c.len));
    if sum != Some(f.size) {
        bail!("{} is described wrongly by whoever shared it", safe_name(&f.name));
    }
    Ok(())
}

fn picked<'a>(src: &'a impl Source, which: &[usize]) -> Result<Vec<(usize, &'a SharedFile)>> {
    let files = src.files();
    let all: Vec<usize> = if which.is_empty() { (0..files.len()).collect() } else { which.to_vec() };
    let mut seen = HashSet::new();
    let out: Vec<(usize, &SharedFile)> = all
        .into_iter()
        .filter(|i| seen.insert(*i))
        .map(|i| files.get(i).map(|f| (i, f)).ok_or_else(|| anyhow!("no file {i} there")))
        .collect::<Result<_>>()?;
    if out.is_empty() {
        bail!("there are no files there");
    }
    for (_, f) in &out {
        check(f)?;
    }
    Ok(out)
}

/// Where each file goes under a folder: safe, and no two the same (ignoring case).
fn layout(files: &[(usize, &SharedFile)], taken: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut used: HashSet<String> = HashSet::new();
    // Folders first: a file can't take the name of a folder another file needs.
    for (_, f) in files {
        let mut p = String::new();
        for part in safe_dir(&f.dir) {
            p = format!("{p}/{}", name_key(&part));
            used.insert(p.clone());
        }
    }
    files
        .iter()
        .map(|(_, f)| {
            let dir = safe_dir(&f.dir);
            let base: PathBuf = dir.iter().collect();
            let key = |n: &str| {
                dir.iter().map(String::as_str).chain([n]).fold(String::new(), |p, x| format!("{p}/{}", name_key(x)))
            };
            let name = safe_name(&f.name);
            let mut shown = name.clone();
            let mut n = 2;
            while used.contains(&key(&shown)) || taken(&base.join(&shown)) {
                shown = numbered(&name, n, false);
                n += 1;
            }
            used.insert(key(&shown));
            base.join(shown)
        })
        .collect()
}

/// What copying files into the library did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Imported {
    /// The files added.
    pub items: Vec<Item>,
    /// How many were not, being in the library already.
    pub already: u32,
}

/// The lengths of a file's chunks. Chunks are cut by content, so files that are the same have the
/// same ones, and two of any size that have the same ones are nearly always the same.
fn shape(f: &SharedFile) -> Vec<u64> {
    f.chunks.iter().map(|c| c.len).collect()
}

/// Empty files all look alike: those are the same only if they are called the same.
fn empty_name(f: &SharedFile) -> Option<String> {
    f.chunks.is_empty().then(|| name_key(&safe_name(&f.name)))
}

struct Own {
    file: ObjectId,
    chunks: Vec<ObjectId>,
    /// As [`empty_name`].
    empty: Option<String>,
}

/// What the library already has, to tell which of someone else's files are copies of it. Their
/// chunks are sealed under their own keys, so ids can't be compared across accounts. What can:
/// where an earlier copy came from ([`SharedFile::mark`]), which costs nothing; and, for a file
/// with the shape of one here, its content sealed again under this account's keys.
struct Known {
    marks: HashMap<ObjectId, ObjectId>,
    shapes: HashMap<Vec<u64>, Vec<Own>>,
}

impl Known {
    async fn of(s: &Session, files: &[(usize, &SharedFile)]) -> Result<Self> {
        let wanted: HashSet<Vec<u64>> = files.iter().map(|(_, f)| shape(f)).collect();
        let (idx, live) = s.live_files().await?;
        let mut shapes: HashMap<Vec<u64>, Vec<Own>> = HashMap::new();
        for (file, m) in live {
            let key: Vec<u64> = m.chunks.iter().map(|c| c.len).collect();
            if wanted.contains(&key) {
                let name = idx.entries.get(&file).and_then(|e| e.name.clone()).unwrap_or(m.name);
                let empty = m.chunks.is_empty().then(|| name_key(&name));
                shapes.entry(key).or_default().push(Own {
                    file,
                    chunks: m.chunks.iter().map(|c| c.id).collect(),
                    empty,
                });
            }
        }
        let marks = idx
            .entries
            .iter()
            .filter(|(_, e)| !e.deleted)
            .flat_map(|(id, e)| e.from.iter().map(|m| (*m, *id)))
            .collect();
        Ok(Self { marks, shapes })
    }

    /// The library's file with the same content, if there is one. Stops at the first chunk that
    /// differs, so a file that only looks the same costs one chunk.
    async fn find(&self, s: &Session, src: &impl Source, i: usize, f: &SharedFile) -> Result<Option<ObjectId>> {
        if let Some(id) = f.mark().and_then(|m| self.marks.get(&m)) {
            return Ok(Some(*id));
        }
        let empty = empty_name(f);
        let mut like: Vec<&Own> =
            self.shapes.get(&shape(f)).into_iter().flatten().filter(|o| o.empty == empty).collect();
        for (n, c) in f.chunks.iter().enumerate() {
            if like.is_empty() {
                break;
            }
            let id = seal_chunk(s.account.root(), &open_piece(s, src, i, Piece::Chunk(n), c).await?).id;
            like.retain(|o| o.chunks[n] == id);
        }
        Ok(like.first().map(|o| o.file))
    }

    /// Notes a file just added.
    fn learn(&mut self, f: &SharedFile, file: ObjectId, chunks: Vec<ObjectId>) {
        self.marks.extend(f.mark().map(|m| (m, file)));
        self.shapes.entry(shape(f)).or_default().push(Own { file, chunks, empty: empty_name(f) });
    }
}

/// Progress of several files as one figure.
struct Together<F> {
    done: AtomicU64,
    total: u64,
    report: F,
}

impl<F: Fn(u64, u64)> Together<F> {
    fn new(total: u64, report: F) -> Self {
        report(0, total);
        Self { done: AtomicU64::new(0), total, report }
    }

    /// One file's own progress callback.
    fn file(&self) -> impl Fn(u64, u64) + '_ {
        let last = AtomicU64::new(0);
        move |done, _| {
            let before = last.swap(done, Ordering::Relaxed);
            let now = self.done.fetch_add(done.saturating_sub(before), Ordering::Relaxed) + done.saturating_sub(before);
            (self.report)(now, self.total);
        }
    }
}

async fn open_piece(s: &Session, src: &impl Source, file: usize, piece: Piece, c: &SharedChunk) -> Result<Vec<u8>> {
    let sealed = src.sealed(s, file, piece).await?;
    let plain = open_chunk(&c.id, &c.key, &sealed).map_err(|e| anyhow!("{e}"))?;
    if plain.len() as u64 != c.len {
        bail!("a piece of the file is not the size it should be");
    }
    Ok(plain)
}

impl Session {
    /// Saves files (`which`, or all of them) under `out_dir`, in their folders. Never over a file
    /// already there. Returns where each went.
    pub(crate) async fn save_remote(
        &self,
        src: &impl Source,
        which: &[usize],
        out_dir: &Path,
        progress: impl Fn(u64, u64) + Sync,
    ) -> Result<Vec<PathBuf>> {
        let files = picked(src, which)?;
        let paths: Vec<PathBuf> = layout(&files, |p| out_dir.join(p).symlink_metadata().is_ok())
            .into_iter()
            .map(|p| out_dir.join(p))
            .collect();
        let all = Together::new(files.iter().map(|(_, f)| f.size).sum(), progress);
        let all = &all;
        let (files, paths_of) = (&files, &paths);
        // Streams here run over indexes, not references: a closure over references makes a future
        // the compiler can't prove may move between threads.
        stream::iter((0..files.len()).map(|n| async move {
            let ((i, f), path) = (files[n], &paths_of[n]);
            if let Some(d) = path.parent() {
                tokio::fs::create_dir_all(d).await.with_context(|| format!("create {}", d.display()))?;
            }
            let pieces =
                stream::iter((0..f.chunks.len()).map(|n| open_piece(self, src, i, Piece::Chunk(n), &f.chunks[n])))
                    .buffered(IN_FLIGHT);
            write_file(path, f.size, pieces, all.file()).await
        }))
        .buffer_unordered(FILES_AT_ONCE)
        .try_collect::<Vec<()>>()
        .await?;
        Ok(paths)
    }

    /// The other people's files that live files of this library are copies of.
    pub(crate) async fn copied(&self) -> Result<HashSet<ObjectId>> {
        let idx = self.index().await?;
        Ok(idx.entries.values().filter(|e| !e.deleted).flat_map(|e| e.from.iter().copied()).collect())
    }

    /// Copies files (`which`, or all of them) into this account's library, in `dir` (`None`: the
    /// root) with the folders they came in. They are decrypted here and sealed again under this
    /// account's own keys, so they no longer depend on whoever shared them.
    ///
    /// A file whose content the library already has, wherever it is and whatever it is called, is
    /// not added again ([`Known`]).
    pub(crate) async fn import_remote(
        &self,
        src: &impl Source,
        which: &[usize],
        dir: Option<String>,
        progress: impl Fn(u64, u64) + Sync,
    ) -> Result<Imported> {
        let files = picked(src, which)?;
        let mut known = Known::of(self, &files).await?;
        let writable = self.writable().await;
        let codes = codes_for(self.state().await.protection, writable.len())?;

        let all = Together::new(files.iter().map(|(_, f)| f.size).sum(), progress);
        let mut ids: HashMap<Vec<String>, String> = HashMap::new();
        let mut out = Imported::default();
        let mut same: Vec<(ObjectId, ObjectId)> = Vec::new();
        let mut todo = files;
        while !todo.is_empty() {
            // No two that may be the same in one round: the second is checked against the first.
            let mut shapes = HashSet::new();
            let (round, later): (Vec<_>, Vec<_>) = todo
                .into_iter()
                .partition(|(_, f)| shapes.len() < COMMIT_EVERY && shapes.insert((shape(f), empty_name(f))));
            todo = later;
            let r = self.import_round(src, &round, &dir, &mut ids, &mut known, &writable, codes, &all).await;
            // Whatever was stored is kept, even if a later file failed.
            if r.is_err() || todo.is_empty() || self.pending_count() >= COMMIT_EVERY {
                self.commit_uploads().await?;
            }
            for (mark, x) in r? {
                match x {
                    Ok(item) => out.items.push(item),
                    Err(file) => {
                        out.already += 1;
                        same.extend(mark.map(|m| (m, file)));
                    }
                }
            }
        }
        if !same.is_empty() {
            // Next time these are known without looking at them.
            self.change_index(move |idx| {
                for (mark, file) in &same {
                    if let Some(e) = idx.entries.get_mut(file) {
                        e.from.insert(*mark);
                    }
                }
            })
            .await?;
        }
        Ok(out)
    }

    /// Imports files no two of which can be the same. For each, its mark and the new file, or
    /// (`Err`) the library's own it is a copy of.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    async fn import_round<F: Fn(u64, u64) + Sync>(
        &self,
        src: &impl Source,
        round: &[(usize, &SharedFile)],
        dir: &Option<String>,
        ids: &mut HashMap<Vec<String>, String>,
        known: &mut Known,
        writable: &[ursa_core::head::NodeRef],
        codes: (ursa_core::coding::Code, ursa_core::coding::Code),
        all: &Together<F>,
    ) -> Result<Vec<(Option<ObjectId>, std::result::Result<Item, ObjectId>)>> {
        let k = &*known;
        let have: Vec<Option<ObjectId>> = stream::iter((0..round.len()).map(|n| async move {
            let (i, f) = round[n];
            k.find(self, src, i, f).await
        }))
        .buffered(FILES_AT_ONCE)
        .try_collect()
        .await?;

        // The folders of the new ones, made once each: the tree numbers a name already there.
        let mut edits = Vec::new();
        for ((_, f), _) in round.iter().zip(&have).filter(|(_, h)| h.is_none()) {
            let parts = safe_dir(&f.dir);
            for n in 1..=parts.len() {
                let key: Vec<String> = parts[..n].iter().map(|p| name_key(p)).collect();
                if ids.contains_key(&key) {
                    continue;
                }
                let parent = if n == 1 { dir.clone() } else { ids.get(&key[..n - 1]).cloned() };
                let id = new_folder_id();
                edits.push(Edit::CreateFolder { id: Some(id.clone()), parent, name: parts[n - 1].clone() });
                ids.insert(key, id);
            }
        }
        if !edits.is_empty() {
            self.edit_with(edits, false).await?;
        }

        let (ids, have) = (&*ids, &have);
        let done: Vec<(Option<Item>, Vec<ObjectId>)> = stream::iter((0..round.len()).map(|n| async move {
            let (i, f) = round[n];
            if have[n].is_some() {
                all.file()(f.size, f.size);
                return Ok::<_, anyhow::Error>((None, vec![]));
            }
            let key: Vec<String> = safe_dir(&f.dir).iter().map(|p| name_key(p)).collect();
            let into = if key.is_empty() { dir.clone() } else { ids.get(&key).cloned() };
            let (item, chunks) = self.import_one(src, i, f, into, writable, codes, all.file()).await?;
            Ok((Some(item), chunks))
        }))
        .buffered(FILES_AT_ONCE)
        .try_collect()
        .await?;

        let mut out = Vec::with_capacity(round.len());
        for ((_, f), (h, (item, chunks))) in round.iter().zip(have.iter().zip(done)) {
            out.push((
                f.mark(),
                match (item, h) {
                    (Some(item), _) => {
                        known.learn(f, item.file_id.parse().map_err(|e| anyhow!("{e}"))?, chunks);
                        Ok(item)
                    }
                    (None, Some(file)) => Err(*file),
                    (None, None) => unreachable!("either known or imported"),
                },
            ));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    async fn import_one(
        &self,
        src: &impl Source,
        i: usize,
        f: &SharedFile,
        dir: Option<String>,
        writable: &[ursa_core::head::NodeRef],
        codes: (ursa_core::coding::Code, ursa_core::coding::Code),
        progress: impl Fn(u64, u64),
    ) -> Result<(Item, Vec<ObjectId>)> {
        // A photo without its thumbnail is still the photo.
        let thumb = match &f.thumb {
            Some(t) => open_piece(self, src, i, Piece::Thumb, t).await.ok(),
            None => None,
        };
        let ids = Mutex::new(Vec::with_capacity(f.chunks.len()));
        let sealed = stream::iter((0..f.chunks.len()).map(|n| async move {
            Ok(seal_chunk(self.account.root(), &open_piece(self, src, i, Piece::Chunk(n), &f.chunks[n]).await?))
        }))
        .buffered(IN_FLIGHT)
        .inspect_ok(|c: &SealedChunk| ids.lock().expect("chunk ids").push(c.id));
        let new = NewFile {
            name: safe_name(&f.name),
            size: f.size,
            mime: f.mime.clone(),
            created_ms: f.created_ms.unwrap_or(f.modified_ms),
            modified_ms: if f.modified_ms > 0 { f.modified_ms } else { now_ms() },
            width: f.width,
            height: f.height,
            dir,
            from: f.mark(),
        };
        let item = self.store_file(new, sealed, thumb, writable, codes, progress).await?;
        Ok((item, ids.into_inner().expect("chunk ids")))
    }

    /// A file's thumbnail, decrypted and cached on this device.
    pub(crate) async fn remote_thumb(&self, src: &impl Source, file: usize) -> Result<PathBuf> {
        let f = src.files().get(file).ok_or_else(|| anyhow!("no file {file} there"))?;
        let t = f.thumb.as_ref().context("this file has no thumbnail")?;
        let path = self.thumb_cache(&t.id);
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            let jpeg = open_piece(self, src, file, Piece::Thumb, t).await?;
            tokio::fs::write(&path, &jpeg).await?;
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &str, name: &str) -> SharedFile {
        SharedFile {
            dir: dir.into(),
            name: name.into(),
            size: 0,
            mime: String::new(),
            modified_ms: 0,
            created_ms: None,
            width: None,
            height: None,
            chunks: vec![],
            thumb: None,
        }
    }

    fn laid(files: &[SharedFile]) -> Vec<String> {
        let f: Vec<(usize, &SharedFile)> = files.iter().enumerate().collect();
        layout(&f, |_| false).into_iter().map(|p| p.to_string_lossy().replace('\\', "/")).collect()
    }

    #[test]
    fn a_shared_name_cannot_leave_the_folder() {
        let got = laid(&[
            file("../../etc", "passwd"),
            file("/abs/./x", "../../evil.sh"),
            file("a\\..\\b", "C:\\Windows\\x"),
            file("", ".."),
        ]);
        for p in &got {
            assert!(!Path::new(p).is_absolute(), "{p}");
            assert!(Path::new(p).components().all(|c| matches!(c, std::path::Component::Normal(_))), "{p}");
        }
        assert_eq!(got[0], "_/_/etc/passwd");
    }

    #[test]
    fn clashing_names_are_numbered() {
        assert_eq!(
            laid(&[file("", "a.jpg"), file("", "A.JPG"), file("t", "x"), file("", "T")]),
            ["a.jpg", "A (2).JPG", "t/x", "T (2)"]
        );
        // A file already on disk is never replaced.
        let f = file("", "a.jpg");
        assert_eq!(layout(&[(0, &f)], |p| p == Path::new("a.jpg")), [PathBuf::from("a (2).jpg")]);
    }

    #[test]
    fn long_names_keep_their_extension() {
        let n = safe_name(&format!("{}.jpeg", "x".repeat(400)));
        assert_eq!(n.chars().count(), MAX_NAME);
        assert!(n.ends_with(".jpeg"));
    }

    #[test]
    fn sizes_must_add_up() {
        let mut f = file("", "a");
        f.size = 10;
        assert!(check(&f).is_err());
        let c = |len| SharedChunk { id: ursa_core::ObjectId::of(b"x"), key: [0; 32], len };
        f.chunks = vec![c(4), c(6)];
        assert!(check(&f).is_ok());
        f.chunks = vec![c(u64::MAX), c(11)];
        assert!(check(&f).is_err(), "no overflow");
    }
}
