//! Open challenges, browser sessions and the DPoP replay cache. In memory: a restart ends every
//! session (the reader opens again, which spends a use).

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use tokio::sync::Mutex;
use ursa_core::share::ShareId;

/// A challenge must be answered within this.
pub const CHALLENGE_MS: i64 = 60 * 1000;
/// A session with no request for this long ends.
pub const IDLE_MS: i64 = 30 * 60 * 1000;
/// A session's token is replaced this often; the old one works for [`ROTATION_GRACE_MS`] more,
/// for requests already in flight.
pub const ROTATE_MS: i64 = 15 * 60 * 1000;
pub const ROTATION_GRACE_MS: i64 = 60 * 1000;
/// No session outlives this, whatever the link's expiry.
pub const MAX_SESSION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Most challenges outstanding at once, all links together (a flood just evicts old ones).
const MAX_CHALLENGES: usize = 100_000;

pub struct Session {
    pub share: ShareId,
    /// The browser's session key: every request is signed with it.
    pub key: [u8; 32],
    pub ends_ms: i64,
    pub last_ms: i64,
    pub budget: u64,
    pub served: u64,
    /// The current token's hash and when it was issued.
    current: [u8; 32],
    issued_ms: i64,
}

// Lock order: a session, then `tokens`. Code holding `tokens` never waits on a session.
struct TokenEntry {
    share: ShareId,
    session: Arc<Mutex<Session>>,
    /// Set once the token has been replaced: it works until then.
    retired_until: Option<i64>,
}

#[derive(Default)]
pub struct Sessions {
    challenges: Mutex<HashMap<[u8; 32], (ShareId, i64)>>,
    tokens: Mutex<HashMap<[u8; 32], TokenEntry>>,
    jtis: Mutex<HashMap<String, i64>>,
}

pub enum Lookup {
    Found(Arc<Mutex<Session>>),
    Unknown,
}

impl Sessions {
    pub async fn challenge(&self, share: ShareId, now_ms: i64) -> [u8; 32] {
        let nonce = random();
        let mut c = self.challenges.lock().await;
        if c.len() >= MAX_CHALLENGES {
            c.retain(|_, (_, until)| *until > now_ms);
        }
        if c.len() >= MAX_CHALLENGES {
            c.clear();
        }
        c.insert(nonce, (share, now_ms + CHALLENGE_MS));
        nonce
    }

    /// Takes a challenge: it is good once, for its share, while fresh.
    pub async fn take_challenge(&self, nonce: &[u8; 32], share: &ShareId, now_ms: i64) -> bool {
        matches!(self.challenges.lock().await.remove(nonce), Some((s, until)) if s == *share && until > now_ms)
    }

    /// Starts a session; returns its first token.
    pub async fn start(&self, share: ShareId, key: [u8; 32], budget: u64, ends_ms: i64, now_ms: i64) -> String {
        let (token, hash) = new_token();
        let session = Session {
            share,
            key,
            ends_ms: ends_ms.min(now_ms + MAX_SESSION_MS),
            last_ms: now_ms,
            budget,
            served: 0,
            current: hash,
            issued_ms: now_ms,
        };
        self.tokens
            .lock()
            .await
            .insert(hash, TokenEntry { share, session: Arc::new(Mutex::new(session)), retired_until: None });
        token
    }

    pub async fn lookup(&self, token: &str, now_ms: i64) -> Lookup {
        let mut tokens = self.tokens.lock().await;
        let hash = token_key(token);
        match tokens.get(&hash) {
            Some(e) if e.retired_until.is_none_or(|t| t > now_ms) => Lookup::Found(e.session.clone()),
            Some(_) => {
                tokens.remove(&hash);
                Lookup::Unknown
            }
            None => Lookup::Unknown,
        }
    }

    /// A new token if the current one is due for replacement; the old one is retired.
    pub async fn rotate_if_due(&self, session: &Arc<Mutex<Session>>, s: &mut Session, now_ms: i64) -> Option<String> {
        if now_ms - s.issued_ms < ROTATE_MS {
            return None;
        }
        let (token, hash) = new_token();
        let mut tokens = self.tokens.lock().await;
        if let Some(old) = tokens.get_mut(&s.current) {
            old.retired_until = Some(now_ms + ROTATION_GRACE_MS);
        }
        tokens.insert(hash, TokenEntry { share: s.share, session: session.clone(), retired_until: None });
        s.current = hash;
        s.issued_ms = now_ms;
        Some(token)
    }

    /// Records a proof's `jti`; `false` if it was seen before (a replay).
    pub async fn fresh_jti(&self, jti: String, now_ms: i64) -> bool {
        let mut j = self.jtis.lock().await;
        if j.contains_key(&jti) {
            return false;
        }
        // Remembered past any `iat` the proof check would still accept.
        j.insert(jti, now_ms + 2 * crate::dpop::MAX_AGE_S * 1000);
        true
    }

    /// Ends every session of a link.
    pub async fn end_share(&self, share: &ShareId) {
        self.tokens.lock().await.retain(|_, e| e.share != *share);
    }

    /// Drops what has expired.
    pub async fn prune(&self, now_ms: i64) {
        self.challenges.lock().await.retain(|_, (_, until)| *until > now_ms);
        self.jtis.lock().await.retain(|_, until| *until > now_ms);
        // A session in use right now is not idle; it is looked at next time.
        self.tokens.lock().await.retain(|_, e| {
            let retired = e.retired_until.is_some_and(|t| t <= now_ms);
            let ended = e.session.try_lock().is_ok_and(|s| s.ended(now_ms));
            !(retired || ended)
        });
    }
}

impl Session {
    pub fn ended(&self, now_ms: i64) -> bool {
        now_ms >= self.ends_ms || now_ms - self.last_ms >= IDLE_MS
    }
}

fn random() -> [u8; 32] {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("OS randomness");
    b
}

fn new_token() -> (String, [u8; 32]) {
    let token = URL_SAFE_NO_PAD.encode(random());
    let key = token_key(&token);
    (token, key)
}

/// Tokens are kept by hash, so a dump of memory gives no usable token.
fn token_key(token: &str) -> [u8; 32] {
    *blake3::hash(token.as_bytes()).as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    #[tokio::test]
    async fn challenges_are_single_use_and_per_share() {
        let s = Sessions::default();
        let (a, b) = (ShareId([1; 32]), ShareId([2; 32]));
        let n = s.challenge(a, NOW).await;
        assert!(!s.take_challenge(&n, &b, NOW).await, "another share");
        let n = s.challenge(a, NOW).await;
        assert!(s.take_challenge(&n, &a, NOW).await);
        assert!(!s.take_challenge(&n, &a, NOW).await, "used twice");
        let n = s.challenge(a, NOW).await;
        assert!(!s.take_challenge(&n, &a, NOW + CHALLENGE_MS).await, "stale");
    }

    #[tokio::test]
    async fn tokens_rotate_and_retire() {
        let s = Sessions::default();
        let t1 = s.start(ShareId([1; 32]), [0; 32], 100, NOW + MAX_SESSION_MS * 2, NOW).await;
        let Lookup::Found(session) = s.lookup(&t1, NOW).await else { panic!("no session") };
        assert_eq!(session.lock().await.ends_ms, NOW + MAX_SESSION_MS, "capped");

        let mut g = session.lock().await;
        assert!(s.rotate_if_due(&session, &mut g, NOW + 1000).await.is_none());
        let t2 = s.rotate_if_due(&session, &mut g, NOW + ROTATE_MS).await.expect("rotated");
        drop(g);
        let later = NOW + ROTATE_MS + ROTATION_GRACE_MS - 1;
        assert!(matches!(s.lookup(&t1, later).await, Lookup::Found(_)), "grace for requests in flight");
        assert!(matches!(s.lookup(&t1, later + 1).await, Lookup::Unknown), "then gone");
        assert!(matches!(s.lookup(&t2, later + 1).await, Lookup::Found(_)));
    }

    #[tokio::test]
    async fn sessions_end_idle_and_with_their_share() {
        let s = Sessions::default();
        let share = ShareId([1; 32]);
        let t = s.start(share, [0; 32], 100, NOW + 3_600_000, NOW).await;
        let Lookup::Found(session) = s.lookup(&t, NOW).await else { panic!() };
        assert!(!session.lock().await.ended(NOW + IDLE_MS - 1));
        assert!(session.lock().await.ended(NOW + IDLE_MS));
        s.end_share(&share).await;
        assert!(matches!(s.lookup(&t, NOW).await, Lookup::Unknown));
    }

    #[tokio::test]
    async fn a_jti_is_good_once() {
        let s = Sessions::default();
        assert!(s.fresh_jti("abc".into(), NOW).await);
        assert!(!s.fresh_jti("abc".into(), NOW).await);
    }
}
