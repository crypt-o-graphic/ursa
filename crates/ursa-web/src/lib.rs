//! The web reader's core, compiled to wasm: everything a browser does with a share link's secret.
//!
//! It is `ursa-core`'s own share code, so the reader derives and decrypts exactly as the apps do.
//! The page (`web/`) does the rest: talks to the gateway, keeps the session key in WebCrypto
//! (non-extractable) and signs each chunk request with it.
//!
//! The link secret, the access key and the content key stay inside wasm memory; JavaScript sees
//! the share id, the open signature, the manifest and decrypted chunks.

use ursa_core::ObjectId;
use ursa_core::share::{ShareKeys, ShareManifest, ShareSecret};
use wasm_bindgen::prelude::*;

/// A link's secret, from the part after `#`.
#[wasm_bindgen]
pub struct Link(ShareSecret);

#[wasm_bindgen]
impl Link {
    #[wasm_bindgen(constructor)]
    pub fn new(fragment: &str) -> Result<Link, JsError> {
        Ok(Link(ShareSecret::from_fragment(fragment).map_err(|_| JsError::new("This link is incomplete."))?))
    }

    /// The share id, hex: names the share to the gateway.
    pub fn id(&self) -> String {
        self.0.id().to_hex()
    }

    /// The keys, with the passphrase if the link has one. With one this takes a second or two
    /// (Argon2id, 64 MiB).
    pub fn keys(&self, passphrase: Option<String>) -> Result<Keys, JsError> {
        let p = passphrase.as_deref().filter(|p| !p.is_empty());
        Ok(Keys(self.0.keys(p).map_err(|e| JsError::new(&e.to_string()))?))
    }
}

/// The access and content keys.
#[wasm_bindgen]
pub struct Keys(ShareKeys);

#[wasm_bindgen]
impl Keys {
    /// Signs the gateway's challenge, binding the session's public key (32 bytes).
    pub fn sign_open(&self, challenge: &[u8], session_public: &[u8]) -> Result<Vec<u8>, JsError> {
        let pk: [u8; 32] = session_public.try_into().map_err(|_| JsError::new("a session key is 32 bytes"))?;
        Ok(self.0.sign_open(challenge, &pk).to_vec())
    }

    /// Opens the sealed share manifest the gateway returned; JSON.
    pub fn open_manifest(&self, sealed: &[u8]) -> Result<String, JsError> {
        let m =
            ShareManifest::open(&self.0, sealed).map_err(|_| JsError::new("The link's file list can't be opened."))?;
        Ok(serde_json::to_string(&m).expect("a manifest serializes"))
    }
}

/// Checks a sealed chunk against its id and decrypts it with its key (both hex, from the manifest).
#[wasm_bindgen]
pub fn open_chunk(id: &str, key: &str, sealed: &[u8]) -> Result<Vec<u8>, JsError> {
    let id: ObjectId = id.parse().map_err(|_| JsError::new("bad chunk id"))?;
    let key = hex32(key).ok_or_else(|| JsError::new("bad chunk key"))?;
    ursa_core::crypto::open_chunk(&id, &key, sealed).map_err(|_| JsError::new("A piece of the file didn't check out."))
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in s.chunks(2).enumerate() {
        let n = |c: u8| (c as char).to_digit(16);
        out[i] = (n(pair[0])? * 16 + n(pair[1])?) as u8;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use ursa_core::crypto::{AccountKey, seal_chunk};
    use ursa_core::share::{SharedChunk, SharedFile};

    use super::*;

    #[test]
    fn a_link_opens_its_manifest_and_chunks() {
        let secret = ShareSecret::generate();
        let keys = secret.keys(None).unwrap();
        let sealed = seal_chunk(&AccountKey::generate(), b"hello");
        let m = ShareManifest {
            v: 1,
            name: "hello.txt".into(),
            created_ms: 1,
            files: vec![SharedFile {
                dir: String::new(),
                name: "hello.txt".into(),
                size: 5,
                mime: "text/plain".into(),
                modified_ms: 1,
                created_ms: None,
                width: None,
                height: None,
                chunks: vec![SharedChunk { id: sealed.id, key: sealed.key, len: 5 }],
                thumb: None,
            }],
        };
        let link = Link::new(&secret.to_fragment()).unwrap();
        assert_eq!(link.id(), secret.id().to_hex());
        let json = link.keys(None).unwrap().open_manifest(&m.seal(&keys)).unwrap();
        let back: ShareManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, m);
        let c = &back.files[0].chunks[0];
        let key: String = c.key.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(open_chunk(&c.id.to_hex(), &key, &sealed.ciphertext).unwrap(), b"hello");
    }

    /// The browser build decrypts with RustCrypto's AES-GCM, the apps seal with ring's: the same
    /// cipher, the same fixed nonce and associated data.
    #[test]
    fn rustcrypto_opens_what_ring_seals() {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        let plain = vec![7u8; 100_000];
        let sealed = seal_chunk(&AccountKey::generate(), &plain);
        let opened = aes_gcm::Aes256Gcm::new((&sealed.key).into())
            .decrypt(&[0u8; 12].into(), Payload { msg: &sealed.ciphertext, aad: b"ursa chunk v1" })
            .unwrap();
        assert_eq!(opened, plain);
    }
}
