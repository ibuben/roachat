//! Pluggable transports (SPEC.md §10). Each transport instance is an actor:
//! it receives `Command`s, delivers `Incoming` envelopes and reports `TransportStatus`.

pub mod blob;
pub mod mailbox;
pub mod mqtt;
pub mod nostr;
pub mod obfs;
pub mod obfs_tcp;
pub mod p2p;
pub mod select;
pub mod server;

use crate::identity::UserId;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

pub struct Incoming {
    pub transport: String,
    pub drop: String,
    pub envelope: Vec<u8>,
    /// Authenticated sender and the drop's epoch, when the transport knows them (P2P).
    /// Lets the node accept drops outside its watched window (e.g. mailbox after a week offline).
    pub hint: Option<(UserId, u64)>,
}

pub enum Command {
    Publish {
        drop: String,
        /// Epoch the drop was derived for.
        epoch: u64,
        envelope: Vec<u8>,
        /// Recipient. Direct transports (P2P) need it; drop-based ones ignore it.
        to: Option<UserId>,
        done: oneshot::Sender<bool>,
    },
    /// Replace the set of watched drops. `live` must be delivered in real time;
    /// `history` only matters to transports that store messages.
    Watch { live: Vec<String>, history: Vec<String> },
    /// Send straight to a connected peer (P2P only; others answer false at once).
    /// The connection itself is end-to-end encrypted and authenticated (Noise, root key).
    Direct {
        to: UserId,
        msg: Direct,
        done: oneshot::Sender<bool>,
    },
    /// P2P only: the anchor nodes to keep connected (`crate::anchors`), replacing the
    /// previous set. Each with the addresses to dial it at.
    Anchors(Vec<(UserId, Vec<libp2p::Multiaddr>)>),
    /// P2P only: a request to an anchor node's file store (`blob`), dialing it at
    /// `addrs` if needed. `None`: no answer (unreachable, timeout).
    Blob {
        to: UserId,
        addrs: Vec<libp2p::Multiaddr>,
        req: blob::BlobReq,
        done: oneshot::Sender<Option<blob::BlobResp>>,
    },
}

/// Data that only travels peer to peer: too big for an envelope, or not worth storing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Direct {
    /// "Send me your profile."
    ProfileGet,
    Profile {
        name: String,
        info: String,
        #[serde(with = "serde_bytes")]
        avatar: Vec<u8>,
    },
    /// One piece of a file. Pieces arrive in order; the last one completes the file.
    FileChunk {
        #[serde(with = "serde_bytes")]
        msg_id: Vec<u8>,
        ts: u64,
        name: String,
        size: u64,
        index: u32,
        total: u32,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        /// Group id when the file was sent to a group chat, else empty.
        #[serde(default, with = "serde_bytes")]
        group: Vec<u8>,
    },
    /// "Send me this group's picture" (asked of the group's admin).
    GroupAvatarGet {
        #[serde(with = "serde_bytes")]
        group: Vec<u8>,
    },
    /// The group's picture as its admin has it (empty: none).
    GroupAvatar {
        #[serde(with = "serde_bytes")]
        group: Vec<u8>,
        #[serde(with = "serde_bytes")]
        avatar: Vec<u8>,
    },
    /// The sender's own anchor servers (`crate::anchors` lines), for us to use too.
    /// Replaces what they sent before; capped on both sides.
    Anchors { list: Vec<String> },
}

/// A direct message received from an authenticated peer.
pub struct DirectIn {
    pub from: UserId,
    pub msg: Direct,
}

#[derive(Clone, Debug, Serialize)]
pub struct TransportStatus {
    pub name: String,
    pub kind: String,
    pub up: bool,
    pub detail: String,
    pub last_ok: Option<u64>,
}

#[derive(Clone)]
pub struct Ctx {
    pub incoming: mpsc::Sender<Incoming>,
    pub status: mpsc::Sender<TransportStatus>,
    pub direct: mpsc::Sender<DirectIn>,
    /// How we are connected to a peer over P2P changed.
    pub peer_link: mpsc::Sender<(UserId, Link)>,
}

/// How a peer is reachable over P2P right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// Not connected.
    None,
    /// Only through a relay: messages and small files pass, big files may not
    /// (relays cap each circuit at about 128 KB and 2 minutes).
    Relay,
    /// A direct connection: files of any size go through.
    Direct,
}

impl Ctx {
    pub(crate) fn report(&self, name: &str, kind: &str, up: bool, detail: impl Into<String>) {
        let _ = self.status.try_send(TransportStatus {
            name: name.to_string(),
            kind: kind.to_string(),
            up,
            detail: detail.into(),
            last_ok: up.then(crate::drops::now_secs),
        });
    }
}

#[derive(Clone)]
pub struct Handle {
    pub name: String,
    pub kind: String,
    pub tx: mpsc::Sender<Command>,
}

/// Built-in fallback lists. In stage 2 they are refreshed from the beacon (SPEC.md §11).
/// Public Nostr relays that accept our events (kind 4333, throwaway keys) and serve
/// them back. Checked 2026-12-05 with `nostr::tests::probe_relays_live`; rerun it
/// before changing the list. Different operators on purpose: blocking a few by SNI/IP
/// must not cut delivery.
pub const NOSTR_RELAYS: &[&str] = &[
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://nostr.mom",
    "wss://relay.snort.social",
    "wss://offchain.pub",
    "wss://nostr.bitcoiner.social",
    "wss://relay.nostr.net",
    "wss://nostr.data.haus",
    "wss://relay.nostrcheck.me",
    "wss://purplerelay.com",
    "wss://nostr.azzamo.net",
    "wss://relay.ditto.pub",
    "wss://nostr.stakey.net",
    "wss://relay.illuminodes.com",
    "wss://nostr-01.yakihonne.com",
];

/// Public brokers, MQTT over TLS only (certificates from public CAs), no login.
/// Checked 2026-12-05 with `mqtt::tests::probe_brokers_live`.
/// test.mosquitto.org: 8886 is its Let's Encrypt port (8883 uses its own CA).
/// NOTE: broker-cn.emqx.io was dropped 2026-12-05 — Kaspersky's web filter matches
/// that hostname against its malicious-host DB (by SNI/DNS) and kills the TLS
/// handshake, flagging the whole process as malware. It resolved to the same IPs as
/// broker.emqx.io anyway, so it added no redundancy. Keep this list clear of names
/// that AV reputation DBs have seen on C2.
pub const MQTT_BROKERS: &[(&str, u16)] = &[
    ("broker.hivemq.com", 8883),
    ("broker.emqx.io", 8883),
    ("test.mosquitto.org", 8886),
    ("iot.coreflux.cloud", 8883),
    ("mqtt.devbit.be", 8883),
];

/// Which transport kinds are enabled: env `ROACHAT_TRANSPORTS=p2p,nostr,mqtt` (default: all).
fn enabled(kind: &str) -> bool {
    match std::env::var("ROACHAT_TRANSPORTS") {
        Ok(v) if !v.trim().is_empty() => v.split(',').any(|k| k.trim().eq_ignore_ascii_case(kind)),
        _ => true,
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

pub fn default_transports(ctx: &Ctx, p2p: p2p::P2pConfig) -> Vec<Handle> {
    let mut v = Vec::new();
    if enabled("p2p") {
        let cfg = p2p::P2pConfig {
            mdns: p2p.mdns && !env_flag("ROACHAT_NO_MDNS"),
            mainline: p2p.mainline && !env_flag("ROACHAT_NO_MAINLINE"),
            ..p2p
        };
        v.push(p2p::spawn(cfg, ctx.clone()));
    }
    if enabled("nostr") {
        for url in NOSTR_RELAYS {
            v.push(nostr::spawn(url, ctx.clone()));
        }
    }
    if enabled("mqtt") {
        for (host, port) in mqtt_brokers() {
            v.push(mqtt::spawn(&host, port, ctx.clone()));
        }
    }
    v
}

/// Kinds of the anchor transports: every instance gets every envelope (not ranked
/// per drop like the public pools, see `select::fanout`).
pub const ANCHOR_NOSTR: &str = "nostr-anchor";
pub const ANCHOR_MQTT: &str = "mqtt-anchor";

/// A transport for an anchor Nostr relay or MQTT broker (P2P anchors go to the P2P
/// transport instead, with `Command::Anchors`).
pub fn spawn_anchor(a: &crate::anchors::Anchor, ctx: &Ctx) -> Option<Handle> {
    use crate::anchors::AnchorKind;
    match a.kind {
        AnchorKind::Nostr => Some(nostr::spawn_kind(&a.url(), ANCHOR_NOSTR, ctx.clone())),
        AnchorKind::Mqtt => Some(mqtt::spawn_kind(&a.host, a.port, ANCHOR_MQTT, ctx.clone())),
        AnchorKind::P2p => None,
    }
}

/// Broker list, overridable for testing: env `ROACHAT_MQTT_BROKERS=host:port,host:port`
/// (e.g. to point at a single broker when bisecting which one an AV reacts to).
fn mqtt_brokers() -> Vec<(String, u16)> {
    if let Ok(v) = std::env::var("ROACHAT_MQTT_BROKERS") {
        if !v.trim().is_empty() {
            return v
                .split(',')
                .filter_map(|e| {
                    let (h, p) = e.trim().rsplit_once(':')?;
                    Some((h.to_string(), p.parse().ok()?))
                })
                .collect();
        }
    }
    MQTT_BROKERS.iter().map(|(h, p)| (h.to_string(), *p)).collect()
}
