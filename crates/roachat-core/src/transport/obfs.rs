//! Packet obfuscation for the QUIC transport: on the wire every UDP datagram is
//! `salt(8) ‖ ChaCha20(key, salt)(tag(4) = 0 ‖ quic_packet)`, i.e. random-looking bytes
//! with no QUIC header, version, ALPN or SNI to match on (QUIC is blocked by signature
//! in some countries). The scheme follows Hysteria 2's "Salamander".
//!
//! Keys: packets sent *to* a node are obfuscated with that node's key,
//! `K(peer) = SHA256("roachat/obfs/v1" ‖ PeerId)`. The dialer knows the PeerId it
//! dials; a censor would need every user's ID, so no single rule (even one written
//! after reading this code) can de-obfuscate the traffic of a whole network.
//! There is deliberately no public fallback key: a QUIC dial must name its PeerId
//! (bootstrap addresses get theirs from a DHT record, see `p2p.rs`); otherwise the
//! dial fails and the caller uses TCP.
//!
//! Receiving: try our own key, then the key used to dial that address. The 4-byte
//! tag tells which key is right (2⁻³² false positives).
//! Sending: the key we dialed that address with, else the key that last decoded a
//! packet from it (we are the listener), else our own.

use chacha20::cipher::{KeyIvInit, StreamCipher};
use chacha20::ChaCha20;
use libp2p::PeerId;
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

const SALT: usize = 8;
const TAG: usize = 4;
/// Bytes added to every datagram.
pub const OVERHEAD: usize = SALT + TAG;
/// Bound on remembered addresses (cleared, not evicted, when exceeded).
const MAX_ADDRS: usize = 8192;

type Key = [u8; 32];

pub fn peer_key(peer: &PeerId) -> Key {
    let mut h = Sha256::new();
    h.update(b"roachat/obfs/v1");
    h.update(peer.to_bytes());
    h.finalize().into()
}

fn cipher(key: &Key, salt: &[u8]) -> ChaCha20 {
    let mut nonce = [0u8; 12];
    nonce[..SALT].copy_from_slice(salt);
    ChaCha20::new(key.into(), &nonce.into())
}

pub fn encode(key: &Key, packet: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; OVERHEAD + packet.len()];
    OsRng.fill_bytes(&mut out[..SALT]);
    out[OVERHEAD..].copy_from_slice(packet);
    let (salt, body) = out.split_at_mut(SALT);
    cipher(key, salt).apply_keystream(body);
    out
}

/// Whether `key` decodes `data` (checks the tag only).
fn matches(key: &Key, data: &[u8]) -> bool {
    if data.len() <= OVERHEAD {
        return false;
    }
    let mut tag = [0u8; TAG];
    tag.copy_from_slice(&data[SALT..OVERHEAD]);
    cipher(key, &data[..SALT]).apply_keystream(&mut tag);
    tag == [0u8; TAG]
}

/// Decodes in place; returns the QUIC packet length (moved to the start of `data`).
fn decode_with(key: &Key, data: &mut [u8]) -> usize {
    let (salt, body) = data.split_at_mut(SALT);
    cipher(key, salt).apply_keystream(body);
    let n = data.len() - OVERHEAD;
    data.copy_within(OVERHEAD.., 0);
    n
}

#[derive(Debug)]
pub struct Obfuscator {
    own: Key,
    /// Address → key we dialed it with.
    dialed: Mutex<HashMap<SocketAddr, Key>>,
    /// Address → key that last decoded a packet from it.
    seen: Mutex<HashMap<SocketAddr, Key>>,
}

impl Obfuscator {
    pub fn new(local: &PeerId) -> Arc<Self> {
        Arc::new(Self {
            own: peer_key(local),
            dialed: Mutex::default(),
            seen: Mutex::default(),
        })
    }

    fn remember(map: &Mutex<HashMap<SocketAddr, Key>>, addr: SocketAddr, key: Key) {
        let mut m = map.lock().unwrap();
        if m.len() >= MAX_ADDRS && !m.contains_key(&addr) {
            m.clear();
        }
        m.insert(addr, key);
    }

    fn send_key(&self, to: &SocketAddr) -> Key {
        if let Some(k) = self.dialed.lock().unwrap().get(to) {
            return *k;
        }
        if let Some(k) = self.seen.lock().unwrap().get(to) {
            return *k;
        }
        self.own
    }

    /// Decodes one datagram in place; `None` if no key fits (junk, other protocols).
    fn decode(&self, from: SocketAddr, data: &mut [u8]) -> Option<usize> {
        let dialed = self.dialed.lock().unwrap().get(&from).copied();
        let candidates = [Some(self.own), dialed];
        let key = candidates.into_iter().flatten().find(|k| matches(k, data))?;
        if self.seen.lock().unwrap().get(&from) != Some(&key) {
            Self::remember(&self.seen, from, key);
        }
        Some(decode_with(&key, data))
    }
}

/// What the QUIC transport holds: sockets it creates and dials it makes share one
/// [`Obfuscator`].
#[derive(Debug)]
pub struct Hook(pub Arc<Obfuscator>);

impl libp2p::quic::SocketHook for Hook {
    fn wrap(&self, socket: Arc<dyn AsyncUdpSocket>) -> Arc<dyn AsyncUdpSocket> {
        Arc::new(ObfsSocket {
            inner: socket,
            obfs: self.0.clone(),
        })
    }

    fn on_dial(&self, remote: SocketAddr, peer: Option<PeerId>) {
        // Without a PeerId there is no key: the handshake goes out under our own key,
        // the remote cannot read it, and the dial times out (callers then use TCP).
        if let Some(p) = peer {
            Obfuscator::remember(&self.0.dialed, remote, peer_key(&p));
        }
    }
}

#[derive(Debug)]
struct ObfsSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    obfs: Arc<Obfuscator>,
}

impl AsyncUdpSocket for ObfsSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        let key = self.obfs.send_key(&transmit.destination);
        // max_transmit_segments() is 1, but split defensively if quinn batches anyway.
        let seg = transmit.segment_size.unwrap_or(transmit.contents.len()).max(1);
        for chunk in transmit.contents.chunks(seg) {
            let data = encode(&key, chunk);
            self.inner.try_send(&Transmit {
                destination: transmit.destination,
                ecn: transmit.ecn,
                contents: &data,
                segment_size: None,
                src_ip: transmit.src_ip,
            })?;
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let n = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => n,
                other => return other,
            };
            let mut out = 0;
            for i in 0..n {
                let m = meta[i];
                let stride = m.stride.max(1);
                // Decode each GRO segment in place and pack the survivors together.
                let mut write = 0;
                let mut new_stride = 0;
                let mut start = 0;
                while start < m.len {
                    let end = (start + stride).min(m.len);
                    let buf = &mut bufs[i][..];
                    let mut tmp = buf[start..end].to_vec();
                    if let Some(len) = self.obfs.decode(m.addr, &mut tmp) {
                        buf[write..write + len].copy_from_slice(&tmp[..len]);
                        write += len;
                        new_stride = new_stride.max(len);
                    }
                    start = end;
                }
                if write == 0 {
                    continue;
                }
                if out != i {
                    let (dst, src) = bufs.split_at_mut(i);
                    dst[out][..write].copy_from_slice(&src[0][..write]);
                }
                meta[out] = RecvMeta {
                    len: write,
                    stride: new_stride,
                    ..m
                };
                out += 1;
            }
            if out > 0 {
                return Poll::Ready(Ok(out));
            }
            // Only junk this time (e.g. hole-punch noise): read again.
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use libp2p::{identity, ping, swarm::dial_opts::DialOpts, swarm::SwarmEvent, Multiaddr, Swarm};
    use std::time::Duration;
    use tokio::net::UdpSocket;

    #[test]
    fn roundtrip_and_wrong_key() {
        let k1 = [1u8; 32];
        let k2 = [2u8; 32];
        let pkt = b"\xc0\x00\x00\x00\x01quic-ish packet";
        let mut wire = encode(&k1, pkt);
        assert_eq!(wire.len(), pkt.len() + OVERHEAD);
        assert!(!matches(&k2, &wire));
        assert!(matches(&k1, &wire));
        let n = decode_with(&k1, &mut wire);
        assert_eq!(&wire[..n], pkt);
        // Same plaintext twice → unrelated ciphertexts (fresh salt).
        assert_ne!(encode(&k1, pkt)[..16], encode(&k1, pkt)[..16]);
    }

    fn swarm() -> Swarm<ping::Behaviour> {
        let kp = identity::Keypair::generate_ed25519();
        let local = kp.public().to_peer_id();
        libp2p::SwarmBuilder::with_existing_identity(kp)
            .with_tokio()
            .with_quic_config(|c| {
                c.with_socket_hook(Arc::new(Hook(Obfuscator::new(&local))))
            })
            .with_behaviour(|_| ping::Behaviour::new(ping::Config::new().with_interval(Duration::from_millis(200))))
            .unwrap()
            .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(10)))
            .build()
    }

    /// UDP relay between one client and `target`, recording every datagram.
    async fn proxy(target: std::net::SocketAddr) -> (u16, Arc<Mutex<Vec<Vec<u8>>>>) {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let port = sock.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut client = None;
            let mut buf = vec![0u8; 65536];
            loop {
                let (n, from) = sock.recv_from(&mut buf).await.unwrap();
                log.lock().unwrap().push(buf[..n].to_vec());
                let to = if from == target {
                    match client {
                        Some(c) => c,
                        None => continue,
                    }
                } else {
                    client = Some(from);
                    target
                };
                let _ = sock.send_to(&buf[..n], to).await;
            }
        });
        (port, seen)
    }

    async fn connect(with_peer_id: bool) -> Option<Vec<Vec<u8>>> {
        let mut b = swarm();
        b.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap()).unwrap();
        let b_addr = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = b.select_next_some().await {
                break address;
            }
        };
        let b_port = match b_addr.iter().nth(1) {
            Some(libp2p::multiaddr::Protocol::Udp(p)) => p,
            _ => unreachable!(),
        };
        let (pport, seen) = proxy(([127, 0, 0, 1], b_port).into()).await;
        let b_id = *b.local_peer_id();
        tokio::spawn(async move {
            loop {
                b.select_next_some().await;
            }
        });

        let mut a = swarm();
        let via: Multiaddr = format!("/ip4/127.0.0.1/udp/{pport}/quic-v1").parse().unwrap();
        let opts = if with_peer_id {
            DialOpts::peer_id(b_id).addresses(vec![via]).build()
        } else {
            DialOpts::unknown_peer_id().address(via).build()
        };
        a.dial(opts).unwrap();
        let pinged = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match a.select_next_some().await {
                    SwarmEvent::Behaviour(ping::Event { peer, result: Ok(_), .. }) => break Some(peer),
                    SwarmEvent::OutgoingConnectionError { .. } => break None,
                    _ => {}
                }
            }
        })
        .await
        .expect("neither ping nor dial error within 10 s");
        let v = seen.lock().unwrap().clone();
        assert_no_quic(&v);
        pinged.map(|p| {
            assert_eq!(p, b_id);
            v
        })
    }

    /// What a DPI keys on: QUIC v1 long headers (first bit set, version 0x00000001)
    /// and the fixed bit (0x40) that every QUIC v1 packet carries.
    fn looks_like_quic(wire: &[Vec<u8>]) -> bool {
        let long_v1 = wire
            .iter()
            .any(|d| d.len() > 5 && d[0] & 0xc0 == 0xc0 && d[1..5] == [0, 0, 0, 1]);
        let all_fixed = wire.iter().all(|d| d[0] & 0x40 != 0);
        long_v1 || all_fixed
    }

    fn assert_no_quic(wire: &[Vec<u8>]) {
        assert!(!wire.is_empty(), "no datagrams");
        assert!(!looks_like_quic(wire), "QUIC visible on the wire");
    }

    /// Control: the detector does fire on plain libp2p QUIC.
    #[tokio::test]
    async fn detector_sees_plain_quic() {
        let mut b = libp2p::SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_quic()
            .with_behaviour(|_| ping::Behaviour::default())
            .unwrap()
            .build();
        b.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap()).unwrap();
        let b_port = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = b.select_next_some().await {
                match address.iter().nth(1) {
                    Some(libp2p::multiaddr::Protocol::Udp(p)) => break p,
                    _ => unreachable!(),
                }
            }
        };
        let (pport, seen) = proxy(([127, 0, 0, 1], b_port).into()).await;
        tokio::spawn(async move {
            loop {
                b.select_next_some().await;
            }
        });
        let mut a = libp2p::SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_quic()
            .with_behaviour(|_| ping::Behaviour::default())
            .unwrap()
            .build();
        a.dial(format!("/ip4/127.0.0.1/udp/{pport}/quic-v1").parse::<Multiaddr>().unwrap())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::Behaviour(ping::Event { result: Ok(_), .. }) =
                    a.select_next_some().await
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(looks_like_quic(&seen.lock().unwrap()));
    }

    #[tokio::test]
    async fn quic_through_wire_is_obfuscated_known_peer() {
        let wire = connect(true).await.expect("connected");
        assert!(wire.len() > 8, "too few datagrams: {}", wire.len());
    }

    /// No PeerId → no key → no connection (and still nothing QUIC-like on the wire).
    #[tokio::test]
    async fn dial_without_peer_id_fails() {
        assert!(connect(false).await.is_none());
    }
}
