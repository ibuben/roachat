//! P2P transport: the Roachat libp2p network (SPEC.md §10.4).
//!
//! - The node key is the user's root Ed25519 key, so a contact's PeerId follows from their ID.
//! - Connections: QUIC + TCP on one persistent port, Noise, Yamux.
//! - NAT: UPnP, AutoNAT, DCUtR hole punching, circuit relay v2 (every public node is a relay).
//! - Finding a contact's addresses: open connection → Kademlia (`/roachat/kad/1.0.0`)
//!   → signed record in the BitTorrent mainline DHT (BEP44, key = ID) → peer cache.
//! - Bootstrap without servers: `announce_peer`/`get_peers` in mainline DHT, peer cache, mDNS.
//! - Delivery: request-response `/roachat/envelope/0`.
//! - Offline recipients: if direct delivery does not succeed within `DIRECT_GRACE`, the envelope
//!   is stored on the `MAILBOX_REPLICAS` nodes closest (Kademlia) to the recipient's mailbox key
//!   (`/roachat/mailbox/0`); the recipient fetches its mailbox on start and periodically.

use super::mailbox::{self, day_of, mbox_key, MailboxLimits, MailboxStore, MboxItem};
use super::blob::{BlobLimits, BlobReq, BlobResp, BlobStore};
use super::server::ServerConfig;
use super::{Command, Ctx, Direct, DirectIn, Handle, Incoming, Link};
use crate::drops::now_secs;
use crate::identity::UserId;
use anyhow::Result;
use futures_util::StreamExt;
use libp2p::{
    allow_block_list, autonat, dcutr, identify, identity, kad,
    multiaddr::Protocol,
    noise, ping, relay,
    request_response::{self, OutboundRequestId, ProtocolSupport},
    swarm::{behaviour::toggle::Toggle, dial_opts::DialOpts, NetworkBehaviour, SwarmEvent},
    tcp, upnp, yamux, Multiaddr, PeerId, StreamProtocol, Swarm,
};
use mainline::async_dht::AsyncDht;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const KAD_PROTO: StreamProtocol = StreamProtocol::new("/roachat/kad/1.0.0");
const ENV_PROTO: StreamProtocol = StreamProtocol::new("/roachat/envelope/0");
/// Domain labels for the mainline DHT. They are only ever hashed together with the
/// current day (and the user's ID), never sent as-is: the wire shows no fixed string
/// or fixed infohash to match on, and both rotate daily.
/// The address record is signed by a key blinded per day (`crate::blind`), so the
/// ID itself never appears in DHT traffic.
const ADDR_LABEL: &[u8] = b"roachat/addr/v2";
const BOOTSTRAP_LABEL: &[u8] = b"roachat/bootstrap/v1";
/// Bootstrap gives only IP:port, but the QUIC obfuscation key comes from the PeerId.
/// So every node also keeps a BEP44 record "IP:port → PeerId" (signed by the PeerId)
/// under a key anyone can derive from IP, port and day. This tells a searcher only what
/// it could learn by connecting anyway, and means no traffic ever uses a public key.
const BOOT_ID_LABEL: &[u8] = b"roachat/boot-id/v1";
const MBOX_PROTO: StreamProtocol = StreamProtocol::new("/roachat/mailbox/0");
const DIRECT_PROTO: StreamProtocol = StreamProtocol::new("/roachat/direct/0");
const BLOB_PROTO: StreamProtocol = StreamProtocol::new("/roachat/blob/0");
const SEND_TIMEOUT: Duration = Duration::from_secs(18);
/// How long to try direct delivery before also storing in mailboxes.
const DIRECT_GRACE: Duration = Duration::from_secs(3);
const MAILBOX_REPLICAS: usize = 8;
const FETCH_EVERY: Duration = Duration::from_secs(5 * 60);
const RESEND_EVERY: Duration = Duration::from_secs(3);
const PUBLISH_EVERY: Duration = Duration::from_secs(20 * 60);
const BOOTSTRAP_EVERY: Duration = Duration::from_secs(10 * 60);
const MAX_CACHED_PEERS: usize = 300;
const MAX_MAINLINE_VALUE: usize = 1000;
const NAME: &str = "p2p";

pub struct P2pConfig {
    pub secret: [u8; 32],
    pub port: u16,
    pub data_dir: PathBuf,
    pub mdns: bool,
    pub mainline: bool,
    /// A dedicated anchor node (`roachat serve`): its access mode and quotas
    /// (`transport::server`). Relays with room for many clients and for files (public
    /// nodes relay at most ~128 KB / 2 min per circuit).
    pub server: Option<ServerConfig>,
}

/// How often a closed anchor node looks at its allow list for changes.
const ALLOW_CHECK: Duration = Duration::from_secs(5);

/// Redial anchors that dropped this often.
const ANCHOR_REDIAL: Duration = Duration::from_secs(30);
/// Relay reservations: on public relays (behind NAT), and on anchors in addition.
const MAX_PUBLIC_RELAYS: usize = 2;
const MAX_ANCHOR_RELAYS: usize = 2;



#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvRequest {
    pub drop: String,
    pub epoch: u64,
    #[serde(with = "serde_bytes")]
    pub envelope: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvResponse {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectResp {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MboxReq {
    /// Keep an envelope for `recipient` (sender = the requesting peer).
    Store {
        #[serde(with = "serde_bytes")]
        recipient: Vec<u8>,
        day: u64,
        drop: String,
        epoch: u64,
        #[serde(with = "serde_bytes")]
        envelope: Vec<u8>,
    },
    /// Fetch the requester's own mailbox for `day`, items with id > `after`.
    Fetch { day: u64, after: u64 },
    /// Delete fetched items from the requester's own mailbox.
    Delete { day: u64, ids: Vec<u64> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MboxResp {
    Stored(bool),
    Items { items: Vec<MboxItem>, more: bool },
    Deleted(u32),
    Refused,
}

#[derive(NetworkBehaviour)]
struct Behaviour {
    /// Closed anchor node only: refuses every peer not on the allow list (right after
    /// the handshake, before any protocol runs) and cuts off removed ones.
    allow: Toggle<allow_block_list::Behaviour<allow_block_list::AllowedPeers>>,
    relay_client: relay::client::Behaviour,
    relay: relay::Behaviour,
    dcutr: dcutr::Behaviour,
    identify: identify::Behaviour,
    ping: ping::Behaviour,
    autonat: autonat::Behaviour,
    kad: kad::Behaviour<kad::store::MemoryStore>,
    mdns: Toggle<libp2p::mdns::tokio::Behaviour>,
    upnp: upnp::tokio::Behaviour,
    env: request_response::cbor::Behaviour<EnvRequest, EnvResponse>,
    mbox: request_response::cbor::Behaviour<MboxReq, MboxResp>,
    direct: request_response::cbor::Behaviour<Direct, DirectResp>,
    blob: request_response::cbor::Behaviour<BlobReq, BlobResp>,
}

/// PeerId of a Roachat user (their root key is the libp2p ed25519 key).
pub fn peer_id_of(id: &UserId) -> Option<PeerId> {
    let pk = identity::ed25519::PublicKey::try_from_bytes(&id.0).ok()?;
    Some(identity::PublicKey::from(pk).to_peer_id())
}

/// Roachat user behind a PeerId (ed25519 keys are inlined in the PeerId).
pub fn user_of(peer: &PeerId) -> Option<UserId> {
    let mh: &libp2p::multihash::Multihash<64> = peer.as_ref();
    if mh.code() != 0 {
        return None;
    }
    let pk = identity::PublicKey::try_decode_protobuf(mh.digest()).ok()?;
    Some(UserId(pk.try_into_ed25519().ok()?.to_bytes()))
}

#[derive(Clone, Copy)]
enum ReqKind {
    Env,
    Direct,
}

enum Purpose {
    /// Find mailbox nodes for these pending sends.
    Store { ids: Vec<u64>, recipient: UserId, day: u64 },
    /// Find the nodes holding my mailbox for `day`.
    Fetch { day: u64 },
}

enum MboxOut {
    Store { pending: u64 },
    Fetch { day: u64 },
    Delete,
}

pub fn spawn(cfg: P2pConfig, ctx: Ctx) -> Handle {
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        if let Err(e) = run(cfg, rx, ctx.clone()).await {
            ctx.report(NAME, NAME, false, format!("failed: {e:#}"));
        }
    });
    Handle {
        name: NAME.into(),
        kind: NAME.into(),
        tx,
    }
}

enum Msg {
    /// Addresses of a peer found in mainline DHT.
    Addrs(PeerId, Vec<Multiaddr>),
    /// Other Roachat nodes announced in mainline DHT.
    /// Bootstrap addresses and, where its record was found, the PeerId behind each.
    Bootstrap(Vec<(SocketAddrV4, Option<PeerId>)>),
    MainlineReady(bool),
}

enum Req {
    Env(EnvRequest),
    /// Peer to peer only: never left in mailboxes.
    Direct(Direct),
}

struct PendingSend {
    peer: PeerId,
    to: UserId,
    req: Req,
    done: Option<oneshot::Sender<bool>>,
    created: Instant,
    deadline: Instant,
    inflight: bool,
    last_try: Instant,
    mailbox_started: bool,
}

struct State {
    cfg: P2pConfig,
    ctx: Ctx,
    local: PeerId,
    me: UserId,
    mbox_store: Option<MailboxStore>,
    queries: HashMap<kad::QueryId, Purpose>,
    mbox_out: HashMap<OutboundRequestId, MboxOut>,
    fetch_at: Option<Instant>,
    last_fetch: Option<Instant>,
    mbox_count: u64,
    msg_tx: mpsc::Sender<Msg>,
    dht: Option<AsyncDht>,
    mainline_ok: bool,
    pending: HashMap<u64, PendingSend>,
    next_id: u64,
    inflight: HashMap<OutboundRequestId, u64>,
    direct_inflight: HashMap<OutboundRequestId, u64>,
    /// Known addresses of Roachat peers (persisted to peers.txt).
    known: HashMap<PeerId, HashSet<Multiaddr>>,
    cache_dirty: bool,
    last_lookup: HashMap<PeerId, Instant>,
    nat: &'static str,
    relays: HashSet<PeerId>,
    publish_at: Option<Instant>,
    last_status: String,
    kad_bootstrapped_at: Option<Instant>,
    /// Open connections per peer: (direct, relayed).
    links: HashMap<PeerId, (u32, u32)>,
    /// Anchor nodes (`crate::anchors`) and the addresses they were configured with.
    anchors: HashMap<PeerId, Vec<Multiaddr>>,
    anchor_relays: HashSet<PeerId>,
    anchor_dial_at: Instant,
    /// Anchor node: files kept for offline recipients.
    blob_store: Option<BlobStore>,
    /// Our requests to anchors' file stores, waiting for an answer.
    blob_out: HashMap<OutboundRequestId, oneshot::Sender<Option<BlobResp>>>,
    /// Closed anchor node: the peers on the allow list, and the list file's state.
    allowed: HashSet<PeerId>,
    allow_stamp: Option<(std::time::SystemTime, u64)>,
    allow_check_at: Instant,
    allow_error: Option<String>,
}

/// TCP → obfuscation → multistream-select → Noise → Yamux.
pub(crate) fn tcp_transport(
    key: &identity::Keypair,
) -> Result<
    libp2p::core::transport::Boxed<(PeerId, libp2p::core::muxing::StreamMuxerBox)>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    use libp2p::core::{muxing::StreamMuxerBox, upgrade::Version, Transport as _};
    let local = key.public().to_peer_id();
    Ok(tcp::tokio::Transport::new(tcp::Config::default().nodelay(true))
        .and_then(move |stream, endpoint| async move {
            let k = super::obfs_tcp::key_for(&local, &endpoint)?;
            let listener = endpoint.is_listener() || matches!(
                endpoint,
                libp2p::core::ConnectedPoint::Dialer { role_override: libp2p::core::Endpoint::Listener, .. }
            );
            Ok::<_, std::io::Error>(super::obfs_tcp::ObfsStream::new(stream, k, listener))
        })
        .upgrade(Version::V1)
        .authenticate(noise::Config::new(key)?)
        .multiplex(yamux::Config::default())
        .map(|(peer, muxer), _| (peer, StreamMuxerBox::new(muxer)))
        .boxed())
}

async fn run(cfg: P2pConfig, mut rx: mpsc::Receiver<Command>, ctx: Ctx) -> Result<()> {
    let keypair = identity::Keypair::ed25519_from_bytes(cfg.secret)?;
    let local = keypair.public().to_peer_id();
    if debug_on() { eprintln!("[p2p] local peer {local}"); }
    let id_key = keypair.clone();
    let enable_mdns = cfg.mdns;
    let relay_cfg = cfg.server.as_ref().map(|s| s.relay_config());
    let closed = cfg.server.as_ref().is_some_and(|s| s.closed);

    let builder = libp2p::SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        // QUIC with every datagram obfuscated (transport/obfs.rs): no QUIC signature
        // on the wire. MTU bound leaves room for the obfuscation overhead.
        .with_quic_config(|c| {
            c.mtu_upper_bound(1452 - super::obfs::OVERHEAD as u16)
                .with_socket_hook(std::sync::Arc::new(super::obfs::Hook(
                    super::obfs::Obfuscator::new(&local),
                )))
        })
        // TCP with the whole session obfuscated (transport/obfs_tcp.rs): no plaintext
        // multistream-select on the wire.
        .with_other_transport(tcp_transport)?;
    // Android has no /etc/resolv.conf for hickory to read.
    #[cfg(not(target_os = "android"))]
    let builder = builder.with_dns()?;
    #[cfg(target_os = "android")]
    let builder = builder.with_dns_config(
        {
            use hickory_resolver::config::{CLOUDFLARE, GOOGLE};
            let servers = CLOUDFLARE.udp_and_tcp().chain(GOOGLE.udp_and_tcp()).collect();
            libp2p::dns::ResolverConfig::from_name_servers(servers)
        },
        libp2p::dns::ResolverOpts::default(),
    );
    let mut swarm = builder
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(|key, relay_client| {
            let id = key.public().to_peer_id();
            let mut kc = kad::Config::new(KAD_PROTO);
            kc.set_query_timeout(Duration::from_secs(30));
            let mdns = if enable_mdns {
                // Not fatal: some platforms (Android) may refuse multicast sockets.
                match libp2p::mdns::tokio::Behaviour::new(Default::default(), id) {
                    Ok(m) => Some(m),
                    Err(e) => {
                        eprintln!("mdns disabled: {e}");
                        None
                    }
                }
            } else {
                None
            };
            Ok(Behaviour {
                allow: closed.then(allow_block_list::Behaviour::default).into(),
                relay_client,
                relay: relay::Behaviour::new(id, relay_cfg.unwrap_or_default()),
                dcutr: dcutr::Behaviour::new(id),
                identify: identify::Behaviour::new(
                    identify::Config::new("/roachat/0.0.1".into(), key.public())
                        .with_agent_version(format!("roachat/{}", env!("CARGO_PKG_VERSION"))),
                ),
                ping: ping::Behaviour::new(ping::Config::new()),
                autonat: autonat::Behaviour::new(id, Default::default()),
                kad: kad::Behaviour::with_config(id, kad::store::MemoryStore::new(id), kc),
                mdns: mdns.into(),
                upnp: upnp::tokio::Behaviour::default(),
                env: request_response::cbor::Behaviour::new(
                    [(ENV_PROTO, ProtocolSupport::Full)],
                    request_response::Config::default()
                        .with_request_timeout(Duration::from_secs(10)),
                ),
                mbox: request_response::cbor::Behaviour::new(
                    [(MBOX_PROTO, ProtocolSupport::Full)],
                    request_response::Config::default()
                        .with_request_timeout(Duration::from_secs(20)),
                ),
                direct: request_response::cbor::Behaviour::new(
                    [(DIRECT_PROTO, ProtocolSupport::Full)],
                    request_response::Config::default()
                        .with_request_timeout(Duration::from_secs(30)),
                ),
                blob: request_response::cbor::Behaviour::new(
                    [(BLOB_PROTO, ProtocolSupport::Full)],
                    request_response::Config::default()
                        .with_request_timeout(Duration::from_secs(60)),
                ),
            })
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(600)))
        .build();

    // Desktop nodes are full nodes: they serve the DHT and keep mailboxes for others
    // (by default Kademlia stays a client until an external address is confirmed).
    swarm.behaviour_mut().kad.set_mode(Some(kad::Mode::Server));

    let port = listen(&mut swarm, cfg.port)?;

    let mbox_limits = match &cfg.server {
        Some(s) => MailboxLimits {
            total: s.limits.mailbox_total as i64,
            per_key: s.limits.mailbox_per_recipient as i64,
            per_sender_hour: s.limits.mailbox_per_sender_hour as i64,
        },
        None => MailboxLimits::default(),
    };
    let mbox_store = match MailboxStore::open_with(&cfg.data_dir.join("mailbox.db"), mbox_limits) {
        Ok(m) => Some(m),
        Err(e) => {
            ctx.report(NAME, NAME, false, format!("mailbox disabled: {e}"));
            None
        }
    };
    let me = user_of(&local).expect("ed25519 peer id");
    // Anchor nodes keep files for offline recipients; ordinary nodes do not.
    let blob_store = match &cfg.server {
        Some(s) => {
            let mb = 1024 * 1024;
            let limits = BlobLimits {
                total: s.limits.files_total_mb * mb,
                per_sender_day: s.limits.files_per_sender_day_mb * mb,
                per_recipient: s.limits.files_per_recipient_mb * mb,
            };
            Some(BlobStore::open(&cfg.data_dir.join("blobs"), limits)?)
        }
        None => None,
    };

    let (msg_tx, mut msg_rx) = mpsc::channel(64);
    let mut st = State {
        cfg,
        ctx,
        local,
        me,
        mbox_count: mbox_store.as_ref().map(|m| m.count()).unwrap_or(0),
        mbox_store,
        queries: HashMap::new(),
        mbox_out: HashMap::new(),
        fetch_at: Some(Instant::now() + Duration::from_secs(15)),
        last_fetch: None,
        msg_tx,
        dht: None,
        mainline_ok: false,
        pending: HashMap::new(),
        next_id: 0,
        inflight: HashMap::new(),
        direct_inflight: HashMap::new(),
        known: HashMap::new(),
        cache_dirty: false,
        last_lookup: HashMap::new(),
        nat: "unknown",
        relays: HashSet::new(),
        publish_at: Some(Instant::now() + Duration::from_secs(20)),
        last_status: String::new(),
        kad_bootstrapped_at: None,
        links: HashMap::new(),
        anchors: HashMap::new(),
        anchor_relays: HashSet::new(),
        anchor_dial_at: Instant::now(),
        blob_store,
        blob_out: HashMap::new(),
        allowed: HashSet::new(),
        allow_stamp: None,
        allow_check_at: Instant::now(),
        allow_error: None,
    };
    if closed {
        // Only its members: no cached strangers, which the DHT would hand out to clients.
        st.reload_allow(&mut swarm);
        let _ = std::fs::remove_file(st.cache_path());
    } else {
        st.load_cache(&mut swarm);
    }

    if st.cfg.mainline {
        match mainline::Dht::client() {
            Ok(dht) => {
                let dht = dht.as_async();
                st.dht = Some(dht.clone());
                let tx = st.msg_tx.clone();
                tokio::spawn(async move {
                    let ok = dht.bootstrapped().await;
                    let _ = tx.send(Msg::MainlineReady(ok)).await;
                    loop {
                        bootstrap_round(&dht, &id_key, port, &tx).await;
                        tokio::time::sleep(BOOTSTRAP_EVERY).await;
                    }
                });
            }
            Err(e) => st.ctx.report(NAME, NAME, false, format!("mainline DHT: {e}")),
        }
    }

    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // First publish 20 s after start. A deadline, not `now - PUBLISH_EVERY`: on
    // Windows Instant counts from boot, and that subtraction panics while uptime
    // is under PUBLISH_EVERY.
    let mut next_publish = Instant::now() + Duration::from_secs(20);
    let mut last_save = Instant::now();
    let mut last_expire = Instant::now();
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => {
                    st.save_cache();
                    return Ok(());
                }
                Some(Command::Publish { drop, epoch, envelope, done, to }) => {
                    st.on_publish(&mut swarm, to, Req::Env(EnvRequest { drop, epoch, envelope }), done)
                }
                Some(Command::Direct { to, msg, done }) => {
                    st.on_publish(&mut swarm, Some(to), Req::Direct(msg), done)
                }
                Some(Command::Watch { .. }) => {}
                Some(Command::Anchors(list)) => st.set_anchors(&mut swarm, list),
                Some(Command::Blob { to, addrs, req, done }) => st.blob_request(&mut swarm, to, addrs, req, done),
            },
            ev = swarm.select_next_some() => st.on_swarm(&mut swarm, ev),
            Some(m) = msg_rx.recv() => st.on_msg(&mut swarm, m),
            _ = tick.tick() => {
                st.on_tick(&mut swarm);
                let due = st.publish_at.is_some_and(|t| Instant::now() >= t)
                    || Instant::now() >= next_publish;
                if due {
                    st.publish_at = None;
                    next_publish = Instant::now() + PUBLISH_EVERY;
                    st.publish_record(&swarm);
                }
                if st.cache_dirty && last_save.elapsed() >= Duration::from_secs(60) {
                    last_save = Instant::now();
                    st.save_cache();
                }
                if last_expire.elapsed() >= Duration::from_secs(60) {
                    last_expire = Instant::now();
                    if let Some(m) = &st.mbox_store {
                        let _ = m.expire(now_secs());
                        st.mbox_count = m.count();
                    }
                    if let Some(b) = &st.blob_store {
                        let _ = b.expire(now_secs());
                    }
                }
            }
        }
    }
}

fn listen(swarm: &mut Swarm<Behaviour>, port: u16) -> Result<u16> {
    let try_port = |swarm: &mut Swarm<Behaviour>, p: u16| -> Result<()> {
        swarm.listen_on(format!("/ip4/0.0.0.0/tcp/{p}").parse()?)?;
        swarm.listen_on(format!("/ip4/0.0.0.0/udp/{p}/quic-v1").parse()?)?;
        let _ = swarm.listen_on(format!("/ip6/::/tcp/{p}").parse()?);
        let _ = swarm.listen_on(format!("/ip6/::/udp/{p}/quic-v1").parse()?);
        Ok(())
    };
    match try_port(swarm, port) {
        Ok(()) => Ok(port),
        Err(_) => {
            try_port(swarm, 0)?;
            Ok(0)
        }
    }
}

/// Bootstrap infohash for a given day.
fn bootstrap_topic(day: u64) -> mainline::Id {
    let mut h = Sha256::new();
    h.update(BOOTSTRAP_LABEL);
    h.update(day.to_be_bytes());
    mainline::Id::from_bytes(&h.finalize()[..20]).expect("20 bytes")
}

/// BEP44 bencoded signable part (no salt), as in BEP44 / `mainline::MutableItem`.
fn bep44_signable(seq: i64, value: &[u8]) -> Vec<u8> {
    let mut v = format!("3:seqi{seq}e1:v{}:", value.len()).into_bytes();
    v.extend_from_slice(value);
    v
}

/// Publicly derivable BEP44 key for the "IP:port → PeerId" record (intentionally:
/// anyone who found IP:port may look it up). Its seed is public, so anyone can also
/// write there; the value is therefore signed by the PeerId it names.
fn boot_id_slot(ip: Ipv4Addr, port: u16, day: u64) -> mainline::SigningKey {
    let mut h = Sha256::new();
    h.update(BOOT_ID_LABEL);
    h.update(ip.octets());
    h.update(port.to_be_bytes());
    h.update(day.to_be_bytes());
    mainline::SigningKey::from_bytes(&h.finalize().into())
}

fn boot_id_message(ip: Ipv4Addr, port: u16, day: u64) -> Vec<u8> {
    let mut m = BOOT_ID_LABEL.to_vec();
    m.extend_from_slice(&ip.octets());
    m.extend_from_slice(&port.to_be_bytes());
    m.extend_from_slice(&day.to_be_bytes());
    m
}

/// Value: `len(1) ‖ PeerId ‖ signature by the PeerId's key over boot_id_message`.
fn boot_id_value(key: &identity::Keypair, ip: Ipv4Addr, port: u16, day: u64) -> Option<Vec<u8>> {
    let peer = key.public().to_peer_id().to_bytes();
    let sig = key.sign(&boot_id_message(ip, port, day)).ok()?;
    let mut v = vec![u8::try_from(peer.len()).ok()?];
    v.extend_from_slice(&peer);
    v.extend_from_slice(&sig);
    Some(v)
}

fn parse_boot_id(v: &[u8], ip: Ipv4Addr, port: u16, day: u64) -> Option<PeerId> {
    let n = *v.first()? as usize;
    let peer = PeerId::from_bytes(v.get(1..1 + n)?).ok()?;
    let sig = v.get(1 + n..)?;
    // Ed25519 PeerIds embed the public key (identity multihash).
    let mh: &libp2p::multihash::Multihash<64> = peer.as_ref();
    if mh.code() != 0 {
        return None;
    }
    let pk = identity::PublicKey::try_decode_protobuf(mh.digest()).ok()?;
    pk.verify(&boot_id_message(ip, port, day), sig).then_some(peer)
}

/// PeerId behind a bootstrap address, from today's or yesterday's record.
async fn resolve_boot_id(dht: &AsyncDht, a: SocketAddrV4) -> Option<PeerId> {
    let today = day_of(now_secs());
    for day in [today, today.saturating_sub(1)] {
        let slot = boot_id_slot(*a.ip(), a.port(), day);
        let key = slot.verifying_key().to_bytes();
        if let Some(item) = dht.get_mutable_most_recent(&key, None).await {
            if let Some(p) = parse_boot_id(item.value(), *a.ip(), a.port(), day) {
                return Some(p);
            }
        }
    }
    None
}

async fn bootstrap_round(dht: &AsyncDht, id_key: &identity::Keypair, port: u16, tx: &mpsc::Sender<Msg>) {
    let today = day_of(now_secs());
    if port != 0 {
        let _ = dht.announce_peer(bootstrap_topic(today), Some(port)).await;
        // Our IP as the DHT sees it is what others will get from get_peers.
        if let Some(public) = dht.info().await.public_address() {
            let ip = *public.ip();
            if let Some(v) = boot_id_value(id_key, ip, port, today) {
                let item = mainline::MutableItem::new(boot_id_slot(ip, port, today), &v, now_secs() as i64, None);
                let _ = dht.put_mutable(item, None).await;
            }
        }
    }
    // Yesterday's swarm too: peers that have not re-announced since midnight UTC.
    let mut found = Vec::new();
    for day in [today, today.saturating_sub(1)] {
        let mut stream = dht.get_peers(bootstrap_topic(day));
        let deadline = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                batch = stream.next() => match batch {
                    Some(peers) => {
                        found.extend(peers);
                        if found.len() >= 64 { break; }
                    }
                    None => break,
                }
            }
        }
        if found.len() >= 64 {
            break;
        }
    }
    found.sort();
    found.dedup();
    found.shuffle(&mut rand::thread_rng());
    found.truncate(16);
    let resolved = futures_util::future::join_all(
        found.into_iter().map(|a| async move { (a, resolve_boot_id(dht, a).await) }),
    )
    .await;
    let _ = tx.send(Msg::Bootstrap(resolved)).await;
}

fn is_dialable(addr: &Multiaddr) -> bool {
    match addr.iter().next() {
        Some(Protocol::Ip4(ip)) => !ip.is_loopback() && !ip.is_unspecified(),
        Some(Protocol::Ip6(ip)) => !ip.is_loopback() && !ip.is_unspecified(),
        Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_)) => true,
        _ => false,
    }
}

fn is_global(addr: &Multiaddr) -> bool {
    match addr.iter().next() {
        Some(Protocol::Ip4(ip)) => {
            !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()
                || ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64) // CGNAT 100.64/10
        }
        Some(Protocol::Ip6(ip)) => {
            let s = ip.segments()[0];
            !(ip.is_loopback() || ip.is_unspecified() || (s & 0xffc0) == 0xfe80 || (s & 0xfe00) == 0xfc00)
        }
        _ => false,
    }
}

/// Diagnostics to stderr, off unless env ROACHAT_P2P_DEBUG=1 (addresses found, dials, failures).
pub(crate) fn debug_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ROACHAT_P2P_DEBUG").is_ok_and(|v| v == "1"))
}
macro_rules! p2p_debug {
    ($($t:tt)*) => { if debug_on() { eprintln!("[p2p] {}", format!($($t)*)); } };
}

fn is_circuit(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| matches!(p, Protocol::P2pCircuit))
}

impl State {
    fn on_publish(
        &mut self,
        swarm: &mut Swarm<Behaviour>,
        to: Option<UserId>,
        req: Req,
        done: oneshot::Sender<bool>,
    ) {
        let (Some(user), Some(peer)) = (to, to.as_ref().and_then(peer_id_of)) else {
            let _ = done.send(false);
            return;
        };
        if peer == self.local {
            let _ = done.send(false);
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let now = Instant::now();
        let req_kind = match &req {
            Req::Env(_) => ReqKind::Env,
            Req::Direct(_) => ReqKind::Direct,
        };
        self.pending.insert(
            id,
            PendingSend {
                peer,
                to: user,
                req,
                done: Some(done),
                created: now,
                deadline: now + SEND_TIMEOUT,
                inflight: false,
                last_try: now - RESEND_EVERY,
                // Direct data has no store-and-forward fallback.
                mailbox_started: matches!(req_kind, ReqKind::Direct),
            },
        );
        self.try_send(swarm, id);
        if !swarm.is_connected(&peer) {
            self.lookup(swarm, peer, user);
        }
    }

    /// Direct delivery is taking too long: also leave the envelope in the recipient's mailboxes.
    fn start_mailbox(&mut self, swarm: &mut Swarm<Behaviour>, id: u64) {
        let Some(p) = self.pending.get_mut(&id) else { return };
        p.mailbox_started = true;
        let day = day_of(now_secs());
        let recipient = p.to;
        let qid = swarm
            .behaviour_mut()
            .kad
            .get_closest_peers(mbox_key(&recipient.0, day));
        self.queries.insert(qid, Purpose::Store { ids: vec![id], recipient, day });
    }

    /// Look up the nodes that hold my mailbox for the last `FETCH_DAYS` days.
    fn fetch_mailboxes(&mut self, swarm: &mut Swarm<Behaviour>) {
        self.last_fetch = Some(Instant::now());
        let today = day_of(now_secs());
        for day in today.saturating_sub(mailbox::FETCH_DAYS - 1)..=today {
            let qid = swarm.behaviour_mut().kad.get_closest_peers(mbox_key(&self.me.0, day));
            self.queries.insert(qid, Purpose::Fetch { day });
        }
    }

    fn addrs_of(&self, peer: &PeerId) -> Vec<Multiaddr> {
        self.known.get(peer).map(|s| s.iter().cloned().collect()).unwrap_or_default()
    }

    /// Closest peers for a mailbox key are known: store or fetch there.
    fn on_closest(&mut self, swarm: &mut Swarm<Behaviour>, purpose: Purpose, peers: Vec<PeerId>) {
        match purpose {
            Purpose::Store { ids, recipient, day } => {
                let recipient_peer = peer_id_of(&recipient);
                let targets: Vec<PeerId> = self.with_anchors(
                    peers
                        .into_iter()
                        .filter(|p| Some(*p) != recipient_peer && *p != self.local)
                        .take(MAILBOX_REPLICAS)
                        .collect(),
                    recipient_peer,
                );
                for id in ids {
                    let Some(PendingSend { req: Req::Env(env), .. }) = self.pending.get(&id) else {
                        continue;
                    };
                    let req = MboxReq::Store {
                        recipient: recipient.0.to_vec(),
                        day,
                        drop: env.drop.clone(),
                        epoch: env.epoch,
                        envelope: env.envelope.clone(),
                    };
                    for t in &targets {
                        let rid = swarm.behaviour_mut().mbox.send_request_with_addresses(
                            t,
                            req.clone(),
                            self.addrs_of(t),
                        );
                        self.mbox_out.insert(rid, MboxOut::Store { pending: id });
                    }
                }
            }
            Purpose::Fetch { day } => {
                let local = self.local;
                let targets: Vec<PeerId> = self.with_anchors(
                    peers.into_iter().filter(|p| *p != local).take(MAILBOX_REPLICAS).collect(),
                    None,
                );
                for t in targets {
                    self.send_fetch(swarm, t, day, 0);
                }
            }
        }
    }

    fn send_fetch(&mut self, swarm: &mut Swarm<Behaviour>, peer: PeerId, day: u64, after: u64) {
        let rid = swarm.behaviour_mut().mbox.send_request_with_addresses(
            &peer,
            MboxReq::Fetch { day, after },
            self.addrs_of(&peer),
        );
        self.mbox_out.insert(rid, MboxOut::Fetch { day });
    }

    /// Serve a mailbox request from `peer`.
    fn serve_mbox(&mut self, peer: &PeerId, req: MboxReq) -> MboxResp {
        let (Some(store), Some(requester)) = (&self.mbox_store, user_of(peer)) else {
            return MboxResp::Refused;
        };
        // Closed node: such peers cannot even connect; refuse here too, in case.
        if self.cfg.server.as_ref().is_some_and(|s| s.closed) && !self.allowed.contains(peer) {
            return MboxResp::Refused;
        }
        let now = now_secs();
        let today = day_of(now);
        let resp = match req {
            MboxReq::Store { recipient, day, drop, epoch, envelope } => {
                let Ok(recipient) = <[u8; 32]>::try_from(recipient.as_slice()) else {
                    return MboxResp::Refused;
                };
                if envelope.len() != crate::envelope::ENVELOPE_SIZE
                    || day + 1 < today
                    || day > today + 1
                    || drop.len() > 128
                {
                    return MboxResp::Refused;
                }
                let key = mbox_key(&recipient, day);
                MboxResp::Stored(
                    store
                        .store(&key, &requester.0, &drop, epoch, &envelope, now)
                        .unwrap_or(false),
                )
            }
            MboxReq::Fetch { day, after } => {
                match store.fetch(&mbox_key(&requester.0, day), after) {
                    Ok((items, more)) => MboxResp::Items { items, more },
                    Err(_) => MboxResp::Refused,
                }
            }
            MboxReq::Delete { day, ids } => MboxResp::Deleted(
                store
                    .delete(&mbox_key(&requester.0, day), &ids)
                    .unwrap_or(0),
            ),
        };
        self.mbox_count = store.count();
        resp
    }

    /// A mailbox answered one of our requests.
    fn on_mbox_response(&mut self, swarm: &mut Swarm<Behaviour>, peer: PeerId, out: MboxOut, resp: MboxResp) {
        match (out, resp) {
            (MboxOut::Store { pending }, MboxResp::Stored(true)) => {
                // Kept by at least one mailbox: report success; the recipient's ACK
                // (through any channel) will mark it delivered.
                if let Some(mut p) = self.pending.remove(&pending) {
                    if let Some(done) = p.done.take() {
                        let _ = done.send(true);
                    }
                }
            }
            (MboxOut::Fetch { day }, MboxResp::Items { items, more }) => {
                let last = items.last().map(|i| i.id);
                let ids: Vec<u64> = items.iter().map(|i| i.id).collect();
                for it in items {
                    let Ok(from) = <[u8; 32]>::try_from(it.from.as_slice()) else { continue };
                    let _ = self.ctx.incoming.try_send(Incoming {
                        transport: "p2p-mailbox".into(),
                        drop: it.drop,
                        envelope: it.envelope,
                        hint: Some((UserId(from), it.epoch)),
                    });
                }
                if !ids.is_empty() {
                    let rid = swarm.behaviour_mut().mbox.send_request(&peer, MboxReq::Delete { day, ids });
                    self.mbox_out.insert(rid, MboxOut::Delete);
                }
                if let (true, Some(after)) = (more, last) {
                    self.send_fetch(swarm, peer, day, after);
                }
            }
            _ => {}
        }
    }

    fn try_send(&mut self, swarm: &mut Swarm<Behaviour>, id: u64) {
        let Some(p) = self.pending.get_mut(&id) else { return };
        if p.inflight {
            return;
        }
        let addrs: Vec<Multiaddr> = self
            .known
            .get(&p.peer)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        p2p_debug!("send to {} with known addrs {addrs:?}", p.peer);
        p.inflight = true;
        p.last_try = Instant::now();
        match &p.req {
            Req::Env(r) => {
                let rid = swarm.behaviour_mut().env.send_request_with_addresses(&p.peer, r.clone(), addrs);
                self.inflight.insert(rid, id);
            }
            Req::Direct(r) => {
                let rid = swarm
                    .behaviour_mut()
                    .direct
                    .send_request_with_addresses(&p.peer, r.clone(), addrs);
                self.direct_inflight.insert(rid, id);
            }
        }
    }

    fn link_of(&self, peer: &PeerId) -> Link {
        match self.links.get(peer) {
            Some((d, _)) if *d > 0 => Link::Direct,
            Some((_, r)) if *r > 0 => Link::Relay,
            _ => Link::None,
        }
    }

    /// Tells the node when a peer's link changes (connected, upgraded, lost).
    fn link_changed(&mut self, peer: PeerId, before: Link) {
        let now = self.link_of(&peer);
        if now != before {
            if let Some(user) = user_of(&peer) {
                let _ = self.ctx.peer_link.try_send((user, now));
            }
        }
    }

    fn retry_peer(&mut self, swarm: &mut Swarm<Behaviour>, peer: PeerId) {
        let ids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.peer == peer && !p.inflight)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.try_send(swarm, id);
        }
    }

    fn lookup(&mut self, swarm: &mut Swarm<Behaviour>, peer: PeerId, user: UserId) {
        if self
            .last_lookup
            .get(&peer)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30))
        {
            return;
        }
        self.last_lookup.insert(peer, Instant::now());
        swarm.behaviour_mut().kad.get_closest_peers(peer);
        if let Some(dht) = self.dht.clone() {
            let tx = self.msg_tx.clone();
            tokio::spawn(async move {
                let today = day_of(now_secs());
                let mut item = None;
                // Today's record; right after midnight UTC it may not be published yet.
                for day in [today, today.saturating_sub(1)] {
                    let Some(key) = crate::blind::blinded_public(&user.0, ADDR_LABEL, day) else {
                        break;
                    };
                    item = dht.get_mutable_most_recent(&key, None).await;
                    if item.is_some() {
                        break;
                    }
                }
                if let Some(item) = item {
                    let addrs = String::from_utf8_lossy(item.value())
                        .lines()
                        .filter_map(|l| l.trim().parse::<Multiaddr>().ok())
                        .collect::<Vec<_>>();
                    let _ = tx.send(Msg::Addrs(peer, addrs)).await;
                }
            });
        }
    }

    fn add_known(&mut self, swarm: &mut Swarm<Behaviour>, peer: PeerId, addr: Multiaddr) {
        if peer == self.local || !(is_dialable(&addr) || is_circuit(&addr)) {
            return;
        }
        // A closed anchor node knows (and tells the DHT about) its members only.
        if self.closed() && !self.allowed.contains(&peer) {
            return;
        }
        // Strip a trailing /p2p/<peer> — it is implied.
        let mut addr = addr;
        if matches!(addr.iter().last(), Some(Protocol::P2p(p)) if p == peer) {
            addr.pop();
        }
        if self.known.entry(peer).or_default().insert(addr.clone()) {
            self.cache_dirty = true;
            swarm.add_peer_address(peer, addr.clone());
            swarm.behaviour_mut().kad.add_address(&peer, addr);
        }
    }

    fn on_msg(&mut self, swarm: &mut Swarm<Behaviour>, m: Msg) {
        match m {
            Msg::Addrs(peer, addrs) => {
                p2p_debug!("dht record of {peer}: {addrs:?}");
                for a in addrs {
                    self.add_known(swarm, peer, a);
                }
                if !swarm.is_connected(&peer) && self.pending.values().any(|p| p.peer == peer) {
                    let addrs: Vec<Multiaddr> =
                        self.known.get(&peer).map(|s| s.iter().cloned().collect()).unwrap_or_default();
                    let _ = swarm.dial(DialOpts::peer_id(peer).addresses(addrs).build());
                }
                self.retry_peer(swarm, peer);
            }
            Msg::Bootstrap(addrs) => {
                let connected = swarm.connected_peers().count();
                if connected >= 30 {
                    return;
                }
                for (a, peer) in addrs {
                    let quic: Multiaddr = format!("/ip4/{}/udp/{}/quic-v1", a.ip(), a.port())
                        .parse()
                        .expect("valid multiaddr");
                    let tcp: Multiaddr = format!("/ip4/{}/tcp/{}", a.ip(), a.port())
                        .parse()
                        .expect("valid multiaddr");
                    match peer {
                        Some(p) if p == self.local => {}
                        // Both QUIC and TCP are obfuscated with a key from the PeerId.
                        Some(p) => {
                            let _ = swarm.dial(DialOpts::peer_id(p).addresses(vec![quic, tcp]).build());
                        }
                        // No "IP:port → PeerId" record: no key, so no way to dial.
                        None => {}
                    }
                }
            }
            Msg::MainlineReady(ok) => self.mainline_ok = ok,
        }
    }

    fn on_tick(&mut self, swarm: &mut Swarm<Behaviour>) {
        let now = Instant::now();
        let expired: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| now >= p.deadline)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some(mut p) = self.pending.remove(&id) {
                if let Some(done) = p.done.take() {
                    let _ = done.send(false);
                }
            }
        }
        self.inflight.retain(|_, id| self.pending.contains_key(id));
        self.direct_inflight.retain(|_, id| self.pending.contains_key(id));
        let retry: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| !p.inflight && p.last_try.elapsed() >= RESEND_EVERY)
            .map(|(id, _)| *id)
            .collect();
        for id in retry {
            self.try_send(swarm, id);
        }
        let to_mailbox: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| !p.mailbox_started && p.created.elapsed() >= DIRECT_GRACE)
            .map(|(id, _)| *id)
            .collect();
        for id in to_mailbox {
            self.start_mailbox(swarm, id);
        }
        let fetch_due = self.fetch_at.is_some_and(|t| now >= t)
            || self.last_fetch.is_some_and(|t| t.elapsed() >= FETCH_EVERY);
        if fetch_due {
            self.fetch_at = None;
            self.fetch_mailboxes(swarm);
        }
        if self.closed() && self.allow_check_at.elapsed() >= ALLOW_CHECK {
            self.allow_check_at = Instant::now();
            self.reload_allow(swarm);
        }
        if self.anchor_dial_at.elapsed() >= ANCHOR_REDIAL {
            self.anchor_dial_at = Instant::now();
            self.dial_anchors(swarm);
        }
        self.report_status(swarm);
    }

    fn report_status(&mut self, swarm: &Swarm<Behaviour>) {
        let peers = swarm.connected_peers().count();
        let roachat = swarm
            .connected_peers()
            .filter(|p| self.known.contains_key(p))
            .count();
        let anchors_up = self.anchors.keys().filter(|p| swarm.is_connected(p)).count();
        let access = match (&self.cfg.server, &self.allow_error) {
            (Some(s), Some(e)) if s.closed => format!("closed, {} allowed (allow list NOT applied: {e}) · ", self.allowed.len()),
            (Some(s), None) if s.closed => format!("closed, {} allowed · ", self.allowed.len()),
            (Some(_), _) => "open · ".to_string(),
            (None, _) => String::new(),
        };
        let access = match &self.blob_store {
            Some(b) => {
                let (n, mb) = b.usage();
                format!("{access}files {n} ({mb} MB) · ")
            }
            None => access,
        };
        let detail = format!(
            "{access}peers {peers} (roachat {roachat}) · known {} · nat {} · relay {} · anchors {anchors_up}/{} · mailbox {} · mainline {}",
            self.known.len(),
            self.nat,
            self.relays.len() + self.anchor_relays.len(),
            self.anchors.len(),
            self.mbox_count,
            if self.dht.is_none() {
                "off"
            } else if self.mainline_ok {
                "ok"
            } else {
                "…"
            }
        );
        if detail != self.last_status {
            self.last_status = detail.clone();
            self.ctx.report(NAME, NAME, peers > 0 || self.mainline_ok || anchors_up > 0, detail);
        }
    }

    /// Our current addresses, as published in mainline DHT.
    fn my_addresses(&self, swarm: &Swarm<Behaviour>) -> Vec<Multiaddr> {
        let mut v: Vec<Multiaddr> = Vec::new();
        let mut push = |a: &Multiaddr| {
            if !v.contains(a) {
                v.push(a.clone());
            }
        };
        // Order of preference: confirmed external, relayed, then local-network listeners.
        swarm.external_addresses().for_each(&mut push);
        swarm.listeners().filter(|a| is_circuit(a)).for_each(&mut push);
        swarm.listeners().filter(|a| is_dialable(a) && is_global(a)).for_each(&mut push);
        swarm.listeners().filter(|a| is_dialable(a) && !is_global(a)).for_each(&mut push);
        v
    }

    fn publish_record(&mut self, swarm: &Swarm<Behaviour>) {
        let Some(dht) = self.dht.clone() else { return };
        let mut value = String::new();
        for a in self.my_addresses(swarm) {
            let line = a.to_string();
            if value.len() + line.len() + 1 > MAX_MAINLINE_VALUE {
                break;
            }
            value.push_str(&line);
            value.push('\n');
        }
        if value.is_empty() {
            return;
        }
        let now = now_secs();
        let key = crate::blind::BlindedKey::new(&self.cfg.secret, ADDR_LABEL, day_of(now));
        let seq = now as i64;
        let sig = key.sign(&bep44_signable(seq, value.as_bytes()));
        let item = mainline::MutableItem::new_signed_unchecked(key.public(), sig, value.as_bytes(), seq, None);
        tokio::spawn(async move {
            let _ = dht.put_mutable(item, None).await;
        });
    }

    fn on_swarm(&mut self, swarm: &mut Swarm<Behaviour>, ev: SwarmEvent<BehaviourEvent>) {
        match ev {
            SwarmEvent::NewListenAddr { .. } | SwarmEvent::ExternalAddrConfirmed { .. } => {
                self.publish_at.get_or_insert(Instant::now() + Duration::from_secs(10));
            }
            SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. } => {
                p2p_debug!("connected {peer_id} via {endpoint:?}");
                let relayed = is_circuit(endpoint.get_remote_address());
                let before = self.link_of(&peer_id);
                let e = self.links.entry(peer_id).or_default();
                if relayed { e.1 += 1 } else { e.0 += 1 }
                self.link_changed(peer_id, before);
                self.retry_peer(swarm, peer_id)
            }
            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                p2p_debug!("dial {peer_id:?} failed: {error}");
            }
            SwarmEvent::IncomingConnectionError { send_back_addr, error, .. } => {
                p2p_debug!("incoming from {send_back_addr} failed: {error}");
            }
            SwarmEvent::ConnectionClosed { peer_id, endpoint, .. } => {
                let relayed = is_circuit(endpoint.get_remote_address());
                let before = self.link_of(&peer_id);
                if let Some(e) = self.links.get_mut(&peer_id) {
                    if relayed { e.1 = e.1.saturating_sub(1) } else { e.0 = e.0.saturating_sub(1) }
                    if *e == (0, 0) {
                        self.links.remove(&peer_id);
                        // The reservation went with the connection: take one again on reconnect.
                        self.anchor_relays.remove(&peer_id);
                    }
                }
                self.link_changed(peer_id, before);
            }
            SwarmEvent::Behaviour(b) => self.on_behaviour(swarm, b),
            _ => {}
        }
    }

    fn on_behaviour(&mut self, swarm: &mut Swarm<Behaviour>, ev: BehaviourEvent) {
        match ev {
            BehaviourEvent::Env(request_response::Event::Message { peer, message, .. }) => match message {
                request_response::Message::Request { request, channel, .. } => {
                    let ok = request.envelope.len() == crate::envelope::ENVELOPE_SIZE;
                    if ok {
                        let _ = self.ctx.incoming.try_send(Incoming {
                            transport: NAME.into(),
                            drop: request.drop,
                            envelope: request.envelope,
                            hint: user_of(&peer).map(|u| (u, request.epoch)),
                        });
                    }
                    let _ = swarm.behaviour_mut().env.send_response(channel, EnvResponse { ok });
                }
                request_response::Message::Response { request_id, response } => {
                    if let Some(id) = self.inflight.remove(&request_id) {
                        if let Some(mut p) = self.pending.remove(&id) {
                            if let Some(done) = p.done.take() {
                                let _ = done.send(response.ok);
                            }
                        }
                    }
                }
            },
            BehaviourEvent::Env(request_response::Event::OutboundFailure { request_id, .. }) => {
                if let Some(id) = self.inflight.remove(&request_id) {
                    if let Some(p) = self.pending.get_mut(&id) {
                        p.inflight = false;
                    }
                }
            }
            BehaviourEvent::Direct(request_response::Event::Message { peer, message, .. }) => match message {
                request_response::Message::Request { request, channel, .. } => {
                    let ok = match user_of(&peer) {
                        Some(from) => self.ctx.direct.try_send(DirectIn { from, msg: request }).is_ok(),
                        None => false,
                    };
                    let _ = swarm.behaviour_mut().direct.send_response(channel, DirectResp { ok });
                }
                request_response::Message::Response { request_id, response } => {
                    if let Some(id) = self.direct_inflight.remove(&request_id) {
                        if let Some(mut p) = self.pending.remove(&id) {
                            if let Some(done) = p.done.take() {
                                let _ = done.send(response.ok);
                            }
                        }
                    }
                }
            },
            BehaviourEvent::Direct(request_response::Event::OutboundFailure { request_id, .. }) => {
                if let Some(id) = self.direct_inflight.remove(&request_id) {
                    if let Some(p) = self.pending.get_mut(&id) {
                        p.inflight = false;
                    }
                }
            }
            BehaviourEvent::Mbox(request_response::Event::Message { peer, message, .. }) => match message {
                request_response::Message::Request { request, channel, .. } => {
                    let resp = self.serve_mbox(&peer, request);
                    let _ = swarm.behaviour_mut().mbox.send_response(channel, resp);
                }
                request_response::Message::Response { request_id, response } => {
                    if let Some(out) = self.mbox_out.remove(&request_id) {
                        self.on_mbox_response(swarm, peer, out, response);
                    }
                }
            },
            BehaviourEvent::Mbox(request_response::Event::OutboundFailure { request_id, .. }) => {
                self.mbox_out.remove(&request_id);
            }
            BehaviourEvent::Blob(request_response::Event::Message { peer, message, .. }) => match message {
                request_response::Message::Request { request, channel, .. } => {
                    let resp = self.serve_blob(&peer, request);
                    let _ = swarm.behaviour_mut().blob.send_response(channel, resp);
                }
                request_response::Message::Response { request_id, response } => {
                    if let Some(done) = self.blob_out.remove(&request_id) {
                        let _ = done.send(Some(response));
                    }
                }
            },
            BehaviourEvent::Blob(request_response::Event::OutboundFailure { request_id, error, .. }) => {
                p2p_debug!("blob request failed: {error}");
                if let Some(done) = self.blob_out.remove(&request_id) {
                    let _ = done.send(None);
                }
            }
            BehaviourEvent::Identify(identify::Event::Received { peer_id, info, .. }) => {
                let is_roachat = info.protocols.iter().any(|p| *p == KAD_PROTO);
                if !is_roachat {
                    return;
                }
                // A new Roachat neighbour may hold our mailbox: check soon (at most every 30 s).
                if self.last_fetch.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
                    self.fetch_at.get_or_insert(Instant::now() + Duration::from_secs(5));
                }
                for a in info.listen_addrs.clone() {
                    self.add_known(swarm, peer_id, a);
                }
                let stale = self
                    .kad_bootstrapped_at
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(300));
                if stale && swarm.behaviour_mut().kad.bootstrap().is_ok() {
                    self.kad_bootstrapped_at = Some(Instant::now());
                }
                // Not known to be reachable: also reserve a slot on up to two anchors. Their
                // configured address is used even when private (a LAN anchor), and the
                // NAT status may never settle in a network with no public nodes.
                let is_relay = info.protocols.iter().any(|p| *p == relay::HOP_PROTOCOL_NAME);
                if let Some(addrs) = self.anchors.get(&peer_id) {
                    if self.nat != "public"
                        && is_relay
                        && self.anchor_relays.len() < MAX_ANCHOR_RELAYS
                        && !self.anchor_relays.contains(&peer_id)
                    {
                        if let Some(a) = addrs.iter().find(|a| !is_circuit(a)) {
                            let circuit = a.clone().with(Protocol::P2p(peer_id)).with(Protocol::P2pCircuit);
                            if swarm.listen_on(circuit).is_ok() {
                                p2p_debug!("relay reservation on anchor {peer_id}");
                                self.anchor_relays.insert(peer_id);
                            }
                        }
                    }
                    return;
                }
                // Behind NAT: reserve a slot on up to two public Roachat relays.
                if self.nat == "private" && is_relay && self.relays.len() < MAX_PUBLIC_RELAYS && !self.relays.contains(&peer_id) {
                    if let Some(a) = info.listen_addrs.iter().find(|a| is_global(a) && !is_circuit(a)) {
                        let circuit = a
                            .clone()
                            .with(Protocol::P2p(peer_id))
                            .with(Protocol::P2pCircuit);
                        if swarm.listen_on(circuit).is_ok() {
                            self.relays.insert(peer_id);
                        }
                    }
                }
            }
            BehaviourEvent::Autonat(autonat::Event::StatusChanged { new, .. }) => {
                self.nat = match new {
                    autonat::NatStatus::Public(_) => "public",
                    autonat::NatStatus::Private => "private",
                    autonat::NatStatus::Unknown => "unknown",
                };
            }
            BehaviourEvent::Kad(kad::Event::RoutingUpdated { peer, .. }) => self.retry_peer(swarm, peer),
            BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
                id,
                result: kad::QueryResult::GetClosestPeers(res),
                step,
                ..
            }) => {
                let peers = match res {
                    Ok(ok) => ok.peers,
                    Err(kad::GetClosestPeersError::Timeout { peers, .. }) => peers,
                };
                for info in &peers {
                    for a in info.addrs.clone() {
                        self.add_known(swarm, info.peer_id, a);
                    }
                }
                if step.last {
                    if let Some(purpose) = self.queries.remove(&id) {
                        let ids = peers.iter().map(|p| p.peer_id).collect();
                        self.on_closest(swarm, purpose, ids);
                    }
                }
                for info in peers {
                    self.retry_peer(swarm, info.peer_id);
                }
            }
            BehaviourEvent::Mdns(libp2p::mdns::Event::Discovered(list)) => {
                for (peer, addr) in list {
                    self.add_known(swarm, peer, addr.clone());
                    if !swarm.is_connected(&peer) {
                        let _ = swarm.dial(DialOpts::peer_id(peer).addresses(vec![addr]).build());
                    }
                }
            }
            BehaviourEvent::Upnp(upnp::Event::NewExternalAddr { .. }) => {
                self.publish_at.get_or_insert(Instant::now() + Duration::from_secs(5));
            }
            BehaviourEvent::RelayClient(relay::client::Event::ReservationReqAccepted { .. }) => {
                self.publish_at.get_or_insert(Instant::now() + Duration::from_secs(5));
            }
            _ => {}
        }
    }

    // ---- files for offline recipients (blob) ----

    fn blob_request(
        &mut self,
        swarm: &mut Swarm<Behaviour>,
        to: UserId,
        addrs: Vec<Multiaddr>,
        req: BlobReq,
        done: oneshot::Sender<Option<BlobResp>>,
    ) {
        let Some(peer) = peer_id_of(&to) else {
            let _ = done.send(None);
            return;
        };
        for a in addrs.iter().filter(|a| is_dialable(a)) {
            swarm.add_peer_address(peer, a.clone());
        }
        let mut all = self.addrs_of(&peer);
        for a in addrs {
            if !all.contains(&a) {
                all.push(a);
            }
        }
        let rid = swarm.behaviour_mut().blob.send_request_with_addresses(&peer, req, all);
        self.blob_out.insert(rid, done);
    }

    /// Serve a file store request (anchor nodes only).
    fn serve_blob(&mut self, peer: &PeerId, req: BlobReq) -> BlobResp {
        let (Some(store), Some(requester)) = (&self.blob_store, user_of(peer)) else {
            return BlobResp::Refused("not an anchor node".into());
        };
        let closed = self.cfg.server.as_ref().is_some_and(|s| s.closed);
        if closed && !self.allowed.contains(peer) {
            return BlobResp::Refused("not allowed".into());
        }
        let id16 = |v: &[u8]| <[u8; 16]>::try_from(v).ok();
        let now = now_secs();
        let r = match req {
            BlobReq::Put { id, recipient, size, index, data } => {
                let (Some(id), Ok(rcpt)) = (id16(&id), <[u8; 32]>::try_from(recipient.as_slice())) else {
                    return BlobResp::Refused("bad request".into());
                };
                // A closed node keeps files only for its own members.
                let rcpt_peer = peer_id_of(&UserId(rcpt));
                if closed && !rcpt_peer.is_some_and(|p| self.allowed.contains(&p)) {
                    return BlobResp::Refused("recipient not allowed".into());
                }
                store.put(&requester.0, &rcpt, &id, size, index, &data, now)
            }
            BlobReq::Get { id, index } => match id16(&id) {
                Some(id) => store.get(&requester.0, &id, index),
                None => Ok(BlobResp::Missing),
            },
            BlobReq::Done { id } => match id16(&id) {
                Some(id) => store.done(&requester.0, &id),
                None => Ok(BlobResp::Ok),
            },
        };
        self.last_status.clear();
        r.unwrap_or_else(|e| BlobResp::Refused(format!("store error: {e}")))
    }

    // ---- closed anchor node ----

    fn closed(&self) -> bool {
        self.cfg.server.as_ref().is_some_and(|s| s.closed)
    }

    /// Re-reads the allow list if the file changed; applies the difference (removed
    /// peers are disconnected at once). A broken file keeps the previous list.
    fn reload_allow(&mut self, swarm: &mut Swarm<Behaviour>) {
        let Some(cfg) = self.cfg.server.clone() else { return };
        let path = cfg.allow_path();
        let stamp = std::fs::metadata(&path).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        if stamp.is_some() && stamp == self.allow_stamp {
            return;
        }
        if stamp.is_none() && self.allow_stamp.is_none() && self.allow_error.is_none() && !self.allowed.is_empty() {
            return;
        }
        self.allow_stamp = stamp;
        let list = match super::server::read_allow(&cfg.dir) {
            Ok(l) => l,
            Err(e) => {
                let msg = format!("{e:#}");
                eprintln!("[server] {msg}; keeping the previous list ({} IDs)", self.allowed.len());
                self.allow_error = Some(msg);
                self.last_status.clear();
                return;
            }
        };
        self.allow_error = None;
        let new: HashSet<PeerId> = list.iter().filter_map(|a| peer_id_of(&a.id)).collect();
        let Some(allow) = swarm.behaviour_mut().allow.as_mut() else { return };
        for p in self.allowed.difference(&new) {
            allow.disallow_peer(*p);
        }
        let gone: Vec<PeerId> = self.allowed.difference(&new).copied().collect();
        for p in gone {
            swarm.behaviour_mut().kad.remove_peer(&p);
            self.known.remove(&p);
        }
        let Some(allow) = swarm.behaviour_mut().allow.as_mut() else { return };
        for p in new.difference(&self.allowed) {
            allow.allow_peer(*p);
        }
        if new != self.allowed {
            eprintln!("[server] allow list: {} IDs", new.len());
        }
        self.allowed = new;
        self.last_status.clear();
    }

    // ---- anchors ----

    fn set_anchors(&mut self, swarm: &mut Swarm<Behaviour>, list: Vec<(UserId, Vec<Multiaddr>)>) {
        let mut anchors = HashMap::new();
        for (user, addrs) in list {
            let Some(peer) = peer_id_of(&user) else { continue };
            if peer == self.local {
                continue; // our own anchor node: nothing to dial
            }
            let addrs: Vec<Multiaddr> = addrs.into_iter().filter(|a| is_dialable(a)).take(8).collect();
            if addrs.is_empty() {
                continue;
            }
            for a in &addrs {
                self.add_known(swarm, peer, a.clone());
            }
            anchors.insert(peer, addrs);
        }
        self.anchor_relays.retain(|p| anchors.contains_key(p));
        self.anchors = anchors;
        self.dial_anchors(swarm);
    }

    fn dial_anchors(&mut self, swarm: &mut Swarm<Behaviour>) {
        for (peer, addrs) in &self.anchors {
            if !swarm.is_connected(peer) {
                p2p_debug!("dial anchor {peer} {addrs:?}");
                let _ = swarm.dial(DialOpts::peer_id(*peer).addresses(addrs.clone()).build());
            }
        }
    }

    /// Mailbox nodes: the Kademlia closest, plus every anchor (in a small or cut-off
    /// network they may be the only nodes that are always there).
    fn with_anchors(&self, mut peers: Vec<PeerId>, except: Option<PeerId>) -> Vec<PeerId> {
        for p in self.anchors.keys() {
            if Some(*p) != except && !peers.contains(p) {
                peers.push(*p);
            }
        }
        peers
    }

    // ---- peer cache ----

    fn cache_path(&self) -> PathBuf {
        self.cfg.data_dir.join("peers.txt")
    }

    fn load_cache(&mut self, swarm: &mut Swarm<Behaviour>) {
        let Ok(text) = std::fs::read_to_string(self.cache_path()) else { return };
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let (Some(p), Some(a)) = (it.next(), it.next()) else { continue };
            if let (Ok(peer), Ok(addr)) = (p.parse::<PeerId>(), a.parse::<Multiaddr>()) {
                self.add_known(swarm, peer, addr);
            }
        }
        self.cache_dirty = false;
        let mut peers: Vec<PeerId> = self.known.keys().copied().collect();
        peers.shuffle(&mut rand::thread_rng());
        for peer in peers.into_iter().take(20) {
            let addrs: Vec<Multiaddr> = self.known[&peer].iter().cloned().collect();
            let _ = swarm.dial(DialOpts::peer_id(peer).addresses(addrs).build());
        }
    }

    fn save_cache(&mut self) {
        let mut out = String::new();
        for (peer, addrs) in self.known.iter().take(MAX_CACHED_PEERS) {
            for a in addrs.iter().take(8) {
                out.push_str(&format!("{peer} {a}\n"));
            }
        }
        if std::fs::write(self.cache_path(), out).is_ok() {
            self.cache_dirty = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn peer_id_matches_identity_key() {
        let me = Identity::generate();
        let kp = identity::Keypair::ed25519_from_bytes(me.secret_bytes()).unwrap();
        assert_eq!(peer_id_of(&me.id()).unwrap(), kp.public().to_peer_id());
    }

    /// Live: publishes a blinded address record to the real mainline DHT and reads it
    /// back by the key a contact derives from the ID alone (nodes verify the signature).
    /// `cargo test -p roachat-core -- --ignored blinded_record`
    #[tokio::test]
    #[ignore = "network: uses the public mainline DHT"]
    async fn blinded_record_roundtrip_live() {
        let me = Identity::generate();
        let day = day_of(now_secs());
        let value = b"/ip4/203.0.113.7/udp/40000/quic-v1
";
        let key = crate::blind::BlindedKey::new(&me.secret_bytes(), ADDR_LABEL, day);
        let seq = now_secs() as i64;
        let sig = key.sign(&bep44_signable(seq, value));
        let item = mainline::MutableItem::new_signed_unchecked(key.public(), sig, value, seq, None);

        let dht = mainline::Dht::client().unwrap().as_async();
        assert!(dht.bootstrapped().await);
        dht.put_mutable(item, None).await.expect("put");

        let lookup = crate::blind::blinded_public(&me.id().0, ADDR_LABEL, day).unwrap();
        assert_ne!(lookup, me.id().0);
        let got = dht.get_mutable_most_recent(&lookup, None).await.expect("get");
        assert_eq!(got.value(), value);
    }

    #[test]
    fn boot_id_record_verifies() {
        let key = identity::Keypair::generate_ed25519();
        let ip = Ipv4Addr::new(203, 0, 113, 9);
        let v = boot_id_value(&key, ip, 40000, 20_000).unwrap();
        assert_eq!(parse_boot_id(&v, ip, 40000, 20_000), Some(key.public().to_peer_id()));
        // Bound to IP, port and day: a record cannot be replayed for another address.
        assert_eq!(parse_boot_id(&v, Ipv4Addr::new(203, 0, 113, 10), 40000, 20_000), None);
        assert_eq!(parse_boot_id(&v, ip, 40001, 20_000), None);
        assert_eq!(parse_boot_id(&v, ip, 40000, 20_001), None);
        // Another PeerId with the original signature: rejected.
        let mut forged = boot_id_value(&identity::Keypair::generate_ed25519(), ip, 40000, 20_000).unwrap();
        let n = forged[0] as usize;
        let sig_at = 1 + n;
        forged[sig_at..].copy_from_slice(&v[sig_at..]);
        assert_eq!(parse_boot_id(&forged, ip, 40000, 20_000), None);
        assert!(v.len() <= MAX_MAINLINE_VALUE);
    }

    /// Live: publishes an "IP:port → PeerId" record to the public mainline DHT and
    /// resolves it the way a bootstrapping node does.
    /// `cargo test -p roachat-core -- --ignored boot_id_roundtrip`
    #[tokio::test]
    #[ignore = "network: uses the public mainline DHT"]
    async fn boot_id_roundtrip_live() {
        let key = identity::Keypair::generate_ed25519();
        let mut rnd = [0u8; 3];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut rnd);
        let a = SocketAddrV4::new(Ipv4Addr::new(198, 51, rnd[0], rnd[1]), 20_000 + rnd[2] as u16);
        let day = day_of(now_secs());
        let v = boot_id_value(&key, *a.ip(), a.port(), day).unwrap();
        let item = mainline::MutableItem::new(boot_id_slot(*a.ip(), a.port(), day), &v, now_secs() as i64, None);
        let dht = mainline::Dht::client().unwrap().as_async();
        assert!(dht.bootstrapped().await);
        dht.put_mutable(item, None).await.expect("put");
        assert_eq!(resolve_boot_id(&dht, a).await, Some(key.public().to_peer_id()));
    }
}
