//! Fetching a link's sealed chunks from the nodes holding their shards, under the link's grants.
//! The gateway rebuilds and checks each chunk; it never has a key to open one.

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use iroh::Endpoint;
use tokio::sync::Mutex;
use ursa_core::ObjectId;
use ursa_core::coding;
use ursa_core::manifest::{ShardRef, StoredRef};
use ursa_core::share::{ShareId, ShareRegistration};
use ursa_proto::NodeClient;

/// Connections kept open at once. Each holds one link's grant for one node.
const MAX_CONNECTIONS: usize = 512;

pub struct Fetcher {
    endpoint: Endpoint,
    /// One connection per (node, link), with that link's grant presented on it.
    conns: Mutex<HashMap<(String, ShareId), NodeClient>>,
}

impl Fetcher {
    pub fn new(endpoint: Endpoint) -> Self {
        Self { endpoint, conns: Mutex::new(HashMap::new()) }
    }

    pub fn endpoint_id(&self) -> String {
        self.endpoint.id().to_string()
    }

    /// The endpoint's key: grants name its public half, and it signs the passes for direct download.
    pub fn endpoint_secret(&self) -> [u8; 32] {
        self.endpoint.secret_key().to_bytes()
    }

    /// The `n`th sealed chunk of a link: `k` shards, data shards first, asking another node when
    /// one fails; then rebuilt and checked against its id.
    pub async fn chunk(&self, reg: &ShareRegistration, n: usize) -> Result<Vec<u8>> {
        let chunk = reg.body.chunks.get(n).ok_or_else(|| anyhow!("no chunk {n}"))?;
        let set = &chunk.shards;
        let k = set.code.k as usize;
        let mut queue: Vec<&ShardRef> = set.shards.iter().collect();
        queue.sort_by_key(|s| std::cmp::Reverse(s.i)); // pop() takes data shards first
        let mut inflight = FuturesUnordered::new();
        let start = |s: &ShardRef| {
            let (i, node, id) = (s.i as usize, s.node.clone(), s.id);
            async move { (i, node.clone(), self.shard(reg, &node, id).await) }
        };
        while inflight.len() < k {
            match queue.pop() {
                Some(s) => inflight.push(start(s)),
                None => break,
            }
        }
        let mut got: Vec<(usize, Vec<u8>)> = Vec::with_capacity(k);
        let mut errors = Vec::new();
        while let Some((i, node, r)) = inflight.next().await {
            match r {
                Ok(bytes) => {
                    got.push((i, bytes));
                    if got.len() == k {
                        break;
                    }
                }
                Err(e) => {
                    self.conns.lock().await.remove(&(node.clone(), reg.body.share));
                    errors.push(format!("{}: {e:#}", &node[..node.len().min(10)]));
                    if let Some(s) = queue.pop() {
                        inflight.push(start(s));
                    }
                }
            }
        }
        if got.len() < k {
            bail!("only {} of the {k} shards needed answered ({})", got.len(), errors.join("; "));
        }
        rebuild(chunk, &got)
    }

    async fn shard(&self, reg: &ShareRegistration, node: &str, id: ObjectId) -> Result<Vec<u8>> {
        let share = reg.body.share;
        let client = self.connect(reg, node).await?;
        client.get_shared(share, id).await
    }

    async fn connect(&self, reg: &ShareRegistration, node: &str) -> Result<NodeClient> {
        let key = (node.to_string(), reg.body.share);
        if let Some(c) = self.conns.lock().await.get(&key).filter(|c| !c.is_closed()) {
            return Ok(c.clone());
        }
        let grant = reg
            .body
            .grants
            .iter()
            .find(|g| g.body.node.eq_ignore_ascii_case(node))
            .ok_or_else(|| anyhow!("no grant for node {node}"))?;
        let addr =
            match reg.body.nodes.iter().find(|n| n.id.eq_ignore_ascii_case(node)).and_then(|n| n.ticket.as_deref()) {
                Some(ticket) => ursa_proto::parse_addr(ticket)?,
                None => ursa_proto::parse_addr(node)?,
            };
        let client = NodeClient::connect_anonymous(&self.endpoint, addr).await?;
        client.share_grant(grant).await?;
        let mut conns = self.conns.lock().await;
        if conns.len() >= MAX_CONNECTIONS {
            conns.retain(|_, c| !c.is_closed());
            if conns.len() >= MAX_CONNECTIONS {
                conns.clear();
            }
        }
        conns.insert(key, client.clone());
        Ok(client)
    }

    /// Closes a stopped link's connections.
    pub async fn forget(&self, share: &ShareId) {
        self.conns.lock().await.retain(|(_, s), _| s != share);
    }
}

fn rebuild(chunk: &StoredRef, got: &[(usize, Vec<u8>)]) -> Result<Vec<u8>> {
    let avail: Vec<(usize, &[u8])> = got.iter().map(|(i, b)| (*i, b.as_slice())).collect();
    let bytes =
        coding::decode(chunk.shards.code, chunk.shards.sealed_len as usize, &avail).map_err(|e| anyhow!("{e}"))?;
    if !chunk.id.matches(&bytes) {
        bail!("rebuilt chunk does not match {}", chunk.id);
    }
    Ok(bytes)
}
