//! Nostr relay transport (mailbox semantics, store-and-forward).
//!
//! An envelope is published as a regular event of kind `KIND`, tagged `["t", drop]`,
//! base64 in `content`, signed by a throwaway key (trust comes only from the inner AEAD).
//! A NIP-40 `expiration` tag asks relays to delete it after 7 days.

use super::{Command, Ctx, Handle, Incoming};
use crate::drops::now_secs;
use crate::envelope::ENVELOPE_SIZE;
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use futures_util::{SinkExt, StreamExt};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;

const KIND: u64 = 4333;
const TAGS_PER_SUB: usize = 100;
const TTL_SECS: u64 = 7 * 24 * 3600;

pub fn spawn(url: &str, ctx: Ctx) -> Handle {
    spawn_kind(url, "nostr", ctx)
}

/// `kind`: "nostr" for the public pool, `ANCHOR_NOSTR` for a user's anchor relay.
pub fn spawn_kind(url: &str, kind: &str, ctx: Ctx) -> Handle {
    let (tx, rx) = mpsc::channel(256);
    let host = url.trim_start_matches("wss://").trim_start_matches("ws://");
    let name = format!("nostr:{host}");
    tokio::spawn(run(url.to_string(), name.clone(), rx, ctx));
    Handle {
        name,
        kind: kind.into(),
        tx,
    }
}

struct Watch {
    live: Vec<String>,
    history: Vec<String>,
}

async fn run(url: String, name: String, mut rx: mpsc::Receiver<Command>, ctx: Ctx) {
    let mut watch = Watch {
        live: vec![],
        history: vec![],
    };
    let mut backoff = 2u64;
    loop {
        ctx.report(&name, "nostr", false, "connecting");
        match tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(&url)).await {
            Ok(Ok((ws, _))) => {
                backoff = 2;
                ctx.report(&name, "nostr", true, "connected");
                match session(ws, &name, &mut rx, &mut watch, &ctx).await {
                    Ok(()) => return, // node shut down
                    Err(e) => ctx.report(&name, "nostr", false, e.to_string()),
                }
            }
            Ok(Err(e)) => ctx.report(&name, "nostr", false, e.to_string()),
            Err(_) => ctx.report(&name, "nostr", false, "connect timeout"),
        }
        // Wait before reconnecting; keep the command queue drained meanwhile.
        let sleep = tokio::time::sleep(Duration::from_secs(backoff));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                cmd = rx.recv() => match cmd {
                    None => return,
                    Some(Command::Publish { done, .. } | Command::Direct { done, .. }) => { let _ = done.send(false); }
                    Some(Command::Watch { live, history }) => watch = Watch { live, history },
                    Some(Command::Anchors(_)) => {}
                Some(Command::Blob { done, .. }) => { let _ = done.send(None); }
                }
            }
        }
        backoff = (backoff * 2).min(120);
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn session(
    ws: Ws,
    name: &str,
    rx: &mut mpsc::Receiver<Command>,
    watch: &mut Watch,
    ctx: &Ctx,
) -> Result<()> {
    let (mut sink, mut stream) = ws.split();
    let mut pending: HashMap<String, oneshot::Sender<bool>> = HashMap::new();
    let mut subs = subscribe(&mut sink, watch, &[]).await?;
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.tick().await;
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => return Ok(()),
                Some(Command::Publish { drop, envelope, done, .. }) => {
                    let (id, msg) = build_event(&drop, &envelope)?;
                    sink.send(WsMessage::Text(msg)).await?;
                    pending.insert(id, done);
                }
                Some(Command::Direct { done, .. }) => {
                    let _ = done.send(false);
                }
                Some(Command::Anchors(_)) => {}
                Some(Command::Blob { done, .. }) => { let _ = done.send(None); }
                Some(Command::Watch { live, history }) => {
                    *watch = Watch { live, history };
                    subs = subscribe(&mut sink, watch, &subs).await?;
                }
            },
            msg = stream.next() => match msg {
                None => bail!("connection closed"),
                Some(Err(e)) => bail!("{e}"),
                Some(Ok(WsMessage::Text(t))) => handle_text(&t, name, &mut pending, ctx).await,
                Some(Ok(WsMessage::Close(_))) => bail!("closed by relay"),
                Some(Ok(_)) => {}
            },
            _ = ping.tick() => {
                sink.send(WsMessage::Ping(Vec::new())).await?;
                pending.retain(|_, tx| !tx.is_closed());
            }
        }
    }
}

/// (Re)subscribes; returns the ids of the open subscriptions. Ids are random, so
/// relays see nothing that ties subscriptions to Roachat.
async fn subscribe<S>(sink: &mut S, watch: &Watch, previous: &[String]) -> Result<Vec<String>>
where
    S: SinkExt<WsMessage> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    for id in previous {
        sink.send(WsMessage::Text(json!(["CLOSE", id]).to_string())).await?;
    }
    let all: Vec<&String> = watch.live.iter().chain(watch.history.iter()).collect();
    let mut ids = Vec::new();
    for chunk in all.chunks(TAGS_PER_SUB) {
        let mut rnd = [0u8; 8];
        OsRng.fill_bytes(&mut rnd);
        let id = hex::encode(rnd);
        let filter = json!({ "kinds": [KIND], "#t": chunk, "limit": 500 });
        sink.send(WsMessage::Text(json!(["REQ", id, filter]).to_string())).await?;
        ids.push(id);
    }
    Ok(ids)
}

async fn handle_text(
    text: &str,
    name: &str,
    pending: &mut HashMap<String, oneshot::Sender<bool>>,
    ctx: &Ctx,
) {
    let Ok(Value::Array(msg)) = serde_json::from_str::<Value>(text) else {
        return;
    };
    match msg.first().and_then(Value::as_str) {
        Some("EVENT") => {
            let Some(ev) = msg.get(2) else { return };
            if ev["kind"].as_u64() != Some(KIND) {
                return;
            }
            let Some(drop) = ev["tags"].as_array().and_then(|tags| {
                tags.iter().find_map(|t| {
                    (t[0].as_str() == Some("t")).then(|| t[1].as_str().map(str::to_string))?
                })
            }) else {
                return;
            };
            let Some(Ok(envelope)) = ev["content"].as_str().map(|c| B64.decode(c)) else {
                return;
            };
            if envelope.len() == ENVELOPE_SIZE {
                let _ = ctx
                    .incoming
                    .send(Incoming {
                        transport: name.to_string(),
                        drop,
                        envelope,
                        hint: None,
                    })
                    .await;
            }
        }
        Some("OK") => {
            let id = msg.get(1).and_then(Value::as_str).unwrap_or_default();
            let accepted = msg.get(2).and_then(Value::as_bool).unwrap_or(false);
            if let Some(tx) = pending.remove(id) {
                let _ = tx.send(accepted);
            }
            if accepted {
                ctx.report(name, "nostr", true, "ok");
            } else {
                let reason = msg.get(3).and_then(Value::as_str).unwrap_or("rejected");
                ctx.report(name, "nostr", true, format!("publish rejected: {reason}"));
            }
        }
        Some("CLOSED") => {
            let reason = msg.get(2).and_then(Value::as_str).unwrap_or("");
            ctx.report(name, "nostr", true, format!("subscription closed: {reason}"));
        }
        _ => {}
    }
}

/// Builds and signs a NIP-01 event. Returns (event id hex, `["EVENT", …]` message).
fn build_event(drop: &str, envelope: &[u8]) -> Result<(String, String)> {
    let sk = k256::schnorr::SigningKey::random(&mut OsRng);
    let pubkey = hex::encode(sk.verifying_key().to_bytes());
    let created_at = now_secs();
    let tags = json!([["t", drop], ["expiration", (created_at + TTL_SECS).to_string()]]);
    let content = B64.encode(envelope);
    let serialized = json!([0, pubkey, created_at, KIND, tags, content]).to_string();
    let id = Sha256::digest(serialized.as_bytes());
    let mut aux = [0u8; 32];
    OsRng.fill_bytes(&mut aux);
    let sig = sk
        .sign_raw(&id, &aux)
        .map_err(|e| anyhow::anyhow!("sign: {e}"))?;
    let id_hex = hex::encode(id);
    let event = json!({
        "id": id_hex,
        "pubkey": pubkey,
        "created_at": created_at,
        "kind": KIND,
        "tags": tags,
        "content": content,
        "sig": hex::encode(sig.to_bytes()),
    });
    Ok((id_hex, json!(["EVENT", event]).to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_signature_verifies() {
        let (id, msg) = build_event("abcd", &[0u8; ENVELOPE_SIZE]).unwrap();
        let v: Value = serde_json::from_str(&msg).unwrap();
        let ev = &v[1];
        assert_eq!(ev["id"], id);
        let pk = hex::decode(ev["pubkey"].as_str().unwrap()).unwrap();
        let sig = hex::decode(ev["sig"].as_str().unwrap()).unwrap();
        let vk = k256::schnorr::VerifyingKey::from_bytes(&pk).unwrap();
        let sig = k256::schnorr::Signature::try_from(sig.as_slice()).unwrap();
        vk.verify_raw(&hex::decode(&id).unwrap(), &sig).unwrap();
    }

    pub(crate) const CANDIDATES: &[&str] = &[
        "wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net", "wss://nostr.mom",
        "wss://relay.nostr.band", "wss://relay.snort.social", "wss://offchain.pub",
        "wss://nostr.bitcoiner.social", "wss://relay.nostr.bg", "wss://nostr-pub.wellorder.net",
        "wss://nostr.oxtr.dev", "wss://relay.nostr.net", "wss://nostr.fmt.wiz.biz",
        "wss://nostr21.com", "wss://relay.0xchat.com", "wss://nostr.einundzwanzig.space",
        "wss://relay.nos.social", "wss://nostr.data.haus", "wss://relay.mostr.pub",
        "wss://nostr.wine", "wss://relay.current.fyi", "wss://nostr.rocks",
        "wss://relay.orangepill.dev", "wss://nostr.sethforprivacy.com", "wss://nostr.lu.ke",
        "wss://relay.f7z.io", "wss://nostr.mutinywallet.com", "wss://relay.nostrcheck.me",
        "wss://nostr.noones.com", "wss://relay.lnfi.network", "wss://nostr.vulpem.com",
        "wss://purplerelay.com", "wss://relay.nostromo.social", "wss://nostr.azzamo.net",
        "wss://relay.coinos.io", "wss://relay.siamstr.com", "wss://nostr.lopp.social",
        "wss://relay.ditto.pub", "wss://nostr.girino.org", "wss://nostr.massmux.com",
        "wss://relay.westernbtc.com", "wss://nostr.stakey.net", "wss://nostr.semisol.dev",
        "wss://relay.nostr.wirednet.jp", "wss://nostr.bongbong.com", "wss://nostr.cercatrova.me",
        "wss://relay.exit.pub", "wss://nostr.hexhex.online", "wss://relay.illuminodes.com",
        "wss://nostr.thank.eu", "wss://relay.agorist.space", "wss://nostr-01.yakihonne.com",
        "wss://relay.utxo.one", "wss://nostr.self-determined.de", "wss://relay.nostr.vet",
    ];

    /// Publish one envelope, then read it back from the same relay.
    async fn probe(url: &str) -> Result<Duration, String> {
        let t0 = std::time::Instant::now();
        let to = |d| tokio::time::timeout(Duration::from_secs(d), std::future::pending::<()>());
        let _ = to;
        let (ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| "connect timeout".to_string())?
            .map_err(|e| format!("connect: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let mut rnd = [0u8; 20];
        OsRng.fill_bytes(&mut rnd);
        let drop = hex::encode(rnd);
        let (id, msg) = build_event(&drop, &[7u8; ENVELOPE_SIZE]).map_err(|e| e.to_string())?;
        sink.send(WsMessage::Text(msg)).await.map_err(|e| e.to_string())?;
        let wait = |want: &'static str| want;
        let _ = wait;
        let mut stage = 0; // 0: waiting OK, 1: waiting EVENT
        let deadline = tokio::time::sleep(Duration::from_secs(15));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return Err(if stage == 0 { "no OK".into() } else { "not served back".into() }),
                m = stream.next() => {
                    let Some(Ok(WsMessage::Text(t))) = m else {
                        if m.is_none() { return Err("closed".into()); }
                        continue;
                    };
                    let Ok(Value::Array(v)) = serde_json::from_str::<Value>(&t) else { continue };
                    match v.first().and_then(Value::as_str) {
                        Some("OK") if v.get(1).and_then(Value::as_str) == Some(&id) => {
                            if v.get(2).and_then(Value::as_bool) != Some(true) {
                                return Err(format!("rejected: {}", v.get(3).and_then(Value::as_str).unwrap_or("")));
                            }
                            stage = 1;
                            let filter = json!({ "kinds": [KIND], "#t": [drop], "limit": 5 });
                            sink.send(WsMessage::Text(json!(["REQ", "p", filter]).to_string()))
                                .await.map_err(|e| e.to_string())?;
                        }
                        Some("EVENT") if v.get(2).map(|e| e["id"] == id.as_str()) == Some(true) => {
                            return Ok(t0.elapsed());
                        }
                        Some("CLOSED") => return Err(format!("sub closed: {}", v.get(2).and_then(Value::as_str).unwrap_or(""))),
                        _ => {}
                    }
                }
            }
        }
    }

    /// `cargo test -p roachat-core -- --ignored probe_relays --nocapture`
    #[tokio::test]
    #[ignore = "network: probes public Nostr relays"]
    async fn probe_relays_live() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let res = futures_util::future::join_all(CANDIDATES.iter().map(|u| async move { (u, probe(u).await) })).await;
        for (u, r) in &res {
            match r {
                Ok(d) => println!("OK   {u} {} ms", d.as_millis()),
                Err(e) => println!("FAIL {u} {e}"),
            }
        }
    }
}
