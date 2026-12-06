//! The node: ties identity, storage, drops and transports together.

mod group;

use crate::crypto::{pair_keys, PairKeys};
use crate::drops::{drop_id, epoch_of, now_secs, MAX_HISTORY_EPOCHS};
use crate::envelope::{self, Kind, Payload, MAX_BODY, REPLY_ID};
use crate::identity::{Identity, UserId};
use crate::intro::{self, intro_key};
use crate::anchors::{self, Anchor, AnchorKind};
use crate::profile::{self, Profile, CHUNK, MAX_FILE};
use crate::store::{Blocked, Contact, FileInfo, Group, Message, MsgStatus, Store};
use crate::transport::blob::{self, BlobReq, BlobResp};
use crate::transport::{
    self, p2p::P2pConfig, Command, Ctx, Direct, DirectIn, Handle, Incoming, Link, TransportStatus,
};
use anyhow::{anyhow, bail, Result};
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Resend schedule for unacknowledged messages (seconds after the previous attempt).
const RETRY_DELAYS: &[u64] = &[30, 60, 120, 300, 600, 1800, 3600];
/// Stop resending after this long.
const RETRY_MAX_AGE: u64 = 24 * 3600;
/// Don't re-ACK the same message more often than this.
const ACK_COOLDOWN: u64 = 20;
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);
/// At most this many strangers watched at once (they cost a few drops each).
const MAX_PENDING: usize = 256;
/// How long to wait for a peer to take one direct message (a profile or a file piece).
const DIRECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Unfinished incoming files are dropped after this long without a new piece.
const PARTIAL_TTL: u64 = 10 * 60;
/// Automatic resend schedule for files the peer could not take (seconds after a failure).
/// Coming online (a direct connection or any message from them) cuts the wait short.
const FILE_RETRY_DELAYS: &[u64] = &[60, 120, 300, 600, 1800, 3600];
/// Stop resending a file on our own after this long (the user can still resend by hand).
const FILE_RETRY_MAX_AGE: u64 = 3 * 24 * 3600;
/// React to "peer is online" at most this often per peer.
const ONLINE_COOLDOWN: u64 = 30;
/// After start, tell contacts of the last few days that we are online (once).
const PRESENCE_DELAY: Duration = Duration::from_secs(20);
const PRESENCE_MAX: u32 = 64;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeEvent {
    Message { message: Message },
    Status { contact: String, msg_id: String, status: MsgStatus },
    Transport { status: TransportStatus },
    /// Someone not in the contacts wrote to us; they were added under their short ID.
    Contact { contact: Contact },
    /// A contact's profile arrived (name, about, avatar).
    ContactUpdated { contact: Contact },
    /// A contact showed up online (connected to us, or sent us something).
    PeerOnline { contact: String },
    /// How a contact is reachable over P2P changed (files need `direct`).
    PeerLink { contact: String, link: Link },
    /// A group was created, joined or changed (members, name, our membership).
    Group { group: Group },
    /// The anchor server list changed (a contact sent theirs).
    Anchors,
}

/// Options for `Node::start_with`.
#[derive(Clone, Debug, Default)]
pub struct NodeOptions {
    /// A dedicated anchor node (`roachat serve`): P2P only, relays for many clients
    /// and for files, keeps mailboxes.
    pub server: bool,
    /// Listen on this port (also kept for later starts).
    pub p2p_port: Option<u16>,
}

/// An anchor server as the UI shows it.
#[derive(Clone, Debug, Serialize)]
pub struct AnchorView {
    /// The canonical line (`crate::anchors`); with `source`, the key for changes.
    pub line: String,
    pub kind: String,
    /// host:port, or the relay URL.
    pub address: String,
    /// P2P: the node's ID.
    pub peer: Option<String>,
    pub name: String,
    /// "" = added by the user, else the contact who told us about it.
    pub source: String,
    pub enabled: bool,
    /// In use right now (enabled, and within the per-kind limits).
    pub active: bool,
    pub added: u64,
}

/// Whether we tell contacts about our anchors, and use the ones they tell us about.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct AnchorSettings {
    pub share: bool,
    pub accept: bool,
}

/// Re-send our anchor list to a contact at most this often when it has not changed.
const ANCHORS_RESEND: u64 = 24 * 3600;
/// Take a contact's anchor list at most this often.
const ANCHORS_TAKE_EVERY: u64 = 60;
/// Fetching a file parked on an anchor: retry schedule (seconds after a failure).
const BLOB_RETRY_DELAYS: &[u64] = &[30, 60, 120, 300, 900, 1800, 3600];
/// One request to an anchor's file store.
const BLOB_TIMEOUT: Duration = Duration::from_secs(90);
/// Anchors tried when parking a file.
const PARK_TRIES: usize = 3;

/// An incoming file being received piece by piece.
struct Partial {
    file: std::fs::File,
    name: String,
    size: u64,
    total: u32,
    next: u32,
    written: u64,
    ts: u64,
    touched: u64,
}

#[derive(Clone)]
pub struct Node {
    inner: Arc<Inner>,
}

struct Inner {
    identity: Identity,
    store: Mutex<Store>,
    /// Built-in transports, then the anchor ones (replaced as anchors change). Take a
    /// snapshot with `Node::transports` and index into that, never across two snapshots.
    transports: std::sync::RwLock<Arc<Vec<Handle>>>,
    /// To spawn anchor transports after start.
    ctx: Ctx,
    /// Anchor changes are applied one at a time.
    anchor_apply: tokio::sync::Mutex<()>,
    /// What we last told each contact about our anchors: (list hash, when).
    anchors_sent: Mutex<HashMap<UserId, (u64, u64)>>,
    /// When we last took a contact's anchor list.
    anchors_taken: Mutex<HashMap<UserId, u64>>,
    /// Parked files being fetched right now: (chat, msg_id).
    fetching: Mutex<HashSet<(String, String)>>,
    statuses: Mutex<HashMap<String, TransportStatus>>,
    events: broadcast::Sender<NodeEvent>,
    peers: Mutex<HashMap<UserId, Arc<PairKeys>>>,
    /// Watched (receive) drop -> contact.
    drop_index: Mutex<HashMap<String, UserId>>,
    acked: Mutex<HashMap<(UserId, [u8; 16]), u64>>,
    /// Watched intro drops (our own) -> epoch.
    intro_index: Mutex<HashMap<String, u64>>,
    /// Strangers who introduced themselves, watched but not yet contacts -> when seen.
    pending: Mutex<HashMap<UserId, u64>>,
    blocked: Mutex<HashSet<UserId>>,
    /// When this ID came into use on this device (0 = always): contacts may not know it yet.
    id_since: u64,
    data_dir: PathBuf,
    partial: Mutex<HashMap<(UserId, [u8; 16]), Partial>>,
    /// Outgoing files being handed over right now.
    sending: Mutex<HashSet<(UserId, [u8; 16])>>,
    /// When each peer was last seen online (for ONLINE_COOLDOWN).
    online_seen: Mutex<HashMap<UserId, u64>>,
    /// Peers connected over P2P right now, and how.
    links: Mutex<HashMap<UserId, Link>>,
}

impl Node {
    /// Opens (or creates) the profile in `data_dir` and starts all transports.
    /// Must be called inside a Tokio runtime.
    pub async fn start(data_dir: &Path) -> Result<Node> {
        Self::start_with(data_dir, NodeOptions::default()).await
    }

    /// `start` with options (a dedicated anchor node, a fixed port).
    pub async fn start_with(data_dir: &Path, opts: NodeOptions) -> Result<Node> {
        // Both ring and aws-lc end up linked; pick aws-lc (has post-quantum key exchange) for WebSocket TLS.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        std::fs::create_dir_all(data_dir)?;
        let store = Store::open(&data_dir.join("roachat.db"))?;
        let identity = store.load_or_create_identity()?;
        let last_seen = store.get_u64("last_seen")?;
        let id_since = store.get_u64("id_since")?.unwrap_or(0);
        let blocked: HashSet<UserId> = store
            .blocked()?
            .iter()
            .filter_map(|b| UserId::parse(&b.id).ok())
            .collect();

        if let Some(p) = opts.p2p_port {
            store.set_u64("p2p_port", p as u64)?;
        }
        // Persistent P2P port, so cached addresses and UPnP mappings stay valid.
        let p2p_port = match store.get_u64("p2p_port")? {
            Some(p) => p as u16,
            None => {
                let p = 20000 + (OsRng.next_u32() % 40000) as u16;
                store.set_u64("p2p_port", p as u64)?;
                p
            }
        };

        let (in_tx, in_rx) = mpsc::channel(1024);
        let (st_tx, st_rx) = mpsc::channel(256);
        let (dir_tx, dir_rx) = mpsc::channel(256);
        let (link_tx, link_rx) = mpsc::channel(256);
        // Files cut off by the last shutdown: try them again soon after start.
        store.fail_interrupted_files(now_secs() + PRESENCE_DELAY.as_secs())?;
        let ctx = Ctx {
            incoming: in_tx,
            status: st_tx,
            direct: dir_tx,
            peer_link: link_tx,
        };
        // An anchor node's policy; a bad server.conf stops it (never runs half-configured).
        let server = if opts.server { Some(transport::server::load(data_dir)?) } else { None };
        // A closed one stays out of public discovery: only its own clients use it.
        let public = !server.as_ref().is_some_and(|s| s.closed);
        let p2p_cfg = P2pConfig {
            secret: identity.secret_bytes(),
            port: p2p_port,
            data_dir: data_dir.to_path_buf(),
            mdns: public,
            mainline: public,
            server,
        };
        let transports = if opts.server {
            // An anchor node serves the P2P network only.
            vec![transport::p2p::spawn(p2p_cfg, ctx.clone())]
        } else {
            transport::default_transports(&ctx, p2p_cfg)
        };
        let statuses = transports
            .iter()
            .map(|h| {
                (
                    h.name.clone(),
                    TransportStatus {
                        name: h.name.clone(),
                        kind: h.kind.clone(),
                        up: false,
                        detail: "starting".into(),
                        last_ok: None,
                    },
                )
            })
            .collect();
        let (events, _) = broadcast::channel(1024);

        let node = Node {
            inner: Arc::new(Inner {
                identity,
                store: Mutex::new(store),
                transports: std::sync::RwLock::new(Arc::new(transports)),
                ctx,
                anchor_apply: tokio::sync::Mutex::new(()),
                anchors_sent: Mutex::new(HashMap::new()),
                anchors_taken: Mutex::new(HashMap::new()),
                fetching: Mutex::new(HashSet::new()),
                statuses: Mutex::new(statuses),
                events,
                peers: Mutex::new(HashMap::new()),
                drop_index: Mutex::new(HashMap::new()),
                acked: Mutex::new(HashMap::new()),
                intro_index: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                blocked: Mutex::new(blocked),
                id_since,
                data_dir: data_dir.to_path_buf(),
                partial: Mutex::new(HashMap::new()),
                sending: Mutex::new(HashSet::new()),
                online_seen: Mutex::new(HashMap::new()),
                links: Mutex::new(HashMap::new()),
            }),
        };

        for c in node.contacts()? {
            let id = UserId::parse(&c.id)?;
            let keys = pair_keys(&node.inner.identity, &id)?;
            node.inner.peers.lock().unwrap().insert(id, Arc::new(keys));
        }
        let group_peers: Vec<UserId> = node
            .inner
            .store
            .lock()
            .unwrap()
            .group_peers()?
            .iter()
            .filter_map(|m| UserId::parse(m).ok())
            .collect();
        node.add_group_peers(&group_peers);
        // Catch up on what arrived while we were offline (store-and-forward transports).
        let history_from = last_seen.map(|t| epoch_of(t).saturating_sub(1));
        node.refresh_watch(history_from).await;

        tokio::spawn(node.clone().incoming_loop(in_rx));
        tokio::spawn(node.clone().status_loop(st_rx));
        tokio::spawn(node.clone().direct_loop(dir_rx));
        tokio::spawn(node.clone().tick_loop());
        tokio::spawn(node.clone().peer_link_loop(link_rx));
        tokio::spawn(node.clone().announce_presence());
        // Anchors in the background: resolving their names may take a few seconds.
        // Started relays and brokers get the watch list (and the last day) when ready.
        let n = node.clone();
        tokio::spawn(async move { n.apply_anchors_inner(true).await });
        Ok(node)
    }

    pub fn id(&self) -> UserId {
        self.inner.identity.id()
    }

    /// The P2P port this node listens on (QUIC and TCP).
    pub fn p2p_port(&self) -> Option<u16> {
        self.inner.store.lock().unwrap().get_u64("p2p_port").ok().flatten().map(|p| p as u16)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NodeEvent> {
        self.inner.events.subscribe()
    }

    pub fn contacts(&self) -> Result<Vec<Contact>> {
        self.inner.store.lock().unwrap().contacts()
    }

    /// Finds a contact by exact ID or by name (case-insensitive).
    pub fn find_contact(&self, query: &str) -> Result<Contact> {
        let q = query.trim();
        let contacts = self.contacts()?;
        if let Ok(id) = UserId::parse(q) {
            let s = id.to_string();
            if let Some(c) = contacts.iter().find(|c| c.id == s) {
                return Ok(c.clone());
            }
        }
        contacts
            .into_iter()
            .find(|c| c.name.eq_ignore_ascii_case(q) || c.name.to_lowercase() == q.to_lowercase())
            .ok_or_else(|| anyhow!("contact not found: {q}"))
    }

    pub async fn add_contact(&self, id: &str, name: &str) -> Result<Contact> {
        let uid = UserId::parse(id)?;
        let name = name.trim();
        if name.is_empty() {
            bail!("name is empty");
        }
        if name.chars().count() > 64 {
            bail!("name is too long");
        }
        let keys = pair_keys(&self.inner.identity, &uid)?;
        let id = uid.to_string();
        let (contact, is_new) = {
            let store = self.inner.store.lock().unwrap();
            let is_new = store.contact(&id)?.is_none();
            // Adding someone back means you want to hear from them again.
            store.unblock(&id)?;
            (store.upsert_contact(&id, name, true, now_secs())?, is_new)
        };
        self.inner.blocked.lock().unwrap().remove(&uid);
        self.inner.pending.lock().unwrap().remove(&uid);
        self.inner.peers.lock().unwrap().insert(uid, Arc::new(keys));
        if is_new {
            // The peer may have written before we added them: look back 24 h.
            self.refresh_watch(Some(0)).await;
            self.fetch_profile_later(uid);
        }
        Ok(contact)
    }

    /// Gives a contact a name of the user's choosing (it wins over their profile name).
    /// An empty name hands the name back to their profile: it is fetched again now,
    /// or when they next come online, and kept in sync from then on.
    pub fn rename_contact(&self, id: &str, name: &str) -> Result<Contact> {
        let uid = UserId::parse(id)?;
        let name = name.trim();
        if name.chars().count() > 64 {
            bail!("name is too long");
        }
        let id = uid.to_string();
        let contact = {
            let store = self.inner.store.lock().unwrap();
            if store.contact(&id)?.is_none() {
                bail!("unknown contact");
            }
            if name.is_empty() {
                store.upsert_contact(&id, &uid.short(), false, now_secs())?;
                store.mark_profile_stale(&id)?;
                store.contact(&id)?.ok_or_else(|| anyhow!("unknown contact"))?
            } else {
                store.upsert_contact(&id, name, true, now_secs())?
            }
        };
        if name.is_empty() {
            // Seen online again from now on, so the next sighting asks for the profile.
            self.inner.online_seen.lock().unwrap().remove(&uid);
            self.fetch_profile_later(uid);
        }
        Ok(contact)
    }

    /// Removes the contact and the conversation. If they write again they show up as new.
    pub async fn delete_contact(&self, id: &str) -> Result<()> {
        let uid = UserId::parse(id)?;
        self.inner.store.lock().unwrap().delete_contact(&uid.to_string(), now_secs())?;
        self.forget_peer(uid).await;
        Ok(())
    }

    /// A chat's canonical id: a contact's ID, or a group's `grp-…` id.
    fn chat_key(chat: &str) -> Result<String> {
        if crate::group::parse_chat(chat).is_some() {
            return Ok(chat.to_string());
        }
        Ok(UserId::parse(chat)?.to_string())
    }

    /// Deletes the conversation (and received files) but keeps the contact or group.
    pub fn clear_chat(&self, id: &str) -> Result<()> {
        let id = Self::chat_key(id)?;
        self.inner.store.lock().unwrap().clear_chat(&id, now_secs())?;
        let _ = std::fs::remove_dir_all(self.files_dir(&id));
        Ok(())
    }

    /// Deletes the contact and conversation and ignores everything they send from now on.
    pub async fn block_contact(&self, id: &str) -> Result<()> {
        let uid = UserId::parse(id)?;
        let id = uid.to_string();
        {
            let store = self.inner.store.lock().unwrap();
            let name = store.contact(&id)?.map(|c| c.name).unwrap_or_else(|| uid.short());
            store.block(&id, &name, now_secs())?;
            store.delete_contact(&id, now_secs())?;
        }
        self.inner.blocked.lock().unwrap().insert(uid);
        self.forget_peer(uid).await;
        Ok(())
    }

    pub fn unblock(&self, id: &str) -> Result<()> {
        let uid = UserId::parse(id)?;
        self.inner.store.lock().unwrap().unblock(&uid.to_string())?;
        self.inner.blocked.lock().unwrap().remove(&uid);
        Ok(())
    }

    pub fn blocked(&self) -> Result<Vec<Blocked>> {
        self.inner.store.lock().unwrap().blocked()
    }

    async fn forget_peer(&self, uid: UserId) {
        // What they told us about servers goes with them.
        let dropped = self
            .inner
            .store
            .lock()
            .unwrap()
            .delete_contact_anchors(&uid.to_string())
            .unwrap_or(false);
        if dropped {
            self.apply_anchors_inner(false).await;
            let _ = self.inner.events.send(NodeEvent::Anchors);
        }
        // Still a group member (and not blocked): keep the channel for the group.
        let in_group = !self.inner.blocked.lock().unwrap().contains(&uid)
            && self.inner.store.lock().unwrap().shares_group(&uid.to_string()).unwrap_or(false);
        if !in_group {
            self.inner.peers.lock().unwrap().remove(&uid);
        }
        self.inner.pending.lock().unwrap().remove(&uid);
        self.inner.partial.lock().unwrap().retain(|(from, _), _| *from != uid);
        let _ = std::fs::remove_dir_all(self.files_dir(&uid.to_string()));
        self.refresh_watch(None).await;
    }

    /// Replaces this profile's ID with a brand-new one, keeping contacts and history.
    /// Contacts will see messages from a new ID. Restart the node afterwards.
    pub fn change_id(&self) -> Result<UserId> {
        let identity = Identity::generate();
        let id = identity.id();
        self.inner.store.lock().unwrap().set_identity(&identity, now_secs())?;
        Ok(id)
    }

    // ---- own profile ----

    pub fn my_profile(&self) -> Result<Profile> {
        let store = self.inner.store.lock().unwrap();
        let text = |k: &str| -> Result<String> {
            Ok(store.get_meta(k)?.map(|v| String::from_utf8_lossy(&v).into_owned()).unwrap_or_default())
        };
        Ok(Profile {
            name: text("profile_name")?,
            info: text("profile_info")?,
            avatar: store
                .get_meta("profile_avatar")?
                .map(|a| profile::data_url(&a))
                .unwrap_or_default(),
        })
    }

    /// `avatar`: a `data:` URL of a small image, or empty to remove it.
    pub fn set_profile(&self, name: &str, info: &str, avatar: &str) -> Result<Profile> {
        let (name, info) = profile::check_text(name, info)?;
        let avatar = if avatar.trim().is_empty() {
            None
        } else {
            let b = profile::parse_data_url(avatar).ok_or_else(|| anyhow!("bad avatar data"))?;
            profile::check_avatar(&b)?;
            Some(b)
        };
        {
            let store = self.inner.store.lock().unwrap();
            store.set_meta("profile_name", name.as_bytes())?;
            store.set_meta("profile_info", info.as_bytes())?;
            match &avatar {
                Some(b) => store.set_meta("profile_avatar", b)?,
                None => store.delete_meta("profile_avatar")?,
            }
        }
        self.my_profile()
    }

    /// Asks a contact for their profile, peer to peer. Ok(false): they are not reachable
    /// directly right now. The answer arrives later as `NodeEvent::ContactUpdated`.
    pub async fn request_profile(&self, id: &str) -> Result<bool> {
        let uid = UserId::parse(id)?;
        if self.inner.store.lock().unwrap().contact(&uid.to_string())?.is_none() {
            bail!("unknown contact");
        }
        Ok(self.direct(uid, Direct::ProfileGet).await)
    }

    /// Fetch a new contact's profile in the background (best effort).
    fn fetch_profile_later(&self, uid: UserId) {
        let node = self.clone();
        tokio::spawn(async move {
            let _ = node.direct(uid, Direct::ProfileGet).await;
        });
    }

    /// Sends one direct message over P2P. True if the peer took it.
    async fn direct(&self, to: UserId, msg: Direct) -> bool {
        let ts = self.transports();
        let Some(t) = ts.iter().find(|t| t.kind == "p2p") else {
            return false;
        };
        let (tx, rx) = oneshot::channel();
        if t.tx.send(Command::Direct { to, msg, done: tx }).await.is_err() {
            return false;
        }
        matches!(tokio::time::timeout(DIRECT_TIMEOUT, rx).await, Ok(Ok(true)))
    }

    // ---- anchor servers (crate::anchors) ----

    /// The transports now (built-in and anchor ones). Indices are valid within one snapshot.
    fn transports(&self) -> Arc<Vec<Handle>> {
        self.inner.transports.read().unwrap().clone()
    }

    pub fn anchor_settings(&self) -> AnchorSettings {
        let store = self.inner.store.lock().unwrap();
        AnchorSettings {
            share: !matches!(store.get_meta("anchors_no_share"), Ok(Some(_))),
            accept: !matches!(store.get_meta("anchors_no_accept"), Ok(Some(_))),
        }
    }

    pub async fn set_anchor_settings(&self, share: bool, accept: bool) -> Result<AnchorSettings> {
        {
            let store = self.inner.store.lock().unwrap();
            for (key, off) in [("anchors_no_share", !share), ("anchors_no_accept", !accept)] {
                if off {
                    store.set_meta(key, b"1")?;
                } else {
                    store.delete_meta(key)?;
                }
            }
        }
        self.apply_anchors_inner(true).await;
        Ok(self.anchor_settings())
    }

    /// Enabled anchors that are used: own ones first, then (if accepted) those from
    /// contacts, newest first; duplicates dropped; at most `ACTIVE_*` of each kind.
    fn active_anchors(&self) -> Vec<Anchor> {
        let accept = self.anchor_settings().accept;
        let rows = self.inner.store.lock().unwrap().anchors().unwrap_or_default();
        let mut out: Vec<Anchor> = Vec::new();
        for r in rows {
            if !r.enabled || (!r.source.is_empty() && !accept) {
                continue;
            }
            let Ok(a) = Anchor::parse(&r.line) else { continue };
            if out.contains(&a) {
                continue;
            }
            let cap = match a.kind {
                AnchorKind::P2p => anchors::ACTIVE_P2P,
                AnchorKind::Nostr => anchors::ACTIVE_NOSTR,
                AnchorKind::Mqtt => anchors::ACTIVE_MQTT,
            };
            if out.iter().filter(|x| x.kind == a.kind).count() < cap {
                out.push(a);
            }
        }
        out
    }

    pub fn anchors(&self) -> Result<Vec<AnchorView>> {
        let active = self.active_anchors();
        let accept = self.anchor_settings().accept;
        let rows = self.inner.store.lock().unwrap().anchors()?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let a = Anchor::parse(&r.line).ok()?;
                let address = match a.kind {
                    AnchorKind::Nostr => a.url(),
                    _ => a.line().split('@').next_back().unwrap_or_default().trim_start_matches("mqtt:").to_string(),
                };
                // The same server from several sources: each enabled row shows it in use.
                let is_active = r.enabled && (r.source.is_empty() || accept) && active.contains(&a);
                Some(AnchorView {
                    kind: a.kind.as_str().into(),
                    address,
                    peer: a.peer.clone(),
                    line: r.line,
                    name: r.name,
                    source: r.source,
                    enabled: r.enabled,
                    active: is_active,
                    added: r.added,
                })
            })
            .collect())
    }

    /// Checks a pasted text or a `roachat://servers` link without adding anything
    /// (the UI shows it and asks first).
    pub fn preview_anchors(&self, text: &str) -> Result<anchors::Batch> {
        anchors::parse_batch(text)
    }

    /// Adds the servers from a pasted text or link as the user's own.
    pub async fn add_anchors(&self, text: &str) -> Result<Vec<AnchorView>> {
        let batch = anchors::parse_batch(text)?;
        let now = now_secs();
        {
            let store = self.inner.store.lock().unwrap();
            for a in &batch.servers {
                if a.peer_id() == Some(self.id()) {
                    bail!("this is your own ID, not a server's");
                }
                if !store.add_own_anchor(&a.line(), &batch.label, now, anchors::MAX_OWN)? {
                    bail!("too many servers (at most {})", anchors::MAX_OWN);
                }
            }
        }
        self.anchors_changed().await;
        self.anchors()
    }

    pub async fn remove_anchor(&self, line: &str, source: &str) -> Result<()> {
        self.inner.store.lock().unwrap().remove_anchor(line, source)?;
        self.anchors_changed().await;
        Ok(())
    }

    pub async fn set_anchor_enabled(&self, line: &str, source: &str, enabled: bool) -> Result<()> {
        self.inner.store.lock().unwrap().set_anchor_enabled(line, source, enabled)?;
        self.anchors_changed().await;
        Ok(())
    }

    /// A link for these own servers (all own enabled ones if `lines` is empty).
    pub fn anchor_link(&self, lines: &[String]) -> Result<String> {
        let rows = self.inner.store.lock().unwrap().anchors()?;
        let own: Vec<_> = rows
            .iter()
            .filter(|r| r.source.is_empty() && (if lines.is_empty() { r.enabled } else { lines.contains(&r.line) }))
            .collect();
        let servers: Vec<Anchor> = own.iter().filter_map(|r| Anchor::parse(&r.line).ok()).collect();
        if servers.is_empty() {
            bail!("no servers to share");
        }
        let label = if own.len() == 1 { own[0].name.as_str() } else { "" };
        Ok(anchors::link(&servers, label))
    }

    /// Our own list changed: use it, and tell the contacts connected right now.
    async fn anchors_changed(&self) {
        self.apply_anchors_inner(true).await;
        let online: Vec<UserId> = self.inner.links.lock().unwrap().keys().copied().collect();
        for peer in online {
            if matches!(self.inner.store.lock().unwrap().contact(&peer.to_string()), Ok(Some(_))) {
                self.share_anchors_later(peer);
            }
        }
    }

    /// Hands the active anchors to the transports: P2P nodes to the P2P transport,
    /// relays and brokers as transports of their own (started or stopped as needed).
    /// `refresh`: re-send the watch lists if a transport was started.
    async fn apply_anchors_inner(&self, refresh: bool) {
        let _guard = self.inner.anchor_apply.lock().await;
        let active = self.active_anchors();
        let mut p2p = Vec::new();
        for a in active.iter().filter(|a| a.kind == AnchorKind::P2p) {
            if let Some(uid) = a.peer_id() {
                let addrs = anchor_addrs(a).await;
                if !addrs.is_empty() {
                    p2p.push((uid, addrs));
                }
            }
        }
        let ts = self.transports();
        if let Some(t) = ts.iter().find(|t| t.kind == "p2p") {
            let _ = t.tx.send(Command::Anchors(p2p)).await;
        }
        // Relays and brokers: keep the running ones still wanted, start the new ones.
        let wanted: Vec<(String, &Anchor)> = active
            .iter()
            .filter_map(|a| match a.kind {
                AnchorKind::Nostr => Some((format!("nostr:{}", a.url().trim_start_matches("wss://")), a)),
                AnchorKind::Mqtt => Some((format!("mqtt:{}", a.host), a)),
                AnchorKind::P2p => None,
            })
            .collect();
        let is_anchor = |k: &str| k == transport::ANCHOR_NOSTR || k == transport::ANCHOR_MQTT;
        let mut list: Vec<Handle> = ts
            .iter()
            .filter(|t| !is_anchor(&t.kind) || wanted.iter().any(|(n, _)| *n == t.name))
            .cloned()
            .collect();
        let mut started = false;
        for (name, a) in wanted {
            // Already running (as an anchor, or as one of the built-in public services).
            if list.iter().any(|t| t.name == name) {
                continue;
            }
            if let Some(h) = transport::spawn_anchor(a, &self.inner.ctx) {
                self.inner.statuses.lock().unwrap().insert(
                    h.name.clone(),
                    TransportStatus {
                        name: h.name.clone(),
                        kind: h.kind.clone(),
                        up: false,
                        detail: "starting".into(),
                        last_ok: None,
                    },
                );
                list.push(h);
                started = true;
            }
        }
        {
            let mut statuses = self.inner.statuses.lock().unwrap();
            for t in ts.iter().filter(|t| !list.iter().any(|x| x.name == t.name)) {
                statuses.remove(&t.name);
            }
        }
        // Dropping the last handle of a removed transport closes its channel: it stops.
        *self.inner.transports.write().unwrap() = Arc::new(list);
        if refresh && started {
            // New relays and brokers need the watch list, and may hold the last day's messages.
            self.refresh_watch(Some(0)).await;
        }
    }

    /// Tells a contact about our own anchors, if the list changed since we last did
    /// (or a day went by).
    fn share_anchors_later(&self, peer: UserId) {
        if !self.anchor_settings().share {
            return;
        }
        let list: Vec<String> = self
            .inner
            .store
            .lock()
            .unwrap()
            .anchors()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.source.is_empty() && r.enabled)
            .map(|r| r.line)
            .take(anchors::MAX_SHARE)
            .collect();
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            list.hash(&mut h);
            h.finish()
        };
        let now = now_secs();
        {
            let mut sent = self.inner.anchors_sent.lock().unwrap();
            match sent.get(&peer) {
                Some((h, t)) if *h == hash && now.saturating_sub(*t) < ANCHORS_RESEND => return,
                // Nothing to tell, and nothing told before.
                None if list.is_empty() => return,
                _ => {}
            }
            sent.insert(peer, (hash, now));
        }
        let node = self.clone();
        tokio::spawn(async move {
            if !node.direct(peer, Direct::Anchors { list }).await {
                node.inner.anchors_sent.lock().unwrap().remove(&peer);
            }
        });
    }

    /// A contact's anchor list arrived.
    fn take_anchors(&self, from: UserId, list: &[String]) -> Result<()> {
        if !self.anchor_settings().accept {
            return Ok(());
        }
        let now = now_secs();
        {
            let mut taken = self.inner.anchors_taken.lock().unwrap();
            if taken.get(&from).is_some_and(|t| now.saturating_sub(*t) < ANCHORS_TAKE_EVERY) {
                return Ok(());
            }
            taken.insert(from, now);
        }
        let mut lines: Vec<String> = Vec::new();
        for l in list.iter().take(anchors::MAX_FROM_CONTACT * 2) {
            if l.len() > anchors::MAX_LINE {
                continue;
            }
            let Ok(a) = Anchor::parse(l) else { continue };
            let line = a.line();
            if !lines.contains(&line) {
                lines.push(line);
            }
            if lines.len() >= anchors::MAX_FROM_CONTACT {
                break;
            }
        }
        let changed = self.inner.store.lock().unwrap().replace_contact_anchors(
            &from.to_string(),
            &lines,
            now,
            anchors::MAX_FROM_CONTACTS,
        )?;
        if changed {
            let node = self.clone();
            tokio::spawn(async move {
                node.apply_anchors_inner(true).await;
                let _ = node.inner.events.send(NodeEvent::Anchors);
            });
        }
        Ok(())
    }

    // ---- files parked on anchor nodes (transport::blob) ----

    /// One request to an anchor node's file store.
    async fn blob_call(&self, to: UserId, addrs: Vec<libp2p::Multiaddr>, req: BlobReq) -> Option<BlobResp> {
        let ts = self.transports();
        let t = ts.iter().find(|t| t.kind == "p2p")?;
        let (tx, rx) = oneshot::channel();
        t.tx.send(Command::Blob { to, addrs, req, done: tx }).await.ok()?;
        tokio::time::timeout(BLOB_TIMEOUT, rx).await.ok()?.ok()?
    }

    /// Encrypts the file with a fresh key, uploads it to one of our anchor nodes for
    /// `peer`, and tells them where it is and the key (in an end-to-end envelope).
    /// True once both are done.
    async fn park_file(
        &self,
        peer: UserId,
        msg_id: [u8; 16],
        ts: u64,
        name: &str,
        data: &[u8],
        group: Option<[u8; crate::group::GID]>,
    ) -> bool {
        let anchors: Vec<Anchor> = self
            .active_anchors()
            .into_iter()
            .filter(|a| a.kind == AnchorKind::P2p && a.peer_id().is_some_and(|p| p != peer))
            .take(PARK_TRIES)
            .collect();
        let size = data.len() as u64;
        let total = blob::chunks(size);
        'anchor: for a in anchors {
            let Some(server) = a.peer_id() else { continue };
            let addrs = anchor_addrs(&a).await;
            if addrs.is_empty() {
                continue;
            }
            let mut id = [0u8; 16];
            let mut key = [0u8; 32];
            OsRng.fill_bytes(&mut id);
            OsRng.fill_bytes(&mut key);
            for index in 0..total {
                let start = index as usize * CHUNK;
                let plain = &data[start.min(data.len())..(start + CHUNK).min(data.len())];
                let sealed = blob::seal_chunk(&key, &id, index, index + 1 == total, plain);
                let req = BlobReq::Put { id: id.to_vec(), recipient: peer.0.to_vec(), size, index, data: sealed };
                match self.blob_call(server, addrs.clone(), req).await {
                    Some(BlobResp::Ok) => {}
                    other => {
                        eprintln!("[roachat] parking a file on {}: {other:?}", a.host);
                        continue 'anchor;
                    }
                }
            }
            let notice = blob::Notice { blob: id, key, size, group, anchor: a.line(), name: name.to_string() };
            let Ok(body) = notice.encode() else { return false };
            let p = Payload { kind: Kind::FileNotice, msg_id, ts, body };
            return self.transmit(peer, &p).await;
        }
        false
    }

    /// A contact (or group member) parked a file for us on an anchor node.
    fn on_file_notice(&self, peer: UserId, p: &Payload) -> Result<()> {
        let Ok(n) = blob::Notice::decode(&p.body) else { return Ok(()) };
        if !Anchor::parse(&n.anchor).is_ok_and(|a| a.kind == AnchorKind::P2p) {
            return Ok(());
        }
        let sender = peer.to_string();
        // Files only from contacts, and in groups from members (as peer to peer).
        let chat = match &n.group {
            Some(g) => {
                if !self.group_file_allowed(g, peer) {
                    return Ok(());
                }
                crate::group::chat_id(g)
            }
            None => {
                if self.inner.store.lock().unwrap().contact(&sender)?.is_none() {
                    return Ok(());
                }
                sender.clone()
            }
        };
        let msg_hex = hex::encode(p.msg_id);
        let known = {
            let store = self.inner.store.lock().unwrap();
            store.has_message(&chat, &msg_hex, false)?
                || store.was_deleted(&chat, &msg_hex)?
                || !store.add_blob_inbox(&chat, &msg_hex, &sender, &p.body, p.ts, now_secs())?
        };
        if known {
            // Already have it (or are fetching it): just confirm again.
            if self.inner.store.lock().unwrap().has_message(&chat, &msg_hex, false)? {
                self.ack(peer, p.msg_id);
            }
            return Ok(());
        }
        self.process_blob_inbox(now_secs());
        Ok(())
    }

    /// Starts fetching the parked files whose time has come.
    fn process_blob_inbox(&self, now: u64) {
        let due = self.inner.store.lock().unwrap().due_blob_inbox(now, blob::TTL_SECS).unwrap_or_default();
        for r in due {
            if !self.inner.fetching.lock().unwrap().insert((r.chat.clone(), r.msg_id.clone())) {
                continue;
            }
            let node = self.clone();
            tokio::spawn(async move {
                let result = node.fetch_parked(&r).await;
                {
                    let store = node.inner.store.lock().unwrap();
                    match &result {
                        Ok(_) => {
                            let _ = store.remove_blob_inbox(&r.chat, &r.msg_id);
                        }
                        Err(e) => {
                            eprintln!("[roachat] fetching a parked file: {e:#}");
                            let delay = BLOB_RETRY_DELAYS[(r.attempts as usize).min(BLOB_RETRY_DELAYS.len() - 1)];
                            let _ = store.retry_blob_inbox(&r.chat, &r.msg_id, r.attempts + 1, now_secs() + delay);
                        }
                    }
                }
                node.inner.fetching.lock().unwrap().remove(&(r.chat.clone(), r.msg_id.clone()));
            });
        }
    }

    /// Downloads and decrypts one parked file. Ok(()) when finished with it (stored,
    /// or given up for good: gone from the anchor, tampered with, a program); Err to retry.
    async fn fetch_parked(&self, r: &crate::store::BlobInbox) -> Result<()> {
        let n = blob::Notice::decode(&r.notice)?;
        let a = Anchor::parse(&n.anchor)?;
        let server = a.peer_id().ok_or_else(|| anyhow!("no anchor ID"))?;
        let from = UserId::parse(&r.sender)?;
        let mid: [u8; 16] = hex::decode(&r.msg_id)?.try_into().map_err(|_| anyhow!("bad id"))?;
        let addrs = anchor_addrs(&a).await;
        if addrs.is_empty() {
            bail!("anchor {} not found", a.host);
        }
        let done = |node: &Node| {
            let node = node.clone();
            let addrs = addrs.clone();
            async move {
                let _ = node.blob_call(server, addrs, BlobReq::Done { id: n.blob.to_vec() }).await;
            }
        };
        if self.inner.store.lock().unwrap().has_message(&r.chat, &r.msg_id, false)? {
            done(self).await;
            self.ack(from, mid);
            return Ok(());
        }
        let name = profile::clean_file_name(&n.name);
        let total = blob::chunks(n.size);
        let final_path = self.file_path(&r.chat, &r.msg_id, false);
        let part_path = final_path.with_extension("bpart");
        std::fs::create_dir_all(self.files_dir(&r.chat))?;
        let mut f = std::fs::File::create(&part_path)?;
        let mut written = 0u64;
        for index in 0..total {
            let req = BlobReq::Get { id: n.blob.to_vec(), index };
            let data = match self.blob_call(server, addrs.clone(), req).await {
                Some(BlobResp::Chunk { data }) => data,
                Some(BlobResp::Missing) => {
                    // Expired, or fetched from another device of ours: nothing to wait for.
                    drop(f);
                    let _ = std::fs::remove_file(&part_path);
                    return Ok(());
                }
                other => {
                    drop(f);
                    let _ = std::fs::remove_file(&part_path);
                    bail!("anchor {}: {other:?}", a.host);
                }
            };
            let plain = match blob::open_chunk(&n.key, &n.blob, index, index + 1 == total, &data) {
                Ok(p) => p,
                Err(e) => {
                    // The anchor changed it: it will not get better.
                    eprintln!("[roachat] parked file from {}: {e}", a.host);
                    drop(f);
                    let _ = std::fs::remove_file(&part_path);
                    return Ok(());
                }
            };
            if index == 0 && profile::is_executable(&name, &plain[..plain.len().min(16)]) {
                drop(f);
                let _ = std::fs::remove_file(&part_path);
                done(self).await;
                return Ok(());
            }
            f.write_all(&plain)?;
            written += plain.len() as u64;
        }
        f.sync_all().ok();
        drop(f);
        if written != n.size {
            let _ = std::fs::remove_file(&part_path);
            return Ok(());
        }
        std::fs::rename(&part_path, &final_path)?;
        let now = now_secs();
        let file = FileInfo { name, size: n.size };
        let sender = n.group.map(|_| r.sender.clone());
        let inserted = self.inner.store.lock().unwrap().insert_incoming(
            &r.chat,
            &r.msg_id,
            "",
            r.ts,
            now,
            Some(&file),
            sender.as_deref(),
        )?;
        if inserted {
            let _ = self.inner.events.send(NodeEvent::Message {
                message: Message {
                    contact: r.chat.clone(),
                    msg_id: r.msg_id.clone(),
                    outgoing: false,
                    body: String::new(),
                    ts: r.ts,
                    local_ts: now,
                    status: MsgStatus::Received,
                    file: Some(file),
                    sender,
                    reply_to: None,
                },
            });
        }
        done(self).await;
        self.ack(from, mid);
        Ok(())
    }

    // ---- files ----

    fn files_dir(&self, contact: &str) -> PathBuf {
        self.inner.data_dir.join("files").join(contact)
    }

    fn file_path(&self, contact: &str, msg_id: &str, outgoing: bool) -> PathBuf {
        self.files_dir(contact)
            .join(format!("{msg_id}.{}", if outgoing { "out" } else { "in" }))
    }

    /// Sends a file (not a program) peer to peer. The message shows up at once as pending;
    /// it becomes delivered when the peer has every piece, or failed if they are not reachable.
    pub async fn send_file(&self, contact: &str, name: &str, data: Vec<u8>) -> Result<Message> {
        if crate::group::parse_chat(contact).is_some() {
            return self.send_group_file(contact, name, data).await;
        }
        let peer = UserId::parse(contact)?;
        let contact_s = peer.to_string();
        if self.inner.store.lock().unwrap().contact(&contact_s)?.is_none() {
            bail!("unknown contact");
        }
        let name = profile::clean_file_name(name);
        if data.len() as u64 > MAX_FILE {
            bail!("file is too big (max {} MB)", MAX_FILE / 1024 / 1024);
        }
        if profile::is_executable(&name, &data[..data.len().min(16)]) {
            bail!("programs and scripts cannot be sent");
        }
        let mut msg_id = [0u8; 16];
        OsRng.fill_bytes(&mut msg_id);
        let msg_hex = hex::encode(msg_id);
        let ts = now_secs();
        let path = self.file_path(&contact_s, &msg_hex, true);
        std::fs::create_dir_all(self.files_dir(&contact_s))?;
        std::fs::write(&path, &data)?;
        let file = FileInfo {
            name: name.clone(),
            size: data.len() as u64,
        };
        self.inner
            .store
            .lock()
            .unwrap()
            .insert_outgoing(&contact_s, &msg_hex, "", ts, 0, Some(&file))?;
        let message = Message {
            contact: contact_s,
            msg_id: msg_hex,
            outgoing: true,
            body: String::new(),
            ts,
            local_ts: ts,
            status: MsgStatus::Pending,
            file: Some(file),
            sender: None,
            reply_to: None,
        };
        let _ = self.inner.events.send(NodeEvent::Message {
            message: message.clone(),
        });
        let node = self.clone();
        tokio::spawn(async move { node.transfer_file(peer, msg_id, ts, name, Arc::new(data), 0, None).await });
        Ok(message)
    }

    /// Tries again to send a file that failed.
    pub async fn resend_file(&self, contact: &str, msg_id: &str) -> Result<()> {
        if crate::group::parse_chat(contact).is_some() {
            return self.resend_group_file(contact, msg_id);
        }
        let peer = UserId::parse(contact)?;
        let contact_s = peer.to_string();
        let m = self
            .inner
            .store
            .lock()
            .unwrap()
            .message(&contact_s, msg_id, true)?
            .ok_or_else(|| anyhow!("no such message"))?;
        let Some(file) = m.file else { bail!("not a file") };
        if m.status != MsgStatus::Failed {
            return Ok(());
        }
        self.start_file_resend(peer, msg_id, m.ts, file.name, 0)
    }

    /// Reads a sent file back from disk and hands it over again in the background.
    fn start_file_resend(&self, peer: UserId, msg_id: &str, ts: u64, name: String, attempts: u32) -> Result<()> {
        let contact_s = peer.to_string();
        let data = std::fs::read(self.file_path(&contact_s, msg_id, true))
            .map_err(|_| anyhow!("the file is no longer on this device"))?;
        let id: [u8; 16] = hex::decode(msg_id)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| anyhow!("bad message id"))?;
        if self.inner.sending.lock().unwrap().contains(&(peer, id)) {
            return Ok(());
        }
        self.set_file_status(&contact_s, msg_id, MsgStatus::Pending);
        let node = self.clone();
        tokio::spawn(async move { node.transfer_file(peer, id, ts, name, Arc::new(data), attempts, None).await });
        Ok(())
    }

    /// Bytes of a sent or received file.
    pub fn file_bytes(&self, contact: &str, msg_id: &str, outgoing: bool) -> Result<Vec<u8>> {
        let chat = Self::chat_key(contact)?;
        if hex::decode(msg_id).map(|v| v.len()) != Ok(16) {
            bail!("bad message id");
        }
        std::fs::read(self.file_path(&chat, msg_id, outgoing))
            .map_err(|_| anyhow!("the file is no longer on this device"))
    }

    fn set_file_status(&self, contact: &str, msg_id: &str, status: MsgStatus) {
        let _ = self.inner.store.lock().unwrap().set_file_status(contact, msg_id, status);
        let _ = self.inner.events.send(NodeEvent::Status {
            contact: contact.to_string(),
            msg_id: msg_id.to_string(),
            status,
        });
    }

    /// Hands a file over piece by piece. On failure it is scheduled for another try
    /// (`attempts` so far picks the delay). `group`: the file was sent to that group.
    #[allow(clippy::too_many_arguments)]
    async fn transfer_file(
        &self,
        peer: UserId,
        msg_id: [u8; 16],
        ts: u64,
        name: String,
        data: Arc<Vec<u8>>,
        attempts: u32,
        group: Option<[u8; crate::group::GID]>,
    ) {
        if !self.inner.sending.lock().unwrap().insert((peer, msg_id)) {
            return; // already on its way
        }
        let total = data.len().div_ceil(CHUNK).max(1) as u32;
        let mut ok = true;
        for index in 0..total {
            let start = index as usize * CHUNK;
            let chunk = data[start..(start + CHUNK).min(data.len())].to_vec();
            let piece = Direct::FileChunk {
                msg_id: msg_id.to_vec(),
                ts,
                name: name.clone(),
                size: data.len() as u64,
                index,
                total,
                data: chunk,
                group: group.map(|g| g.to_vec()).unwrap_or_default(),
            };
            if !self.direct(peer, piece).await {
                ok = false;
                break;
            }
        }
        // Not reachable peer to peer: leave it encrypted on an anchor node for them.
        let parked = !ok && self.park_file(peer, msg_id, ts, &name, &data, group).await;
        let contact = peer.to_string();
        let msg_hex = hex::encode(msg_id);
        if let Some(gid) = group {
            self.group_file_done(&gid, peer, &msg_hex, ok || parked, attempts);
        } else if ok {
            let _ = self.inner.store.lock().unwrap().schedule_retry(&contact, &msg_hex, attempts, 0);
            self.set_file_status(&contact, &msg_hex, MsgStatus::Delivered);
        } else if parked {
            // Waits on the anchor; their acknowledgement makes it "delivered".
            let _ = self.inner.store.lock().unwrap().schedule_retry(&contact, &msg_hex, attempts, 0);
            self.set_file_status(&contact, &msg_hex, MsgStatus::Sent);
        } else {
            let delay = FILE_RETRY_DELAYS[(attempts as usize).min(FILE_RETRY_DELAYS.len() - 1)];
            let _ = self
                .inner
                .store
                .lock()
                .unwrap()
                .schedule_retry(&contact, &msg_hex, attempts + 1, now_secs() + delay);
            self.set_file_status(&contact, &msg_hex, MsgStatus::Failed);
        }
        self.inner.sending.lock().unwrap().remove(&(peer, msg_id));
    }

    /// Resends failed files whose time has come.
    fn process_file_retries(&self, now: u64) {
        let due = match self.inner.store.lock().unwrap().due_file_retries(now, FILE_RETRY_MAX_AGE) {
            Ok(d) => d,
            Err(_) => return,
        };
        for r in due {
            let Ok(peer) = UserId::parse(&r.contact) else { continue };
            let m = self.inner.store.lock().unwrap().message(&r.contact, &r.msg_id, true);
            let Ok(Some(Message { ts, file: Some(file), .. })) = m else { continue };
            if self.start_file_resend(peer, &r.msg_id, ts, file.name, r.attempts).is_err() {
                // The file is gone from disk: stop trying.
                let _ = self.inner.store.lock().unwrap().schedule_retry(&r.contact, &r.msg_id, r.attempts, 0);
            }
        }
    }

    /// The peer is reachable right now: hand over what failed before, without waiting.
    fn peer_online(&self, peer: UserId) {
        let now = now_secs();
        {
            let mut seen = self.inner.online_seen.lock().unwrap();
            if seen.get(&peer).is_some_and(|t| now.saturating_sub(*t) < ONLINE_COOLDOWN) {
                return;
            }
            seen.insert(peer, now);
        }
        self.wake_group_outbox(peer, now);
        self.ask_member_name(peer);
        self.fetch_group_avatars(peer);
        let contact = peer.to_string();
        let (woke, want_profile) = {
            let store = self.inner.store.lock().unwrap();
            let Ok(Some(c)) = store.contact(&contact) else {
                return;
            };
            // Named by their profile, which we have not got (yet, or since the user
            // gave the name back to it): ask for it while they are here.
            let want_profile = !c.named && c.profile_at == 0;
            (store.wake_file_retries(&contact, now, FILE_RETRY_MAX_AGE).unwrap_or(0), want_profile)
        };
        if want_profile {
            self.fetch_profile_later(peer);
        }
        self.share_anchors_later(peer);
        let _ = self.inner.events.send(NodeEvent::PeerOnline { contact });
        if woke > 0 {
            self.process_file_retries(now);
        }
    }

    async fn peer_link_loop(self, mut rx: mpsc::Receiver<(UserId, Link)>) {
        while let Some((peer, link)) = rx.recv().await {
            if peer == self.id() || self.inner.blocked.lock().unwrap().contains(&peer) {
                continue;
            }
            {
                let mut links = self.inner.links.lock().unwrap();
                if link == Link::None {
                    links.remove(&peer);
                } else {
                    links.insert(peer, link);
                }
            }
            let contact = peer.to_string();
            if matches!(self.inner.store.lock().unwrap().contact(&contact), Ok(Some(_))) {
                let _ = self.inner.events.send(NodeEvent::PeerLink { contact, link });
            }
            if link != Link::None {
                self.peer_online(peer);
            }
        }
    }

    /// How a contact is reachable over P2P right now.
    pub fn peer_link(&self, contact: &str) -> Result<Link> {
        let uid = UserId::parse(contact)?;
        Ok(self.inner.links.lock().unwrap().get(&uid).copied().unwrap_or(Link::None))
    }

    /// Mutes or unmutes notifications for a contact.
    pub fn set_muted(&self, contact: &str, muted: bool) -> Result<Contact> {
        let uid = UserId::parse(contact)?;
        let id = uid.to_string();
        let store = self.inner.store.lock().unwrap();
        store.set_muted(&id, muted)?;
        store.contact(&id)?.ok_or_else(|| anyhow!("unknown contact"))
    }

    /// Tries to reach a contact peer to peer now (looks up their address, dials).
    /// True if they answered; the link shows up as `NodeEvent::PeerLink`.
    pub async fn probe_peer(&self, contact: &str) -> Result<bool> {
        self.request_profile(contact).await
    }

    /// Once after start: an empty acknowledgement to the contacts of the last few days.
    /// It tells them we are online (so they resend what failed); older clients ignore it.
    async fn announce_presence(self) {
        tokio::time::sleep(PRESENCE_DELAY).await;
        let since = now_secs().saturating_sub(FILE_RETRY_MAX_AGE);
        let recent = self
            .inner
            .store
            .lock()
            .unwrap()
            .recent_contacts(since, PRESENCE_MAX)
            .unwrap_or_default();
        for c in recent {
            let Ok(peer) = UserId::parse(&c) else { continue };
            let mut id = [0u8; 16];
            OsRng.fill_bytes(&mut id);
            let ping = Payload {
                kind: Kind::Ack,
                msg_id: id,
                ts: now_secs(),
                body: Vec::new(),
            };
            self.transmit(peer, &ping).await;
        }
    }

    async fn direct_loop(self, mut rx: mpsc::Receiver<DirectIn>) {
        while let Some(d) = rx.recv().await {
            if let Err(e) = self.handle_direct(d).await {
                eprintln!("[roachat] direct: {e}");
            }
        }
    }

    async fn handle_direct(&self, d: DirectIn) -> Result<()> {
        let from = d.from;
        let contact = from.to_string();
        // Profiles and files only from (and to) contacts and members of our groups.
        if self.inner.blocked.lock().unwrap().contains(&from) {
            return Ok(());
        }
        let is_contact = self.inner.store.lock().unwrap().contact(&contact)?.is_some();
        if !is_contact && !self.inner.store.lock().unwrap().shares_group(&contact)? {
            return Ok(());
        }
        match d.msg {
            Direct::ProfileGet => {
                let me = self.my_profile()?;
                let msg = Direct::Profile {
                    name: me.name,
                    info: me.info,
                    avatar: profile::parse_data_url(&me.avatar).unwrap_or_default(),
                };
                let node = self.clone();
                tokio::spawn(async move {
                    node.direct(from, msg).await;
                });
            }
            Direct::GroupAvatarGet { group } => self.on_group_avatar_get(from, &group)?,
            Direct::GroupAvatar { group, avatar } => self.on_group_avatar(from, &group, avatar)?,
            Direct::Profile { name, info, avatar } => {
                let (name, info) = profile::check_text(&name, &info)?;
                if !is_contact {
                    return self.member_profile(from, &name);
                }
                let avatar = (!avatar.is_empty()).then_some(avatar);
                if let Some(a) = &avatar {
                    profile::check_avatar(a)?;
                }
                let c = {
                    let store = self.inner.store.lock().unwrap();
                    store.set_contact_profile(&contact, &name, &info, avatar.as_deref(), now_secs())?;
                    store.contact(&contact)?
                };
                if let Some(c) = c {
                    let _ = self.inner.events.send(NodeEvent::ContactUpdated { contact: c });
                }
            }
            Direct::FileChunk {
                msg_id,
                ts,
                name,
                size,
                index,
                total,
                data,
                group,
            } => {
                let group = match <[u8; crate::group::GID]>::try_from(group.as_slice()) {
                    Ok(g) if self.group_file_allowed(&g, from) => Some(g),
                    Ok(_) => return Ok(()),
                    Err(_) if group.is_empty() && is_contact => None,
                    Err(_) => return Ok(()),
                };
                self.on_file_chunk(from, &msg_id, ts, &name, size, index, total, &data, group)?
            }
            Direct::Anchors { list } => {
                if is_contact {
                    self.take_anchors(from, &list)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn on_file_chunk(
        &self,
        from: UserId,
        msg_id: &[u8],
        ts: u64,
        name: &str,
        size: u64,
        index: u32,
        total: u32,
        data: &[u8],
        group: Option<[u8; crate::group::GID]>,
    ) -> Result<()> {
        let Ok(mid) = <[u8; 16]>::try_from(msg_id) else {
            return Ok(());
        };
        let chunk = CHUNK as u64;
        // Check the counts before any arithmetic on them: they come from the peer.
        if size > MAX_FILE || total as u64 != size.div_ceil(chunk).max(1) || index >= total {
            return Ok(());
        }
        let expected_len = if index + 1 == total {
            size - chunk * (total as u64 - 1)
        } else {
            chunk
        };
        if data.len() as u64 != expected_len {
            return Ok(());
        }
        // The chat it goes to: the sender's, or the group's.
        let sender = from.to_string();
        let contact = group.map(|g| crate::group::chat_id(&g)).unwrap_or_else(|| sender.clone());
        let sender = group.map(|_| sender);
        let msg_hex = hex::encode(mid);
        {
            let store = self.inner.store.lock().unwrap();
            if store.has_message(&contact, &msg_hex, false)? || store.was_deleted(&contact, &msg_hex)? {
                return Ok(()); // already have it (a resend), or the user deleted it
            }
        }
        let key = (from, mid);
        let final_path = self.file_path(&contact, &msg_hex, false);
        let part_path = final_path.with_extension("part");
        let now = now_secs();
        let mut parts = self.inner.partial.lock().unwrap();
        if index == 0 {
            let name = profile::clean_file_name(name);
            if profile::is_executable(&name, &data[..data.len().min(16)]) {
                parts.remove(&key);
                return Ok(());
            }
            std::fs::create_dir_all(self.files_dir(&contact))?;
            let file = std::fs::File::create(&part_path)?;
            parts.insert(
                key,
                Partial {
                    file,
                    name,
                    size,
                    total,
                    next: 0,
                    written: 0,
                    ts,
                    touched: now,
                },
            );
        }
        let Some(p) = parts.get_mut(&key) else {
            return Ok(());
        };
        if p.next != index || p.size != size || p.total != total {
            return Ok(());
        }
        p.file.write_all(data)?;
        p.next += 1;
        p.written += data.len() as u64;
        p.touched = now;
        if p.next < p.total {
            return Ok(());
        }
        let p = parts.remove(&key).expect("present");
        drop(parts);
        p.file.sync_all().ok();
        drop(p.file);
        if p.written != p.size {
            let _ = std::fs::remove_file(&part_path);
            return Ok(());
        }
        std::fs::rename(&part_path, &final_path)?;
        let file = FileInfo {
            name: p.name,
            size: p.size,
        };
        let inserted = self
            .inner
            .store
            .lock()
            .unwrap()
            .insert_incoming(&contact, &msg_hex, "", p.ts, now, Some(&file), sender.as_deref())?;
        if inserted {
            let _ = self.inner.events.send(NodeEvent::Message {
                message: Message {
                    contact,
                    msg_id: msg_hex,
                    outgoing: false,
                    body: String::new(),
                    ts: p.ts,
                    local_ts: now,
                    status: MsgStatus::Received,
                    file: Some(file),
                    sender,
                    reply_to: None,
                },
            });
        }
        Ok(())
    }

    pub fn history(&self, contact: &str, limit: u32) -> Result<Vec<Message>> {
        let id = Self::chat_key(contact)?;
        self.inner.store.lock().unwrap().history(&id, limit)
    }

    // ---- backup & restore ----

    /// The 24 recovery words of this profile's ID.
    pub fn recovery_words(&self) -> String {
        self.inner.identity.to_words()
    }

    /// Whether the user has confirmed writing the recovery words down.
    pub fn words_confirmed(&self) -> bool {
        matches!(self.inner.store.lock().unwrap().get_meta("words_confirmed"), Ok(Some(_)))
    }

    pub fn confirm_words(&self) -> Result<()> {
        self.inner.store.lock().unwrap().set_meta("words_confirmed", &[1])
    }

    /// Whether the user dismissed the "write the words down" reminder.
    pub fn words_reminder_hidden(&self) -> bool {
        matches!(self.inner.store.lock().unwrap().get_meta("words_reminder_hidden"), Ok(Some(_)))
    }

    pub fn hide_words_reminder(&self) -> Result<()> {
        self.inner.store.lock().unwrap().set_meta("words_reminder_hidden", &[1])
    }

    /// Password-encrypted backup: ID key, contacts and (optionally) history.
    pub fn export_backup(&self, password: &str, include_history: bool) -> Result<Vec<u8>> {
        let (contacts, groups, messages) = {
            let store = self.inner.store.lock().unwrap();
            let messages = if include_history { store.all_messages()? } else { Vec::new() };
            (store.contacts()?, store.groups()?, messages)
        };
        let data = crate::backup::BackupData {
            version: 1,
            created_at: now_secs(),
            secret: hex::encode(self.inner.identity.secret_bytes()),
            contacts,
            groups,
            messages,
        };
        crate::backup::encrypt(&data, password)
    }

    /// Replaces this profile with the ID from 24 recovery words (no contacts or history).
    /// Restart the node afterwards.
    pub fn restore_from_words(&self, words: &str) -> Result<UserId> {
        let identity = Identity::from_words(words)?;
        let id = identity.id();
        let mut store = self.inner.store.lock().unwrap();
        store.replace_profile(&identity, &[], &[], &[], now_secs())?;
        store.set_meta("words_confirmed", &[1])?;
        Ok(id)
    }

    /// Replaces this profile with a backup file's contents. Restart the node afterwards.
    pub fn restore_from_backup(&self, file: &[u8], password: &str) -> Result<UserId> {
        let data = crate::backup::decrypt(file, password)?;
        let secret = hex::decode(&data.secret).map_err(|_| anyhow!("damaged backup: bad key"))?;
        let identity = Identity::from_secret(&secret)?;
        let id = identity.id();
        // Skip contacts that would not work (e.g. ourselves); keep the rest.
        let contacts: Vec<Contact> = data
            .contacts
            .into_iter()
            .filter(|c| UserId::parse(&c.id).is_ok_and(|u| u != id))
            .collect();
        let mut store = self.inner.store.lock().unwrap();
        store.replace_profile(&identity, &contacts, &data.groups, &data.messages, now_secs())?;
        Ok(id)
    }

    pub fn transport_statuses(&self) -> Vec<TransportStatus> {
        let mut v: Vec<_> = self.inner.statuses.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Sends a text; `reply_to` is the id of a message in this chat it answers.
    pub async fn send(&self, contact: &str, text: &str, reply_to: Option<&str>) -> Result<Message> {
        if crate::group::parse_chat(contact).is_some() {
            return self.send_group(contact, text, reply_to).await;
        }
        let peer = UserId::parse(contact)?;
        if !self.inner.peers.lock().unwrap().contains_key(&peer) {
            bail!("unknown contact");
        }
        let contact_s = peer.to_string();
        let reply = self.reply_target(&contact_s, reply_to)?;
        let text = text.trim_end();
        if text.is_empty() {
            bail!("empty message");
        }
        let max = MAX_BODY - if reply.is_some() { REPLY_ID } else { 0 };
        if text.len() > max {
            bail!("message too long: {} bytes, max {max}", text.len());
        }
        let mut msg_id = [0u8; 16];
        OsRng.fill_bytes(&mut msg_id);
        let ts = now_secs();
        let msg_hex = hex::encode(msg_id);
        {
            let store = self.inner.store.lock().unwrap();
            store.insert_outgoing(&contact_s, &msg_hex, text, ts, ts + RETRY_DELAYS[0], None)?;
            if let Some(r) = &reply {
                store.set_reply_to(&contact_s, &msg_hex, true, &hex::encode(r))?;
            }
        }
        let message = Message {
            contact: contact_s,
            msg_id: msg_hex,
            outgoing: true,
            body: text.to_string(),
            ts,
            local_ts: ts,
            status: MsgStatus::Pending,
            file: None,
            sender: None,
            reply_to: reply.map(hex::encode),
        };
        let _ = self.inner.events.send(NodeEvent::Message {
            message: message.clone(),
        });
        let node = self.clone();
        let body = text.as_bytes().to_vec();
        tokio::spawn(async move {
            node.transmit_text(peer, msg_id, ts, body, reply, 0).await;
        });
        Ok(message)
    }

    /// Checks the message being answered: an id of a message in this chat.
    pub(crate) fn reply_target(&self, chat: &str, reply_to: Option<&str>) -> Result<Option<[u8; REPLY_ID]>> {
        let Some(id) = reply_to else { return Ok(None) };
        let raw: [u8; REPLY_ID] = hex::decode(id)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| anyhow!("bad message id"))?;
        if !self.inner.store.lock().unwrap().chat_has(chat, id)? {
            bail!("the quoted message is not in this chat");
        }
        Ok(Some(raw))
    }

    // ---- internals ----

    async fn transmit_text(
        &self,
        peer: UserId,
        msg_id: [u8; 16],
        ts: u64,
        body: Vec<u8>,
        reply_to: Option<[u8; REPLY_ID]>,
        attempt: u32,
    ) {
        // Until the peer answers they may not have us as a contact: introduce ourselves first.
        // Also on every resend: they may have deleted us since.
        let confirmed = attempt == 0
            && self
                .inner
                .store
                .lock()
                .unwrap()
                .peer_confirmed(&peer.to_string(), self.inner.id_since)
                .unwrap_or(false);
        let p = match reply_to {
            Some(r) => Payload {
                kind: Kind::Reply,
                msg_id,
                ts,
                body: envelope::encode_reply(&r, &body),
            },
            None => Payload {
                kind: Kind::Text,
                msg_id,
                ts,
                body,
            },
        };
        // join! polls in order, so the note is queued on each transport before the message.
        let intro = async {
            if !confirmed {
                self.transmit_intro(peer).await;
            }
        };
        let ((), sent) = tokio::join!(intro, self.transmit(peer, &p));
        if sent {
            let contact = peer.to_string();
            let id = hex::encode(msg_id);
            let changed = self
                .inner
                .store
                .lock()
                .unwrap()
                .advance_status(&contact, &id, MsgStatus::Sent)
                .unwrap_or(false);
            if changed {
                let _ = self.inner.events.send(NodeEvent::Status {
                    contact,
                    msg_id: id,
                    status: MsgStatus::Sent,
                });
            }
        }
    }

    /// Seals the payload into the current send drop and publishes it on every transport.
    /// Returns true if at least one transport accepted it.
    async fn transmit(&self, peer: UserId, p: &Payload) -> bool {
        let Some(keys) = self.inner.peers.lock().unwrap().get(&peer).cloned() else {
            return false;
        };
        let epoch = epoch_of(now_secs());
        let drop = drop_id(&keys.send_drop, epoch);
        let Ok(env) = envelope::seal(&keys.send_msg, &drop, p) else {
            return false;
        };
        self.publish(peer, drop, epoch, env).await
    }

    /// Drops a note "this is who is writing" into the peer's intro drop.
    async fn transmit_intro(&self, peer: UserId) -> bool {
        let epoch = epoch_of(now_secs());
        let drop = drop_id(&intro_key(&peer), epoch);
        let Ok(env) = intro::seal(&peer, &drop, &self.id()) else {
            return false;
        };
        self.publish(peer, drop, epoch, env).await
    }

    /// Transports of a selected kind (`transport::select`), grouped by kind:
    /// kind → (publish, watch, [(index into transports, name)]).
    fn selected_groups(ts: &[Handle]) -> HashMap<String, (usize, usize, Vec<(usize, String)>)> {
        let mut g: HashMap<String, (usize, usize, Vec<(usize, String)>)> = HashMap::new();
        for (i, t) in ts.iter().enumerate() {
            if let Some((p, w)) = transport::select::fanout(&t.kind) {
                g.entry(t.kind.clone()).or_insert((p, w, Vec::new())).2.push((i, t.name.clone()));
            }
        }
        g
    }

    /// Indices of the transports that get an envelope for `drop`: every unselected
    /// transport (P2P), plus the chosen few of each selected kind.
    fn publish_targets(&self, ts: &[Handle], drop: &str) -> Vec<usize> {
        let mut out: Vec<usize> = (0..ts.len())
            .filter(|&i| transport::select::fanout(&ts[i].kind).is_none())
            .collect();
        let statuses = self.inner.statuses.lock().unwrap();
        for (_, (p, w, members)) in Self::selected_groups(ts) {
            let names: Vec<&str> = members.iter().map(|(_, n)| n.as_str()).collect();
            let up: Vec<bool> = members.iter().map(|(_, n)| statuses.get(n).is_some_and(|s| s.up)).collect();
            for k in transport::select::publishers(drop, &names, &up, p, w) {
                out.push(members[k].0);
            }
        }
        out
    }

    /// Publishes an envelope on P2P and on the services chosen for its drop.
    /// True if at least one accepted it.
    async fn publish(&self, peer: UserId, drop: String, epoch: u64, env: Vec<u8>) -> bool {
        let mut waits = Vec::new();
        let ts = self.transports();
        let targets = self.publish_targets(&ts, &drop);
        for (i, t) in ts.iter().enumerate() {
            if !targets.contains(&i) {
                continue;
            }
            let (tx, rx) = oneshot::channel();
            let cmd = Command::Publish {
                drop: drop.clone(),
                epoch,
                envelope: env.clone(),
                to: Some(peer),
                done: tx,
            };
            if t.tx.try_send(cmd).is_ok() {
                waits.push(rx);
            }
        }
        let mut ok = false;
        let deadline = tokio::time::Instant::now() + PUBLISH_TIMEOUT;
        for rx in waits {
            if let Ok(Ok(true)) = tokio::time::timeout_at(deadline, rx).await {
                ok = true;
            }
        }
        ok
    }

    /// Recomputes watched drops. `history_from`: also watch older epochs from this one
    /// (capped at 24 h) on store-and-forward transports.
    async fn refresh_watch(&self, history_from: Option<u64>) {
        let now_e = epoch_of(now_secs());
        let live_epochs: Vec<u64> = (now_e.saturating_sub(1)..=now_e + 1).collect();
        let hist_start = history_from
            .map(|h| h.max(now_e.saturating_sub(MAX_HISTORY_EPOCHS)))
            .unwrap_or(now_e);
        let hist_epochs: Vec<u64> = (hist_start..now_e.saturating_sub(1)).collect();

        let peers: Vec<(UserId, Arc<PairKeys>)> = self
            .inner
            .peers
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        let mut index = HashMap::new();
        let mut live = Vec::new();
        let mut history = Vec::new();
        for (peer, keys) in &peers {
            for &e in &live_epochs {
                let d = drop_id(&keys.recv_drop, e);
                index.insert(d.clone(), *peer);
                live.push(d);
            }
            for &e in &hist_epochs {
                let d = drop_id(&keys.recv_drop, e);
                index.insert(d.clone(), *peer);
                history.push(d);
            }
        }
        let my_intro = intro_key(&self.id());
        let mut intro_index = HashMap::new();
        for &e in &live_epochs {
            let d = drop_id(&my_intro, e);
            intro_index.insert(d.clone(), e);
            live.push(d);
        }
        for &e in &hist_epochs {
            let d = drop_id(&my_intro, e);
            intro_index.insert(d.clone(), e);
            history.push(d);
        }
        *self.inner.drop_index.lock().unwrap() = index;
        *self.inner.intro_index.lock().unwrap() = intro_index;
        // Each selected service watches only the drops ranked on it.
        let ts = self.transports();
        let mut per: Vec<Option<(Vec<String>, Vec<String>)>> = ts
            .iter()
            .map(|t| transport::select::fanout(&t.kind).map(|_| Default::default()))
            .collect();
        for (_, (_, w, members)) in Self::selected_groups(&ts) {
            let names: Vec<&str> = members.iter().map(|(_, n)| n.as_str()).collect();
            for (drops, live_side) in [(&live, true), (&history, false)] {
                for d in drops {
                    for k in transport::select::watchers(d, &names, w) {
                        if let Some((l, h)) = per[members[k].0].as_mut() {
                            if live_side { l.push(d.clone()) } else { h.push(d.clone()) }
                        }
                    }
                }
            }
        }
        for (t, sel) in ts.iter().zip(per) {
            let (live, history) = sel.unwrap_or_else(|| (live.clone(), history.clone()));
            let _ = t.tx.send(Command::Watch { live, history }).await;
        }
    }

    async fn incoming_loop(self, mut rx: mpsc::Receiver<Incoming>) {
        while let Some(inc) = rx.recv().await {
            if let Err(e) = self.handle_incoming(inc).await {
                eprintln!("[roachat] incoming: {e}");
            }
        }
    }

    async fn handle_incoming(&self, inc: Incoming) -> Result<()> {
        let watched_intro = self.inner.intro_index.lock().unwrap().contains_key(&inc.drop);
        let hinted_intro = inc
            .hint
            .is_some_and(|(_, e)| drop_id(&intro_key(&self.id()), e) == inc.drop);
        if watched_intro || hinted_intro {
            return self.handle_intro(&inc).await;
        }
        let indexed = self.inner.drop_index.lock().unwrap().get(&inc.drop).copied();
        let peer = match (indexed, inc.hint) {
            (Some(p), _) => p,
            // Outside the watched window (e.g. a mailbox after days offline): the transport
            // vouches for the sender, so recompute that contact's drop for the given epoch.
            (None, Some((from, epoch))) => {
                let Some(keys) = self.inner.peers.lock().unwrap().get(&from).cloned() else {
                    return Ok(());
                };
                let now_e = epoch_of(now_secs());
                let max_age = crate::transport::mailbox::TTL_SECS / crate::drops::EPOCH_SECS + 1;
                if epoch > now_e + 1 || epoch + max_age < now_e || drop_id(&keys.recv_drop, epoch) != inc.drop {
                    return Ok(());
                }
                from
            }
            (None, None) => return Ok(()),
        };
        let Some(keys) = self.inner.peers.lock().unwrap().get(&peer).cloned() else {
            return Ok(());
        };
        // Anyone can write to a drop; a failed decryption is just noise.
        let Ok(p) = envelope::open(&keys.recv_msg, &inc.drop, &inc.envelope) else {
            return Ok(());
        };
        let contact = peer.to_string();
        // Whatever they sent, they are online now.
        self.peer_online(peer);
        match p.kind {
            Kind::Text | Kind::Reply => {
                let (reply, text) = if p.kind == Kind::Reply {
                    match envelope::split_reply(&p.body) {
                        Some((r, t)) => (Some(hex::encode(r)), t),
                        None => return Ok(()),
                    }
                } else {
                    (None, &p.body[..])
                };
                let now = now_secs();
                // A stranger's first real message: now they are a contact.
                if self.inner.pending.lock().unwrap().remove(&peer).is_some() {
                    let c = self
                        .inner
                        .store
                        .lock()
                        .unwrap()
                        .upsert_contact(&contact, &peer.short(), false, now)?;
                    let _ = self.inner.events.send(NodeEvent::Contact { contact: c });
                    // Their profile gives a real name instead of the short ID.
                    self.fetch_profile_later(peer);
                }
                let body = String::from_utf8_lossy(text).into_owned();
                let msg_hex = hex::encode(p.msg_id);
                let inserted = {
                    let store = self.inner.store.lock().unwrap();
                    let inserted = store.insert_incoming(&contact, &msg_hex, &body, p.ts, now, None, None)?;
                    if let (true, Some(r)) = (inserted, &reply) {
                        store.set_reply_to(&contact, &msg_hex, false, r)?;
                    }
                    inserted
                };
                if inserted {
                    let _ = self.inner.events.send(NodeEvent::Message {
                        message: Message {
                            contact: contact.clone(),
                            msg_id: msg_hex,
                            outgoing: false,
                            body,
                            ts: p.ts,
                            local_ts: now,
                            status: MsgStatus::Received,
                            file: None,
                            sender: None,
                            reply_to: reply,
                        },
                    });
                }
                self.ack(peer, p.msg_id);
            }
            Kind::GroupText | Kind::GroupReply | Kind::GroupState | Kind::GroupLeave => {
                if self.on_group_payload(peer, &p).await? {
                    self.ack(peer, p.msg_id);
                }
            }
            Kind::Ack => {
                for chunk in p.body.chunks_exact(16) {
                    let id = hex::encode(chunk);
                    self.on_group_ack(peer, &id);
                    let changed = self.inner.store.lock().unwrap().advance_status(
                        &contact,
                        &id,
                        MsgStatus::Delivered,
                    )?;
                    if changed {
                        let _ = self.inner.events.send(NodeEvent::Status {
                            contact: contact.clone(),
                            msg_id: id,
                            status: MsgStatus::Delivered,
                        });
                    }
                }
            }
            Kind::FileNotice => self.on_file_notice(peer, &p)?,
            Kind::Cover => {}
        }
        Ok(())
    }

    /// Acknowledges a message (at most once per `ACK_COOLDOWN` for the same one).
    fn ack(&self, peer: UserId, msg_id: [u8; 16]) {
        let now = now_secs();
        {
            let mut acked = self.inner.acked.lock().unwrap();
            let last = acked.get(&(peer, msg_id)).copied().unwrap_or(0);
            if now.saturating_sub(last) < ACK_COOLDOWN {
                return;
            }
            acked.insert((peer, msg_id), now);
        }
        let node = self.clone();
        tokio::spawn(async move {
            let mut id = [0u8; 16];
            OsRng.fill_bytes(&mut id);
            let ack = Payload {
                kind: Kind::Ack,
                msg_id: id,
                ts: now_secs(),
                body: msg_id.to_vec(),
            };
            node.transmit(peer, &ack).await;
        });
    }

    /// Someone says they are writing to us: start watching their drops. They become a
    /// contact only when a message from them decrypts (see `intro`).
    async fn handle_intro(&self, inc: &Incoming) -> Result<()> {
        let Ok(from) = intro::open(&self.inner.identity, &inc.drop, &inc.envelope) else {
            return Ok(());
        };
        if from == self.id()
            || self.inner.blocked.lock().unwrap().contains(&from)
            || self.inner.peers.lock().unwrap().contains_key(&from)
        {
            return Ok(());
        }
        let keys = pair_keys(&self.inner.identity, &from)?;
        {
            let mut pending = self.inner.pending.lock().unwrap();
            if pending.len() >= MAX_PENDING {
                if let Some(oldest) = pending.iter().min_by_key(|(_, t)| **t).map(|(k, _)| *k) {
                    pending.remove(&oldest);
                    self.inner.peers.lock().unwrap().remove(&oldest);
                }
            }
            pending.insert(from, now_secs());
        }
        self.inner.peers.lock().unwrap().insert(from, Arc::new(keys));
        // Their first messages may already be waiting: look back 24 h.
        self.refresh_watch(Some(0)).await;
        Ok(())
    }

    async fn status_loop(self, mut rx: mpsc::Receiver<TransportStatus>) {
        while let Some(mut st) = rx.recv().await {
            {
                let mut map = self.inner.statuses.lock().unwrap();
                if st.last_ok.is_none() {
                    st.last_ok = map.get(&st.name).and_then(|s| s.last_ok);
                }
                map.insert(st.name.clone(), st.clone());
            }
            let _ = self.inner.events.send(NodeEvent::Transport { status: st });
        }
    }

    async fn tick_loop(self) {
        let mut epoch = epoch_of(now_secs());
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tick.tick().await;
            let now = now_secs();
            let _ = self.inner.store.lock().unwrap().set_u64("last_seen", now);
            if epoch_of(now) != epoch {
                epoch = epoch_of(now);
                self.refresh_watch(None).await;
                let cutoff = now.saturating_sub(3600);
                self.inner.acked.lock().unwrap().retain(|_, t| *t > cutoff);
            }
            self.process_blob_inbox(now);
            // Give up on incoming files the sender stopped sending.
            let stale: Vec<(UserId, [u8; 16])> = self
                .inner
                .partial
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| now.saturating_sub(p.touched) > PARTIAL_TTL)
                .map(|(k, _)| *k)
                .collect();
            for (from, mid) in stale {
                if self.inner.partial.lock().unwrap().remove(&(from, mid)).is_some() {
                    let path = self.file_path(&from.to_string(), &hex::encode(mid), false);
                    let _ = std::fs::remove_file(path.with_extension("part"));
                }
            }
            self.process_retries(now).await;
            self.process_file_retries(now);
            self.process_group_retries(now);
        }
    }

    async fn process_retries(&self, now: u64) {
        let due = match self.inner.store.lock().unwrap().due_retries(now, RETRY_MAX_AGE) {
            Ok(d) => d,
            Err(_) => return,
        };
        for r in due {
            let attempts = r.attempts + 1;
            let delay = RETRY_DELAYS[(attempts as usize).min(RETRY_DELAYS.len() - 1)];
            let _ = self.inner.store.lock().unwrap().schedule_retry(
                &r.contact,
                &r.msg_id,
                attempts,
                now + delay,
            );
            let (Ok(peer), Ok(id)) = (UserId::parse(&r.contact), hex::decode(&r.msg_id)) else {
                continue;
            };
            let Ok(msg_id) = <[u8; 16]>::try_from(id.as_slice()) else {
                continue;
            };
            let reply = r.reply_to.as_deref().and_then(|h| hex::decode(h).ok()).and_then(|v| v.try_into().ok());
            let node = self.clone();
            tokio::spawn(async move {
                node.transmit_text(peer, msg_id, r.ts, r.body.into_bytes(), reply, attempts).await;
            });
        }
    }
}

/// Where to dial a P2P anchor: its IP, or what its name resolves to with the system
/// resolver (on Android libp2p's own resolver asks Cloudflare and Google, which a cut-off
/// national network cannot reach). QUIC and TCP on the same port.
async fn anchor_addrs(a: &Anchor) -> Vec<libp2p::Multiaddr> {
    use std::net::IpAddr;
    let ips: Vec<IpAddr> = match a.host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => match tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((a.host.as_str(), a.port))).await {
            Ok(Ok(it)) => it.map(|sa| sa.ip()).collect(),
            _ => Vec::new(),
        },
    };
    let mut out = Vec::new();
    for ip in ips.into_iter().filter(|ip| !ip.is_loopback() && !ip.is_unspecified()).take(4) {
        let base = match ip {
            IpAddr::V4(v) => format!("/ip4/{v}"),
            IpAddr::V6(v) => format!("/ip6/{v}"),
        };
        for proto in [format!("/udp/{}/quic-v1", a.port), format!("/tcp/{}", a.port)] {
            if let Ok(m) = format!("{base}{proto}").parse() {
                out.push(m);
            }
        }
    }
    if out.is_empty() && a.host.parse::<IpAddr>().is_err() {
        // The system resolver failed: let libp2p try its own.
        for proto in [format!("/udp/{}/quic-v1", a.port), format!("/tcp/{}", a.port)] {
            if let Ok(m) = format!("/dns/{}{proto}", a.host).parse() {
                out.push(m);
            }
        }
    }
    out
}
