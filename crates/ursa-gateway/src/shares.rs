//! The links this gateway serves, kept on disk: one JSON file per share with its registration
//! and the opens it has left.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};
use ursa_core::share::{ShareId, ShareRegistration};

/// Failed opens tolerated in [`FAILURE_WINDOW_MS`] before a link locks for [`LOCK_MS`].
const MAX_FAILURES: usize = 5;
const FAILURE_WINDOW_MS: i64 = 10 * 60 * 1000;
const LOCK_MS: i64 = 10 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    registration: ShareRegistration,
    uses_left: Option<u32>,
}

pub struct Share {
    pub registration: ShareRegistration,
    pub uses_left: Option<u32>,
    failures: Vec<i64>,
    locked_until: i64,
}

impl Share {
    pub fn serves_until(&self) -> i64 {
        self.registration.serves_until()
    }

    /// Whether it may be opened now (not expired, used up or locked).
    pub fn open_refusal(&self, now_ms: i64) -> Option<&'static str> {
        if now_ms >= self.serves_until() {
            Some("this link has expired")
        } else if self.uses_left == Some(0) {
            Some("this link has been used")
        } else if now_ms < self.locked_until {
            Some("too many wrong attempts; try again later")
        } else {
            None
        }
    }

    pub fn failed(&mut self, now_ms: i64) {
        self.failures.retain(|t| now_ms - t < FAILURE_WINDOW_MS);
        self.failures.push(now_ms);
        if self.failures.len() >= MAX_FAILURES {
            self.locked_until = now_ms + LOCK_MS;
            self.failures.clear();
        }
    }
}

pub struct Registry {
    dir: PathBuf,
    shares: RwLock<HashMap<ShareId, Arc<Mutex<Share>>>>,
}

impl Registry {
    pub async fn open(dir: PathBuf) -> Result<Self> {
        tokio::fs::create_dir_all(&dir).await.with_context(|| format!("create {}", dir.display()))?;
        let mut shares = HashMap::new();
        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(e) = entries.next_entry().await? {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            match tokio::fs::read(&path).await.ok().and_then(|b| serde_json::from_slice::<Saved>(&b).ok()) {
                Some(s) => {
                    shares.insert(
                        s.registration.body.share,
                        Arc::new(Mutex::new(Share {
                            registration: s.registration,
                            uses_left: s.uses_left,
                            failures: Vec::new(),
                            locked_until: 0,
                        })),
                    );
                }
                None => tracing::warn!("unreadable share file {}", path.display()),
            }
        }
        tracing::info!(shares = shares.len(), "shares loaded");
        Ok(Self { dir, shares: RwLock::new(shares) })
    }

    pub async fn get(&self, id: &ShareId) -> Option<Arc<Mutex<Share>>> {
        self.shares.read().await.get(id).cloned()
    }

    /// Adds a checked registration, or replaces one from the same account (a link whose grants
    /// were renewed). Another account's link under the same id is refused.
    pub async fn register(&self, registration: ShareRegistration) -> Result<(), &'static str> {
        let id = registration.body.share;
        let mut shares = self.shares.write().await;
        let uses_left = match shares.get(&id) {
            Some(existing) => {
                let existing = existing.lock().await;
                if existing.registration.body.account.id != registration.body.account.id {
                    return Err("that share id is taken");
                }
                // A renewal keeps the opens already spent.
                match (existing.uses_left, registration.body.uses) {
                    (Some(left), Some(max)) => Some(left.min(max)),
                    (left, max) => left.or(max),
                }
            }
            None => registration.body.uses,
        };
        let share = Share { registration, uses_left, failures: Vec::new(), locked_until: 0 };
        self.save(&share).await.map_err(|e| {
            tracing::error!("save share: {e:#}");
            "could not save the share"
        })?;
        shares.insert(id, Arc::new(Mutex::new(share)));
        Ok(())
    }

    /// Spends one open, on disk before it counts.
    pub async fn spend(&self, share: &mut Share) -> Result<()> {
        if let Some(n) = share.uses_left {
            share.uses_left = Some(n.saturating_sub(1));
            if let Err(e) = self.save(share).await {
                share.uses_left = Some(n);
                return Err(e);
            }
        }
        Ok(())
    }

    pub async fn remove(&self, id: &ShareId) {
        self.shares.write().await.remove(id);
        let _ = tokio::fs::remove_file(self.path(id)).await;
    }

    /// Forgets links past their end.
    pub async fn prune(&self, now_ms: i64) {
        let mut gone = Vec::new();
        for (id, s) in self.shares.read().await.iter() {
            if s.lock().await.serves_until() <= now_ms {
                gone.push(*id);
            }
        }
        for id in gone {
            tracing::debug!(share = %id.short(), "expired");
            self.remove(&id).await;
        }
    }

    async fn save(&self, share: &Share) -> Result<()> {
        let saved = Saved { registration: share.registration.clone(), uses_left: share.uses_left };
        let path = self.path(&share.registration.body.share);
        let tmp = path.with_extension("json.tmp");
        tokio::fs::write(&tmp, serde_json::to_vec(&saved)?).await?;
        tokio::fs::rename(&tmp, &path).await?;
        Ok(())
    }

    fn path(&self, id: &ShareId) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }
}
