//! TCP counterpart of `obfs.rs`: the whole libp2p TCP session (multistream-select,
//! Noise, Yamux) is wrapped in a ChaCha20 keystream, so the plaintext
//! `/multistream/1.0.0\n/noise\n` that opens every libp2p TCP connection never
//! reaches the wire.
//!
//! Each direction starts with `salt(12) ‖ E(tag(4) = 0)` and continues with
//! `E(data)`, where `E` is ChaCha20(K, salt) and `K` is the *listener's* key
//! ([`super::obfs::peer_key`]): the dialer knows it from the PeerId it dials, the
//! listener uses its own. With DCUtR TCP hole punching both sides dial; the side with
//! `role_override = Listener` acts as listener, so both still agree on one key.
//! A dial without a PeerId cannot be keyed and fails.
//!
//! A peer that sends a wrong tag (a probe, a non-Roachat client) gets no answer: we
//! never write before the remote's header has been verified on the listening side.

use super::obfs::peer_key;
use chacha20::cipher::{KeyIvInit, StreamCipher};
use chacha20::ChaCha20;
use futures_util::io::{AsyncRead, AsyncWrite};
use libp2p::core::{ConnectedPoint, Endpoint};
use libp2p::multiaddr::Protocol;
use libp2p::PeerId;
use rand::{rngs::OsRng, RngCore};
use std::io;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

const SALT: usize = 12;
const TAG: usize = 4;
const HEADER: usize = SALT + TAG;

type Key = [u8; 32];

fn cipher(key: &Key, salt: &[u8; SALT]) -> ChaCha20 {
    ChaCha20::new(key.into(), salt.into())
}

/// Picks the key for a new connection, or refuses it.
pub fn key_for(local: &PeerId, endpoint: &ConnectedPoint) -> io::Result<Key> {
    match endpoint {
        ConnectedPoint::Listener { .. } => Ok(peer_key(local)),
        ConnectedPoint::Dialer {
            role_override: Endpoint::Listener,
            ..
        } => Ok(peer_key(local)),
        ConnectedPoint::Dialer { address, .. } => match address.iter().last() {
            Some(Protocol::P2p(peer)) => Ok(peer_key(&peer)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "obfuscated TCP needs the remote PeerId in the address",
            )),
        },
    }
}

/// Obfuscated stream. Reading verifies the remote's header first; writing sends our
/// header with the first data.
pub struct ObfsStream<S> {
    inner: S,
    key: Key,
    /// Listener side: hold writes until the dialer proved it knows the key.
    wait_before_write: bool,
    // Reading.
    rx: Option<ChaCha20>,
    rx_header: [u8; HEADER],
    rx_header_len: usize,
    // Writing.
    tx: Option<ChaCha20>,
    out: Vec<u8>,
    out_pos: usize,
}

impl<S> ObfsStream<S> {
    pub fn new(inner: S, key: Key, is_listener: bool) -> Self {
        Self {
            inner,
            key,
            wait_before_write: is_listener,
            rx: None,
            rx_header: [0; HEADER],
            rx_header_len: 0,
            tx: None,
            out: Vec::new(),
            out_pos: 0,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> ObfsStream<S> {
    /// Reads and checks the remote header; Ready(Ok) once the stream is keyed.
    fn poll_rx_header(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.rx.is_none() {
            let n = ready!(Pin::new(&mut self.inner).poll_read(cx, &mut self.rx_header[self.rx_header_len..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            self.rx_header_len += n;
            if self.rx_header_len == HEADER {
                let salt: [u8; SALT] = self.rx_header[..SALT].try_into().expect("12 bytes");
                let mut c = cipher(&self.key, &salt);
                let mut tag = [0u8; TAG];
                tag.copy_from_slice(&self.rx_header[SALT..]);
                c.apply_keystream(&mut tag);
                if tag != [0u8; TAG] {
                    if super::p2p::debug_on() {
                        eprintln!("[p2p] obfs tcp: wrong tag, key {}", hex::encode(&self.key[..4]));
                    }
                    // Not one of us: never answer. Stall the read side; the remote
                    // sees an open, silent connection until it gives up.
                    return Poll::Pending;
                }
                self.rx = Some(c);
                self.wait_before_write = false;
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_flush_out(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.out_pos < self.out.len() {
            let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.out[self.out_pos..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.out_pos += n;
        }
        self.out.clear();
        self.out_pos = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for ObfsStream<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        ready!(this.poll_rx_header(cx))?;
        let n = ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        this.rx.as_mut().expect("keyed").apply_keystream(&mut buf[..n]);
        Poll::Ready(Ok(n))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for ObfsStream<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if this.wait_before_write {
            ready!(this.poll_rx_header(cx))?;
        }
        ready!(this.poll_flush_out(cx))?;
        if this.tx.is_none() {
            let mut salt = [0u8; SALT];
            OsRng.fill_bytes(&mut salt);
            let mut c = cipher(&this.key, &salt);
            let mut tag = [0u8; TAG];
            c.apply_keystream(&mut tag);
            this.out.extend_from_slice(&salt);
            this.out.extend_from_slice(&tag);
            this.tx = Some(c);
        }
        let start = this.out.len();
        this.out.extend_from_slice(buf);
        this.tx.as_mut().expect("keyed").apply_keystream(&mut this.out[start..]);
        // Data is accepted once buffered; poll_flush pushes the rest out.
        let _ = this.poll_flush_out(cx)?;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        ready!(this.poll_flush_out(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        ready!(this.poll_flush_out(cx))?;
        Pin::new(&mut this.inner).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use libp2p::{identity, ping, swarm::dial_opts::DialOpts, swarm::SwarmEvent, Multiaddr, Swarm};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn swarm(obfuscated: bool) -> Swarm<ping::Behaviour> {
        let b = libp2p::SwarmBuilder::with_existing_identity(identity::Keypair::generate_ed25519()).with_tokio();
        let behaviour = |_: &identity::Keypair| ping::Behaviour::new(ping::Config::new().with_interval(Duration::from_millis(200)));
        let cfg = |c: libp2p::swarm::Config| c.with_idle_connection_timeout(Duration::from_secs(10));
        if obfuscated {
            b.with_other_transport(crate::transport::p2p::tcp_transport).unwrap()
                .with_behaviour(behaviour).unwrap().with_swarm_config(cfg).build()
        } else {
            b.with_tcp(Default::default(), libp2p::noise::Config::new, libp2p::yamux::Config::default).unwrap()
                .with_behaviour(behaviour).unwrap().with_swarm_config(cfg).build()
        }
    }

    /// TCP relay to `target` recording all bytes in both directions.
    async fn proxy(target: u16) -> (u16, Arc<Mutex<Vec<u8>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                let s = TcpStream::connect(("127.0.0.1", target)).await.unwrap();
                let (cr, cw) = c.into_split();
                let (sr, sw) = s.into_split();
                for (mut r, mut w) in [
                    (Box::new(cr) as Box<dyn tokio::io::AsyncRead + Unpin + Send>, Box::new(sw) as Box<dyn tokio::io::AsyncWrite + Unpin + Send>),
                    (Box::new(sr), Box::new(cw)),
                ] {
                    let log = log.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 16384];
                        while let Ok(n) = r.read(&mut buf).await {
                            if n == 0 { break; }
                            log.lock().unwrap().extend_from_slice(&buf[..n]);
                            if w.write_all(&buf[..n]).await.is_err() { break; }
                        }
                    });
                }
            }
        });
        (port, seen)
    }

    async fn listen(mut s: Swarm<ping::Behaviour>) -> (u16, libp2p::PeerId) {
        s.listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap()).unwrap();
        let port = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = s.select_next_some().await {
                match address.iter().nth(1) {
                    Some(libp2p::multiaddr::Protocol::Tcp(p)) => break p,
                    _ => unreachable!(),
                }
            }
        };
        let id = *s.local_peer_id();
        tokio::spawn(async move { loop { s.select_next_some().await; } });
        (port, id)
    }

    /// Returns (pinged?, bytes seen on the wire).
    async fn run(obfuscated: bool, with_peer_id: bool) -> (bool, Vec<u8>) {
        let (port, id) = listen(swarm(obfuscated)).await;
        let (pport, seen) = proxy(port).await;
        let mut a = swarm(obfuscated);
        let via: Multiaddr = format!("/ip4/127.0.0.1/tcp/{pport}").parse().unwrap();
        let opts = if with_peer_id {
            DialOpts::peer_id(id).addresses(vec![via]).build()
        } else {
            DialOpts::unknown_peer_id().address(via).build()
        };
        a.dial(opts).unwrap();
        let ok = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match a.select_next_some().await {
                    SwarmEvent::Behaviour(ping::Event { peer, result: Ok(_), .. }) => break peer == id,
                    SwarmEvent::OutgoingConnectionError { .. } => break false,
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or(false);
        let v = seen.lock().unwrap().clone();
        (ok, v)
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    #[tokio::test]
    async fn control_plain_tcp_shows_multistream() {
        let (ok, wire) = run(false, true).await;
        assert!(ok);
        assert!(contains(&wire, b"/multistream/1.0.0"));
    }

    #[tokio::test]
    async fn obfuscated_tcp_hides_multistream() {
        let (ok, wire) = run(true, true).await;
        assert!(ok, "no ping over obfuscated TCP");
        assert!(wire.len() > 500, "too little traffic: {}", wire.len());
        for s in [&b"/multistream"[..], b"/noise", b"/yamux", b"/ipfs/ping"] {
            assert!(!contains(&wire, s), "{} visible", String::from_utf8_lossy(s));
        }
    }

    #[tokio::test]
    async fn obfuscated_tcp_needs_peer_id() {
        let (ok, wire) = run(true, false).await;
        assert!(!ok);
        assert!(wire.is_empty(), "something was sent without a key");
    }

    /// A probe (wrong key / random bytes) gets no answer at all.
    #[tokio::test]
    async fn probe_gets_silence() {
        let (port, _) = listen(swarm(true)).await;
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"/multistream/1.0.0\n/noise\n random probe bytes").await.unwrap();
        let mut buf = [0u8; 64];
        let r = tokio::time::timeout(Duration::from_secs(2), c.read(&mut buf)).await;
        assert!(r.is_err(), "listener answered a probe: {r:?}");
    }
}
