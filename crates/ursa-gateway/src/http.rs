//! The gateway's HTTP API.
//!
//! For devices (signed by the account):
//! - `POST /api/shares`            a [`ShareRegistration`]: serve this link
//! - `POST /api/shares/{id}/stop`  a [`ShareStop`]: stop serving it, and end its sessions
//! - `GET  /api/gateway`           this gateway's endpoint id, which grants name
//!
//! For the reader (a browser with the link):
//! - `POST /s/{id}/challenge`      a nonce to sign
//! - `POST /s/{id}/open`           the nonce signed with the access key, and the session key:
//!   spends an open, returns a session token and the sealed share manifest
//! - `GET  /s/{id}/c/{n}`          the `n`th sealed chunk, with `Authorization: DPoP <token>` and a
//!   `DPoP` proof signed by the session key; a rotated token comes back in `Ursa-Session-Token`
//!
//! For an Ursa app with the link, which opens it the same way:
//! - `POST /s/{id}/direct`         (session and proof as above) `{endpoint}`, the app's endpoint id:
//!   a [`DirectAccess`] to fetch from the nodes with, if the link's account allows it

use std::sync::Arc;

use axum::Json;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use tower_http::set_header::SetResponseHeaderLayer;
use tracing::{info, warn};
use ursa_core::share::{DirectAccess, DirectPass, ShareId, ShareRegistration, ShareStop, verify_open};

use crate::fetch::Fetcher;
use crate::sessions::{Lookup, Session, Sessions};
use crate::shares::Registry;

pub struct App {
    pub registry: Registry,
    pub sessions: Sessions,
    pub fetcher: Fetcher,
    /// The origin browsers reach this gateway at (`https://share.example`), for DPoP's `htu`.
    pub public_url: String,
}

pub type Shared = Arc<App>;

/// A session's byte budget: this many times the link's sealed size, so resumes and retries fit
/// but repeated downloads do not.
const BUDGET_FACTOR: u64 = 2;

pub fn router(app: Shared, web_dir: Option<std::path::PathBuf>) -> axum::Router {
    let api = axum::Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/gateway", get(gateway))
        .route("/api/shares", post(register))
        .route("/api/shares/{id}/stop", post(stop))
        .route("/s/{id}/challenge", post(challenge))
        .route("/s/{id}/open", post(open))
        .route("/s/{id}/c/{n}", get(chunk))
        .route("/s/{id}/direct", post(direct))
        // A registration lists every chunk's shards and every node's grant.
        .layer(DefaultBodyLimit::max(32 << 20))
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
        .with_state(app);
    let api = match web_dir {
        Some(dir) => api.fallback_service(tower_http::services::ServeDir::new(dir)),
        None => api.fallback(|| async { (StatusCode::NOT_FOUND, "no reader is installed on this gateway") }),
    };
    // Every page: nothing from elsewhere, never framed, no Referer (the fragment holds the link).
    api.layer(SetResponseHeaderLayer::overriding(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' blob: data:; \
             media-src 'self' blob:; connect-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; \
             frame-ancestors 'none'; form-action 'none'",
        ),
    ))
    .layer(SetResponseHeaderLayer::overriding(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")))
    .layer(SetResponseHeaderLayer::overriding(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")))
    .layer(SetResponseHeaderLayer::overriding(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY")))
    .layer(SetResponseHeaderLayer::overriding(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    ))
    .layer(SetResponseHeaderLayer::overriding(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    ))
}

fn fail(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[allow(clippy::result_large_err)] // the error is the response itself, built once per request
fn share_id(s: &str) -> Result<ShareId, Response> {
    s.parse().map_err(|_| fail(StatusCode::NOT_FOUND, "no such link"))
}

fn b64(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.trim()).ok()
}

async fn gateway(State(app): State<Shared>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "endpoint_id": app.fetcher.endpoint_id(), "version": env!("CARGO_PKG_VERSION") }))
}

async fn register(State(app): State<Shared>, Json(reg): Json<ShareRegistration>) -> Response {
    if let Err(e) = reg.check(&app.fetcher.endpoint_id(), now_ms()) {
        return fail(StatusCode::BAD_REQUEST, &e);
    }
    let (id, until) = (reg.body.share, reg.serves_until());
    let account = reg.body.account.id;
    if let Err(e) = app.registry.register(reg).await {
        return fail(StatusCode::CONFLICT, e);
    }
    info!(share = %id.short(), account = %account.short(), until, "link registered");
    (StatusCode::CREATED, Json(serde_json::json!({ "share": id, "serves_until_ms": until }))).into_response()
}

async fn stop(State(app): State<Shared>, Path(id): Path<String>, Json(stop): Json<ShareStop>) -> Response {
    let id = match share_id(&id) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let Some(share) = app.registry.get(&id).await else { return StatusCode::NO_CONTENT.into_response() };
    let owner = share.lock().await.registration.body.account.id;
    if stop.share != id || !stop.check(&owner, now_ms()) {
        return fail(StatusCode::FORBIDDEN, "not signed by the link's account");
    }
    app.registry.remove(&id).await;
    app.sessions.end_share(&id).await;
    app.fetcher.forget(&id).await;
    info!(share = %id.short(), "link stopped");
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Serialize)]
struct ChallengeOut {
    nonce: String,
}

async fn challenge(State(app): State<Shared>, Path(id): Path<String>) -> Response {
    let id = match share_id(&id) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let now = now_ms();
    let Some(share) = app.registry.get(&id).await else { return fail(StatusCode::NOT_FOUND, "no such link") };
    if let Some(why) = share.lock().await.open_refusal(now) {
        return fail(StatusCode::GONE, why);
    }
    let nonce = app.sessions.challenge(id, now).await;
    Json(ChallengeOut { nonce: URL_SAFE_NO_PAD.encode(nonce) }).into_response()
}

#[derive(Deserialize)]
struct OpenIn {
    nonce: String,
    /// The browser's session key (Ed25519 public, base64url).
    session_key: String,
    /// The access key's signature over the share, session key and nonce (base64url).
    sig: String,
}

#[derive(Serialize)]
struct OpenOut {
    token: String,
    /// The sealed share manifest, base64url.
    manifest: String,
    chunks: usize,
    ends_ms: i64,
}

async fn open(State(app): State<Shared>, Path(id): Path<String>, Json(req): Json<OpenIn>) -> Response {
    let id = match share_id(&id) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let now = now_ms();
    let (Some(nonce), Some(key), Some(sig)) = (
        b64(&req.nonce).and_then(|b| <[u8; 32]>::try_from(b).ok()),
        b64(&req.session_key).and_then(|b| <[u8; 32]>::try_from(b).ok()),
        b64(&req.sig).and_then(|b| <[u8; 64]>::try_from(b).ok()),
    ) else {
        return fail(StatusCode::BAD_REQUEST, "malformed open");
    };
    if ed25519_dalek::VerifyingKey::from_bytes(&key).is_err() {
        return fail(StatusCode::BAD_REQUEST, "malformed session key");
    }
    let Some(share) = app.registry.get(&id).await else { return fail(StatusCode::NOT_FOUND, "no such link") };
    let mut share = share.lock().await;
    if let Some(why) = share.open_refusal(now) {
        return fail(StatusCode::GONE, why);
    }
    if !app.sessions.take_challenge(&nonce, &id, now).await {
        return fail(StatusCode::BAD_REQUEST, "ask for a new challenge");
    }
    if !verify_open(&id, &share.registration.body.access_public, &nonce, &key, &sig) {
        share.failed(now);
        warn!(share = %id.short(), "open with the wrong key or passphrase");
        return fail(StatusCode::FORBIDDEN, "wrong link or passphrase");
    }
    if let Err(e) = app.registry.spend(&mut share).await {
        warn!("spend an open: {e:#}");
        return fail(StatusCode::SERVICE_UNAVAILABLE, "try again");
    }
    let reg = &share.registration.body;
    let sealed: u64 = reg.chunks.iter().map(|c| c.shards.sealed_len).sum();
    let ends = share.serves_until();
    let token = app.sessions.start(id, key, sealed.saturating_mul(BUDGET_FACTOR), ends, now).await;
    info!(share = %id.short(), uses_left = ?share.uses_left, "link opened");
    Json(OpenOut {
        token,
        manifest: URL_SAFE_NO_PAD.encode(&reg.sealed_manifest),
        chunks: reg.chunks.len(),
        ends_ms: ends,
    })
    .into_response()
}

#[allow(clippy::result_large_err)] // as above
/// Checks a session's token and its proof for this request; then the session.
async fn authorize(
    app: &App,
    headers: &HeaderMap,
    id: &ShareId,
    method: Method,
    path: &str,
    now: i64,
) -> Result<Arc<tokio::sync::Mutex<Session>>, Response> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let Some(token) = header("authorization").and_then(|a| a.strip_prefix("DPoP ")) else {
        return Err(fail(StatusCode::UNAUTHORIZED, "needs a DPoP session token"));
    };
    let Some(proof) = header("dpop") else { return Err(fail(StatusCode::UNAUTHORIZED, "needs a DPoP proof")) };
    let Lookup::Found(session) = app.sessions.lookup(token, now).await else {
        return Err(fail(StatusCode::UNAUTHORIZED, "no such session; open the link again"));
    };
    {
        let s = session.lock().await;
        if s.share != *id {
            return Err(fail(StatusCode::UNAUTHORIZED, "this session is for another link"));
        }
        if s.ended(now) {
            return Err(fail(StatusCode::UNAUTHORIZED, "the session has ended; open the link again"));
        }
        let url = format!("{}/s/{id}/{path}", app.public_url);
        let expect = crate::dpop::Expect { method: method.as_str(), url: &url, token, key: &s.key, now_s: now / 1000 };
        let jti = crate::dpop::verify(proof, &expect).map_err(|e| fail(StatusCode::UNAUTHORIZED, e))?;
        if !app.sessions.fresh_jti(jti, now).await {
            return Err(fail(StatusCode::UNAUTHORIZED, "a DPoP proof is good once"));
        }
    }
    Ok(session)
}

#[allow(clippy::result_large_err)] // as above
/// The link's registration, if it is still served.
async fn live(app: &App, id: &ShareId, now: i64) -> Result<ShareRegistration, Response> {
    let Some(share) = app.registry.get(id).await else {
        return Err(fail(StatusCode::GONE, "this link has been stopped"));
    };
    let reg = share.lock().await.registration.clone();
    if now >= reg.serves_until() {
        return Err(fail(StatusCode::GONE, "this link has expired"));
    }
    Ok(reg)
}

fn with_token(mut resp: Response, rotated: Option<String>) -> Response {
    if let Some(t) = rotated.and_then(|t| HeaderValue::from_str(&t).ok()) {
        resp.headers_mut().insert(HeaderName::from_static("ursa-session-token"), t);
    }
    resp
}

async fn chunk(State(app): State<Shared>, Path((id, n)): Path<(String, usize)>, headers: HeaderMap) -> Response {
    let id = match share_id(&id) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let now = now_ms();
    let session = match authorize(&app, &headers, &id, Method::GET, &format!("c/{n}"), now).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let reg = match live(&app, &id, now).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let Some(len) = reg.body.chunks.get(n).map(|c| c.shards.sealed_len) else {
        return fail(StatusCode::NOT_FOUND, "no such chunk");
    };
    let mut s = session.lock().await;
    if s.served + len > s.budget {
        return fail(StatusCode::TOO_MANY_REQUESTS, "this session has downloaded all it may");
    }
    s.last_ms = now;
    let rotated = app.sessions.rotate_if_due(&session, &mut s, now).await;
    // Counted before the fetch, so parallel requests cannot overrun the budget together.
    s.served += len;
    drop(s);

    let bytes = match app.fetcher.chunk(&reg, n).await {
        Ok(b) => b,
        Err(e) => {
            session.lock().await.served -= len;
            warn!(share = %id.short(), n, "fetch: {e:#}");
            return with_token(fail(StatusCode::BAD_GATEWAY, "the files are not reachable right now"), rotated);
        }
    };
    with_token(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response(), rotated)
}

#[derive(Deserialize)]
struct DirectIn {
    /// The app's iroh endpoint id: the only one the pass works for.
    endpoint: String,
}

/// Lets an app that opened the link fetch from the nodes itself: their grants, and a pass for its
/// endpoint. Only for links whose account allows it, since it shows the app who and where the
/// nodes are. What the app may fetch is bounded by the grants, as the gateway is.
async fn direct(
    State(app): State<Shared>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<DirectIn>,
) -> Response {
    let id = match share_id(&id) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let now = now_ms();
    let session = match authorize(&app, &headers, &id, Method::POST, "direct", now).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let reg = match live(&app, &id, now).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let Ok(peer) = req.endpoint.parse::<iroh::EndpointId>() else {
        return fail(StatusCode::BAD_REQUEST, "malformed endpoint id");
    };
    let Some(permit) = reg.direct.clone() else {
        return fail(StatusCode::FORBIDDEN, "this link is served through the gateway only");
    };
    let mut s = session.lock().await;
    s.last_ms = now;
    let rotated = app.sessions.rotate_if_due(&session, &mut s, now).await;
    let until = s.ends_ms.min(reg.serves_until());
    drop(s);
    let pass = DirectPass::issue(&app.fetcher.endpoint_secret(), id, &peer.to_string(), now, until);
    info!(share = %id.short(), "direct download allowed");
    let access = DirectAccess { permit, pass, grants: reg.body.grants, nodes: reg.body.nodes, chunks: reg.body.chunks };
    with_token(Json(access).into_response(), rotated)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use iroh::Endpoint;
    use iroh::endpoint::{RelayMode, presets};
    use iroh::protocol::Router;
    use tower::ServiceExt;
    use ursa_core::ObjectId;
    use ursa_core::account::{Account, DeviceCert};
    use ursa_core::coding::{self, Code};
    use ursa_core::crypto::{AccountKey, open_chunk, seal_chunk};
    use ursa_core::head::NodeRef;
    use ursa_core::manifest::{ShardRef, ShardSet, StoredRef};
    use ursa_core::share::*;
    use ursa_node::server::Node;
    use ursa_node::store::Store;
    use ursa_proto::{ALPN, NodeClient};

    use super::*;

    const PUBLIC: &str = "https://share.test";
    const CODE: &str = "test-claim-code-0123456789";

    async fn endpoint() -> Endpoint {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).bind().await.unwrap()
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        std::env::temp_dir().join(format!("ursa-gw-test-{name}-{}", hex::encode(r)))
    }

    struct World {
        node_addr: iroh::EndpointAddr,
        app: axum::Router,
        secret: ShareSecret,
        plaintext: Vec<u8>,
        chunk_id: ObjectId,
        chunk_key: [u8; 32],
        owner: Account,
        _node: Router,
        _device_ep: Endpoint,
    }

    /// A node holding one chunk coded 2-of-3, and a gateway with a one-open link to it.
    async fn world(uses: Option<u32>) -> World {
        world_with(uses, false).await
    }

    async fn world_with(uses: Option<u32>, direct: bool) -> World {
        // The node, and its owner storing a chunk's shards on it.
        let node_ep = endpoint().await;
        let node_id = node_ep.id().to_string();
        let node = Node::new(Store::disk(tmp("node")), node_id.clone(), CODE.into()).await.unwrap();
        node.set_endpoint(node_ep.clone());
        let node_router = Router::builder(node_ep.clone()).accept(ALPN, node).spawn();
        let owner = Account::generate();
        let device_ep = endpoint().await;
        let cert = DeviceCert::issue(&owner, &device_ep.id().to_string(), "t", "t", now_ms());
        let device = NodeClient::connect(&device_ep, node_ep.addr(), &cert).await.unwrap();
        device.claim(CODE).await.unwrap();

        let plaintext = b"a photo, as far as anyone can tell".repeat(100);
        let sealed = seal_chunk(&AccountKey::generate(), &plaintext);
        let code = Code::new(2, 3).unwrap();
        let mut shards = Vec::new();
        for (i, s) in coding::encode(code, &sealed.ciphertext).into_iter().enumerate() {
            let id = ObjectId::of(&s);
            device.put(id, &s).await.unwrap();
            shards.push(ShardRef { i: i as u16, id, node: node_id.clone() });
        }
        let stored = StoredRef {
            id: sealed.id,
            shards: ShardSet { code, sealed_len: sealed.ciphertext.len() as u64, shards: shards.clone() },
        };

        // The gateway.
        let gw_ep = endpoint().await;
        let gw_id = gw_ep.id().to_string();
        let app = Arc::new(App {
            registry: Registry::open(tmp("gw")).await.unwrap(),
            sessions: Sessions::default(),
            fetcher: Fetcher::new(gw_ep),
            public_url: PUBLIC.into(),
        });

        // The link, as a device makes it.
        let secret = ShareSecret::generate();
        let keys = secret.keys(None).unwrap();
        let manifest = ShareManifest::new(
            "photo.jpg",
            now_ms(),
            vec![SharedFile {
                dir: String::new(),
                name: "photo.jpg".into(),
                size: plaintext.len() as u64,
                mime: "image/jpeg".into(),
                modified_ms: 0,
                created_ms: None,
                width: None,
                height: None,
                chunks: vec![SharedChunk { id: sealed.id, key: sealed.key, len: plaintext.len() as u64 }],
                thumb: None,
            }],
        );
        let now = now_ms();
        // The node is the account's home node too: it answers for the share.
        device.share_live(keys.id, now + 3_600_000).await.unwrap();
        let grant = ShareGrant::issue(
            &owner,
            GrantBody {
                v: 0,
                share: keys.id,
                account: owner.public().clone(),
                node: node_id.clone(),
                audience: gw_id.clone(),
                home: vec![ursa_core::head::NodeRef { id: node_id.clone(), ticket: None, label: String::new() }],
                not_before_ms: now - 1000,
                expires_ms: now + 3_600_000,
                ids: shards.iter().map(|s| s.id).collect(),
                max_bytes: 1 << 20,
            },
        );
        let mut reg = ShareRegistration::issue(
            &owner,
            RegistrationBody {
                v: 0,
                share: keys.id,
                account: owner.public().clone(),
                access_public: keys.access_public(),
                sealed_manifest: manifest.seal(&keys),
                expires_ms: now + 3_600_000,
                uses,
                chunks: vec![stored],
                nodes: vec![NodeRef {
                    id: node_id,
                    ticket: Some(ursa_proto::ticket_of(&node_ep.addr())),
                    label: String::new(),
                }],
                grants: vec![grant],
            },
        );
        if direct {
            reg.direct = Some(DirectPermit::issue(&owner, keys.id, &gw_id, now + 3_600_000));
        }
        let app = router(app, None);
        let r = call(&app, post_json("/api/shares", &reg)).await;
        assert_eq!(r.0, StatusCode::CREATED, "{}", String::from_utf8_lossy(&r.1));
        World {
            node_addr: node_ep.addr(),
            app,
            secret,
            plaintext,
            chunk_id: sealed.id,
            chunk_key: sealed.key,
            owner,
            _node: node_router,
            _device_ep: device_ep,
        }
    }

    fn post_json(path: &str, body: &impl serde::Serialize) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    }

    async fn call(app: &axum::Router, req: Request<Body>) -> (StatusCode, Vec<u8>, HeaderMap) {
        let r = app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (r.status(), r.headers().clone());
        let body = axum::body::to_bytes(r.into_body(), 64 << 20).await.unwrap().to_vec();
        (status, body, headers)
    }

    fn json(b: &[u8]) -> serde_json::Value {
        serde_json::from_slice(b).unwrap()
    }

    /// Challenge, then open with `keys`: (status, body).
    async fn open(w: &World, keys: &ShareKeys, session: &ed25519_dalek::SigningKey) -> (StatusCode, serde_json::Value) {
        let id = keys.id;
        let (st, body, _) =
            call(&w.app, Request::post(format!("/s/{id}/challenge")).body(Body::empty()).unwrap()).await;
        if st != StatusCode::OK {
            return (st, json(&body));
        }
        let nonce = b64(json(&body)["nonce"].as_str().unwrap()).unwrap();
        let pk = session.verifying_key().to_bytes();
        let sig = keys.sign_open(&nonce, &pk);
        let req = serde_json::json!({
            "nonce": URL_SAFE_NO_PAD.encode(&nonce),
            "session_key": URL_SAFE_NO_PAD.encode(pk),
            "sig": URL_SAFE_NO_PAD.encode(sig),
        });
        let (st, body, _) = call(&w.app, post_json(&format!("/s/{id}/open"), &req)).await;
        (st, json(&body))
    }

    fn get_chunk(id: &ShareId, n: usize, token: &str, proof: &str) -> Request<Body> {
        Request::get(format!("/s/{id}/c/{n}"))
            .header("authorization", format!("DPoP {token}"))
            .header("dpop", proof)
            .body(Body::empty())
            .unwrap()
    }

    fn proof(key: &ed25519_dalek::SigningKey, id: &ShareId, n: usize, token: &str) -> String {
        let mut jti = [0u8; 16];
        getrandom::fill(&mut jti).unwrap();
        crate::dpop::tests::proof(
            key,
            "GET",
            &format!("{PUBLIC}/s/{id}/c/{n}"),
            token,
            now_ms() / 1000,
            &hex::encode(jti),
        )
    }

    #[tokio::test]
    async fn a_browser_opens_a_link_and_decrypts_the_file() {
        let w = world(Some(1)).await;
        let keys = w.secret.keys(None).unwrap();
        let session = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let (st, out) = open(&w, &keys, &session).await;
        assert_eq!(st, StatusCode::OK, "{out}");
        let token = out["token"].as_str().unwrap().to_string();

        // The manifest opens with the link alone, and names the chunk.
        let m = ShareManifest::open(&keys, &b64(out["manifest"].as_str().unwrap()).unwrap()).unwrap();
        let c = m.chunk_order()[0].clone();
        assert_eq!((c.id, c.key), (w.chunk_id, w.chunk_key));

        let p = proof(&session, &keys.id, 0, &token);
        let (st, sealed, _) = call(&w.app, get_chunk(&keys.id, 0, &token, &p)).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&sealed));
        assert_eq!(open_chunk(&c.id, &c.key, &sealed).unwrap(), w.plaintext);

        // The same proof again is a replay.
        let (st, _, _) = call(&w.app, get_chunk(&keys.id, 0, &token, &p)).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        // The token with someone else's key is useless.
        let thief = ed25519_dalek::SigningKey::from_bytes(&[6; 32]);
        let (st, _, _) = call(&w.app, get_chunk(&keys.id, 0, &token, &proof(&thief, &keys.id, 0, &token))).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        // The link was good for one open.
        let (st, _) = open(&w, &keys, &session).await;
        assert_eq!(st, StatusCode::GONE);
    }

    async fn ask_direct(
        w: &World,
        id: &ShareId,
        session: &ed25519_dalek::SigningKey,
        token: &str,
        ep: &Endpoint,
    ) -> (StatusCode, Vec<u8>) {
        let mut jti = [0u8; 16];
        getrandom::fill(&mut jti).unwrap();
        let url = format!("{PUBLIC}/s/{id}/direct");
        let p = crate::dpop::tests::proof(session, "POST", &url, token, now_ms() / 1000, &hex::encode(jti));
        let mut req = post_json(&format!("/s/{id}/direct"), &serde_json::json!({ "endpoint": ep.id().to_string() }));
        req.headers_mut().insert("authorization", format!("DPoP {token}").parse().unwrap());
        req.headers_mut().insert("dpop", p.parse().unwrap());
        let (st, body, _) = call(&w.app, req).await;
        (st, body)
    }

    #[tokio::test]
    async fn an_app_the_gateway_let_in_fetches_from_the_node_itself() {
        let w = world_with(None, true).await;
        let keys = w.secret.keys(None).unwrap();
        let session = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let (_, out) = open(&w, &keys, &session).await;
        let token = out["token"].as_str().unwrap().to_string();
        let app_ep = endpoint().await;
        let (st, body) = ask_direct(&w, &keys.id, &session, &token, &app_ep).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let access: DirectAccess = serde_json::from_slice(&body).unwrap();

        let app = NodeClient::connect_anonymous(&app_ep, w.node_addr.clone()).await.unwrap();
        // The grant alone is still the gateway's only.
        assert!(app.share_grant(&access.grants[0]).await.is_err());
        app.share_grant_direct(&access.grants[0], &access.permit, &access.pass).await.unwrap();
        let set = &access.chunks[0].shards;
        let mut got = Vec::new();
        for s in &set.shards[..2] {
            got.push((s.i as usize, app.get_shared(keys.id, s.id).await.unwrap()));
        }
        let avail: Vec<(usize, &[u8])> = got.iter().map(|(i, b)| (*i, b.as_slice())).collect();
        let sealed = coding::decode(set.code, set.sealed_len as usize, &avail).unwrap();
        assert_eq!(open_chunk(&w.chunk_id, &w.chunk_key, &sealed).unwrap(), w.plaintext);

        // Another endpoint that got hold of all of it gets nothing.
        let thief_ep = endpoint().await;
        let thief = NodeClient::connect_anonymous(&thief_ep, w.node_addr.clone()).await.unwrap();
        assert!(thief.share_grant_direct(&access.grants[0], &access.permit, &access.pass).await.is_err());
        // Nor does a pass signed by anyone but the gateway.
        let forged = DirectPass::issue(&[9; 32], keys.id, &thief_ep.id().to_string(), now_ms(), now_ms() + 60_000);
        assert!(thief.share_grant_direct(&access.grants[0], &access.permit, &forged).await.is_err());
    }

    #[tokio::test]
    async fn a_link_that_does_not_allow_it_never_names_its_nodes() {
        let w = world(None).await;
        let keys = w.secret.keys(None).unwrap();
        let session = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let (_, out) = open(&w, &keys, &session).await;
        let token = out["token"].as_str().unwrap().to_string();
        let ep = endpoint().await;
        let (st, body) = ask_direct(&w, &keys.id, &session, &token, &ep).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(!String::from_utf8_lossy(&body).contains(&w.node_addr.id.to_string()));
        // Without the session, nothing either.
        let thief = ed25519_dalek::SigningKey::from_bytes(&[6; 32]);
        let (st, _) = ask_direct(&w, &keys.id, &thief, &token, &ep).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_wrong_passphrase_gets_nothing_and_locks_the_link() {
        let w = world(None).await;
        let wrong = w.secret.keys_for_test(Some("guess"));
        let session = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        for _ in 0..5 {
            let (st, _) = open(&w, &wrong, &session).await;
            assert_eq!(st, StatusCode::FORBIDDEN);
        }
        // Locked: now even the right key waits.
        let (st, _) = open(&w, &w.secret.keys(None).unwrap(), &session).await;
        assert_eq!(st, StatusCode::GONE);
    }

    #[tokio::test]
    async fn stopping_a_link_ends_its_sessions() {
        let w = world(None).await;
        let keys = w.secret.keys(None).unwrap();
        let session = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let (_, out) = open(&w, &keys, &session).await;
        let token = out["token"].as_str().unwrap().to_string();

        // Only the account can stop it.
        let forged = ShareStop::issue(&Account::generate(), keys.id, now_ms());
        let (st, _, _) = call(&w.app, post_json(&format!("/api/shares/{}/stop", keys.id), &forged)).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let stop = ShareStop::issue(&w.owner, keys.id, now_ms());
        let (st, _, _) = call(&w.app, post_json(&format!("/api/shares/{}/stop", keys.id), &stop)).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (st, _, _) = call(&w.app, get_chunk(&keys.id, 0, &token, &proof(&session, &keys.id, 0, &token))).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        let (st, _) = open(&w, &keys, &session).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pages_carry_the_security_headers() {
        let w = world(None).await;
        let (_, _, h) = call(&w.app, Request::get("/healthz").body(Body::empty()).unwrap()).await;
        assert!(h["content-security-policy"].to_str().unwrap().contains("default-src 'self'"));
        assert_eq!(h["referrer-policy"], "no-referrer");
        assert_eq!(h["cache-control"], "no-store");
    }
}
