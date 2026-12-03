//! DPoP proofs (RFC 9449): each chunk request is signed by the session key the browser made when
//! it opened the link, so a session token is useless anywhere else.
//!
//! A proof is a compact JWS. Header `{"typ":"dpop+jwt","alg":"EdDSA","jwk":{"kty":"OKP",
//! "crv":"Ed25519","x":…}}`, claims `{"jti","htm","htu","iat","ath"}`, signed with Ed25519.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

/// How far a proof's `iat` may be from now, either way.
pub const MAX_AGE_S: i64 = 60;

#[derive(Deserialize)]
struct Header {
    typ: String,
    alg: String,
    jwk: Jwk,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    crv: String,
    x: String,
}

#[derive(Deserialize)]
struct Claims {
    jti: String,
    htm: String,
    htu: String,
    iat: i64,
    ath: String,
}

/// What a request must match.
pub struct Expect<'a> {
    pub method: &'a str,
    /// The request's URL as the browser saw it, without query or fragment.
    pub url: &'a str,
    pub token: &'a str,
    pub key: &'a [u8; 32],
    pub now_s: i64,
}

/// Checks a proof; returns its `jti` for the replay cache.
pub fn verify(proof: &str, e: &Expect) -> Result<String, &'static str> {
    let mut parts = proof.trim().split('.');
    let (Some(h), Some(p), Some(s), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("a DPoP proof has three parts");
    };
    let header: Header = decode_json(h).ok_or("unreadable DPoP header")?;
    if header.typ != "dpop+jwt" || header.alg != "EdDSA" || header.jwk.kty != "OKP" || header.jwk.crv != "Ed25519" {
        return Err("a DPoP proof must be an Ed25519 dpop+jwt");
    }
    if URL_SAFE_NO_PAD.decode(&header.jwk.x).ok().as_deref() != Some(e.key.as_slice()) {
        return Err("the DPoP key is not this session's");
    }
    let sig: [u8; 64] =
        URL_SAFE_NO_PAD.decode(s).ok().and_then(|b| b.try_into().ok()).ok_or("unreadable DPoP signature")?;
    let pk = ed25519_dalek::VerifyingKey::from_bytes(e.key).map_err(|_| "bad session key")?;
    let signed = &proof.trim()[..h.len() + 1 + p.len()];
    pk.verify_strict(signed.as_bytes(), &ed25519_dalek::Signature::from_bytes(&sig))
        .map_err(|_| "the DPoP signature does not verify")?;

    let c: Claims = decode_json(p).ok_or("unreadable DPoP claims")?;
    if !c.htm.eq_ignore_ascii_case(e.method) {
        return Err("the DPoP proof is for another method");
    }
    let htu = c.htu.split(['?', '#']).next().unwrap_or_default();
    if htu != e.url {
        return Err("the DPoP proof is for another URL");
    }
    if (c.iat - e.now_s).abs() > MAX_AGE_S {
        return Err("the DPoP proof is too old, or from the future");
    }
    if c.jti.len() < 16 || c.jti.len() > 128 {
        return Err("a DPoP jti must be 16 to 128 characters");
    }
    if c.ath != token_hash(e.token) {
        return Err("the DPoP proof is for another token");
    }
    Ok(c.jti)
}

/// `ath`: base64url SHA-256 of the access token.
pub fn token_hash(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()))
}

fn decode_json<T: for<'de> Deserialize<'de>>(part: &str) -> Option<T> {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).ok()?).ok()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ed25519_dalek::Signer;

    /// A proof as the reader makes one.
    pub fn proof(key: &ed25519_dalek::SigningKey, method: &str, url: &str, token: &str, iat: i64, jti: &str) -> String {
        let x = URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes());
        let h = serde_json::json!({"typ":"dpop+jwt","alg":"EdDSA","jwk":{"kty":"OKP","crv":"Ed25519","x":x}});
        let c = serde_json::json!({"jti":jti,"htm":method,"htu":url,"iat":iat,"ath":token_hash(token)});
        let signing = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&h).unwrap()),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&c).unwrap())
        );
        let sig = URL_SAFE_NO_PAD.encode(key.sign(signing.as_bytes()).to_bytes());
        format!("{signing}.{sig}")
    }

    const URL: &str = "https://share.example/s/abc/c/0";
    const JTI: &str = "0123456789abcdef";

    fn expect<'a>(key: &'a [u8; 32], token: &'a str) -> Expect<'a> {
        Expect { method: "GET", url: URL, token, key, now_s: 1_000_000 }
    }

    #[test]
    fn a_good_proof_passes() {
        let k = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let pk = k.verifying_key().to_bytes();
        let p = proof(&k, "GET", &format!("{URL}?x=1"), "tok", 1_000_010, JTI);
        assert_eq!(verify(&p, &expect(&pk, "tok")).as_deref(), Ok(JTI));
    }

    #[test]
    fn proofs_are_refused() {
        let k = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let pk = k.verifying_key().to_bytes();
        let e = expect(&pk, "tok");
        assert!(verify(&proof(&k, "POST", URL, "tok", 1_000_000, JTI), &e).is_err(), "method");
        assert!(verify(&proof(&k, "GET", "https://share.example/s/abc/c/1", "tok", 1_000_000, JTI), &e).is_err());
        assert!(verify(&proof(&k, "GET", URL, "other", 1_000_000, JTI), &e).is_err(), "token");
        assert!(verify(&proof(&k, "GET", URL, "tok", 1_000_000 - 61, JTI), &e).is_err(), "stale");
        assert!(verify(&proof(&k, "GET", URL, "tok", 1_000_000, "short"), &e).is_err(), "jti");
        // Another key: a stolen token with the thief's own key.
        let thief = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        assert!(verify(&proof(&thief, "GET", URL, "tok", 1_000_000, JTI), &e).is_err());
        // Tampered claims.
        let p = proof(&k, "GET", URL, "tok", 1_000_000, JTI);
        let mut parts: Vec<&str> = p.split('.').collect();
        let forged = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(
                &serde_json::json!({"jti":JTI,"htm":"GET","htu":URL,"iat":1_000_000,"ath":token_hash("x")}),
            )
            .unwrap(),
        );
        parts[1] = &forged;
        assert!(verify(&parts.join("."), &expect(&pk, "x")).is_err(), "signature");
    }
}
