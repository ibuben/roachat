//! Anchor servers: nodes and services the user adds by hand, from a link, or gets from
//! contacts, for networks where the public ones are out of reach (an office LAN, a
//! national segment such as TAS-IX when international traffic is cut).
//!
//! Three kinds, each written as one short line (the same text in settings, in links
//! and between contacts):
//!
//! - `p2p:<roa1… ID>@<host>:<port>` — a Roachat node (`roachat serve`). It is dialed
//!   directly, kept connected, used for the DHT, as a relay and as a mailbox. The ID is
//!   needed: the obfuscation key and Noise authentication come from it.
//! - `nostr:wss://<host>[:port][/path]` — a Nostr relay (TLS only).
//! - `mqtt:<host>:<port>` — an MQTT broker (TLS only).
//!
//! Unlike the built-in public pools (`transport::select`), anchors are not ranked per
//! drop: every active anchor gets every envelope and watches every drop, so two people
//! who share an anchor meet on it whatever else each of them has configured.
//!
//! A link: `roachat://servers?s=<line>&s=<line>&n=<label>` (lines percent-encoded).

use crate::identity::UserId;
use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use std::net::IpAddr;

/// Servers the user added themselves.
pub const MAX_OWN: usize = 32;
/// Servers in one link or one paste.
pub const MAX_PER_LINK: usize = 8;
/// Servers we tell each contact about (our own enabled ones, first added first).
pub const MAX_SHARE: usize = 8;
/// Servers taken from one contact.
pub const MAX_FROM_CONTACT: usize = 8;
/// Servers taken from all contacts together.
pub const MAX_FROM_CONTACTS: usize = 32;
/// Anchors actually used at once, per kind (own first, then from contacts, newest first).
pub const ACTIVE_P2P: usize = 16;
pub const ACTIVE_NOSTR: usize = 4;
pub const ACTIVE_MQTT: usize = 4;
/// Longest accepted line (a p2p line is about 90 chars).
pub const MAX_LINE: usize = 300;
/// Longest label.
pub const MAX_LABEL: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AnchorKind {
    P2p,
    Nostr,
    Mqtt,
}

impl AnchorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AnchorKind::P2p => "p2p",
            AnchorKind::Nostr => "nostr",
            AnchorKind::Mqtt => "mqtt",
        }
    }
}

/// One anchor server, validated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Anchor {
    pub kind: AnchorKind,
    /// Lower-case DNS name, IPv4, or IPv6 (without brackets).
    pub host: String,
    pub port: u16,
    /// Nostr only: the URL path ("" or "/…").
    pub path: String,
    /// P2P only: the node's Roachat ID.
    pub peer: Option<String>,
}

impl Anchor {
    /// The canonical line; also the anchor's identity in storage.
    pub fn line(&self) -> String {
        let hp = host_port(&self.host, self.port);
        match self.kind {
            AnchorKind::P2p => format!("p2p:{}@{hp}", self.peer.as_deref().unwrap_or_default()),
            AnchorKind::Nostr => format!("nostr:{}", self.url()),
            AnchorKind::Mqtt => format!("mqtt:{hp}"),
        }
    }

    /// Nostr: the WebSocket URL.
    pub fn url(&self) -> String {
        let host = bracket(&self.host);
        if self.port == 443 {
            format!("wss://{host}{}", self.path)
        } else {
            format!("wss://{host}:{}{}", self.port, self.path)
        }
    }

    /// P2P: the node's ID.
    pub fn peer_id(&self) -> Option<UserId> {
        self.peer.as_deref().and_then(|p| UserId::parse(p).ok())
    }

    /// Parses one line (see the module docs). Whitespace around it is ignored.
    pub fn parse(line: &str) -> Result<Anchor> {
        let line = line.trim();
        if line.len() > MAX_LINE {
            bail!("server address is too long");
        }
        let (kind, rest) = line.split_once(':').ok_or_else(|| anyhow!("unknown server address: {line}"))?;
        match kind.to_ascii_lowercase().as_str() {
            "p2p" => {
                let (id, hp) = rest.split_once('@').ok_or_else(|| anyhow!("p2p server needs ID@host:port"))?;
                let id = UserId::parse(id.trim())?.to_string();
                let (host, port) = parse_host_port(hp)?;
                Ok(Anchor { kind: AnchorKind::P2p, host, port, path: String::new(), peer: Some(id) })
            }
            "nostr" => {
                let lower = rest.to_ascii_lowercase();
                if lower.starts_with("ws://") {
                    bail!("only encrypted relays (wss://) are allowed");
                }
                if !lower.starts_with("wss://") {
                    bail!("a Nostr relay address starts with wss://");
                }
                let after = &rest[6..];
                let (hp, path) = match after.find('/') {
                    Some(i) => (&after[..i], &after[i..]),
                    None => (after, ""),
                };
                let (host, port) = if hp.contains(':') && !hp.ends_with(']') {
                    parse_host_port(hp)?
                } else {
                    (parse_host(hp)?, 443)
                };
                let path = path.trim_end_matches('/');
                if path.len() > 100
                    || !path.chars().all(|c| c.is_ascii_alphanumeric() || "/-._~".contains(c))
                {
                    bail!("bad relay path");
                }
                Ok(Anchor { kind: AnchorKind::Nostr, host, port, path: path.to_string(), peer: None })
            }
            "mqtt" | "mqtts" => {
                let (host, port) = parse_host_port(rest)?;
                if port == 1883 {
                    // CLAUDE.md: plain MQTT is readable by any DPI; this port is never TLS.
                    bail!("port 1883 is plain MQTT; use the broker's TLS port (usually 8883)");
                }
                Ok(Anchor { kind: AnchorKind::Mqtt, host, port, path: String::new(), peer: None })
            }
            _ => bail!("unknown server type “{kind}” (p2p, nostr or mqtt)"),
        }
    }
}

fn bracket(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn host_port(host: &str, port: u16) -> String {
    format!("{}:{port}", bracket(host))
}

fn parse_host_port(s: &str) -> Result<(String, u16)> {
    let s = s.trim();
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, p) = rest.split_once("]:").ok_or_else(|| anyhow!("bad address {s}: [IPv6]:port expected"))?;
        (h, p)
    } else {
        s.rsplit_once(':').ok_or_else(|| anyhow!("bad address {s}: host:port expected"))?
    };
    let port: u16 = port.parse().map_err(|_| anyhow!("bad port in {s}"))?;
    if port == 0 {
        bail!("bad port in {s}");
    }
    Ok((parse_host(host)?, port))
}

/// A DNS name or an IP address that can be a server: not loopback, unspecified,
/// multicast or broadcast. Private addresses are fine (LAN servers).
fn parse_host(h: &str) -> Result<String> {
    let h = h.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = h.parse::<IpAddr>() {
        let bad = match ip {
            IpAddr::V4(v) => v.is_loopback() || v.is_unspecified() || v.is_multicast() || v.is_broadcast(),
            IpAddr::V6(v) => v.is_loopback() || v.is_unspecified() || v.is_multicast(),
        };
        if bad {
            bail!("{h} cannot be a server address");
        }
        return Ok(ip.to_string());
    }
    let h = h.to_ascii_lowercase();
    let ok = !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && h.chars().any(|c| c.is_ascii_alphabetic());
    if !ok {
        bail!("bad host name {h}");
    }
    if h == "localhost" || h.ends_with(".localhost") {
        bail!("{h} cannot be a server address");
    }
    Ok(h)
}

/// A label: printable, no invisible characters, at most `MAX_LABEL` chars.
pub fn clean_label(s: &str) -> String {
    let c = crate::profile::clean_file_name(s);
    let c: String = c.chars().take(MAX_LABEL).collect();
    if c == "file" && !s.trim().eq_ignore_ascii_case("file") {
        String::new()
    } else {
        c
    }
}

/// What the user pasted or a link carried: the servers and an optional label.
#[derive(Clone, Debug, Serialize)]
pub struct Batch {
    pub servers: Vec<Anchor>,
    pub label: String,
}

/// Parses a `roachat://servers?...` link, or plain lines (newline, space or comma
/// separated). At most `MAX_PER_LINK` servers; duplicates are dropped.
pub fn parse_batch(text: &str) -> Result<Batch> {
    let text = text.trim();
    let mut label = String::new();
    let mut lines: Vec<String> = Vec::new();
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("roachat:") {
        let rest = &text["roachat:".len()..];
        let rest = rest.trim_start_matches('/');
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        if !path.trim_end_matches('/').eq_ignore_ascii_case("servers") {
            bail!("not a server link");
        }
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = percent_decode(v)?;
            match k {
                "s" => lines.push(v),
                "n" => label = clean_label(&v),
                _ => {}
            }
        }
    } else {
        lines = text
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
    }
    if lines.is_empty() {
        bail!("no servers given");
    }
    if lines.len() > MAX_PER_LINK {
        bail!("too many servers at once (at most {MAX_PER_LINK})");
    }
    let mut servers: Vec<Anchor> = Vec::new();
    for l in &lines {
        let a = Anchor::parse(l)?;
        if !servers.contains(&a) {
            servers.push(a);
        }
    }
    Ok(Batch { servers, label })
}

/// A link that adds these servers when opened (the app asks first).
pub fn link(servers: &[Anchor], label: &str) -> String {
    let mut out = String::from("roachat://servers?");
    let mut first = true;
    for a in servers.iter().take(MAX_PER_LINK) {
        if !first {
            out.push('&');
        }
        first = false;
        out.push_str("s=");
        out.push_str(&percent_encode(&a.line()));
    }
    let label = clean_label(label);
    if !label.is_empty() {
        out.push_str("&n=");
        out.push_str(&percent_encode(&label));
    }
    out
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3).ok_or_else(|| anyhow!("bad link"))?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| anyhow!("bad link"))?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| anyhow!("bad link"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    fn id() -> String {
        Identity::generate().id().to_string()
    }

    #[test]
    fn lines_roundtrip() {
        let me = id();
        for l in [
            format!("p2p:{me}@10.0.0.5:4001"),
            format!("p2p:{me}@[2001:db8::1]:4001"),
            format!("p2p:{me}@anchor.example.uz:4001"),
            "nostr:wss://relay.example.uz".to_string(),
            "nostr:wss://relay.example.uz:7447/nostr".to_string(),
            "mqtt:mq.example.uz:8883".to_string(),
        ] {
            let a = Anchor::parse(&l).unwrap();
            assert_eq!(a.line(), l);
            assert_eq!(Anchor::parse(&a.line()).unwrap(), a);
        }
    }

    #[test]
    fn bad_addresses_are_refused() {
        let me = id();
        for l in [
            "nostr:ws://relay.example.uz".to_string(),
            "mqtt:mq.example.uz:1883".to_string(),
            "mqtt:mq.example.uz".to_string(),
            "mqtt:127.0.0.1:8883".to_string(),
            "mqtt:localhost:8883".to_string(),
            "mqtt:0.0.0.0:8883".to_string(),
            "mqtt:224.0.0.1:8883".to_string(),
            format!("p2p:{me}@[::1]:4001"),
            "p2p:roa1nope@10.0.0.1:4001".to_string(),
            format!("p2p:{me}@10.0.0.1:0"),
            format!("p2p:{me}@10.0.0.1"),
            "nostr:wss://relay.example.uz/a?b".to_string(),
            "nostr:wss://bad_host/".to_string(),
            "http://example.com".to_string(),
            "x".repeat(MAX_LINE + 1),
        ] {
            assert!(Anchor::parse(&l).is_err(), "{l}");
        }
        // LAN addresses are fine.
        assert!(Anchor::parse("mqtt:192.168.1.10:8883").is_ok());
    }

    #[test]
    fn links_roundtrip_and_are_capped() {
        let me = id();
        let servers = vec![
            Anchor::parse(&format!("p2p:{me}@10.0.0.5:4001")).unwrap(),
            Anchor::parse("nostr:wss://relay.example.uz/nostr").unwrap(),
        ];
        let l = link(&servers, "TAS-IX узел");
        assert!(l.starts_with("roachat://servers?s="));
        let b = parse_batch(&l).unwrap();
        assert_eq!(b.servers, servers);
        assert_eq!(b.label, "TAS-IX узел");
        // Plain lines work too, duplicates collapse.
        let b = parse_batch("mqtt:mq.example.uz:8883, mqtt:MQ.example.uz:8883\nnostr:wss://r.example.uz").unwrap();
        assert_eq!(b.servers.len(), 2);
        let many = (0..=MAX_PER_LINK).map(|i| format!("mqtt:m{i}.example.uz:8883")).collect::<Vec<_>>().join(" ");
        assert!(parse_batch(&many).is_err());
        assert!(parse_batch("roachat://other?s=x").is_err());
        assert!(parse_batch("roachat://servers?s=%ZZ").is_err());
    }

    #[test]
    fn labels_are_cleaned() {
        assert_eq!(clean_label("  Офис\u{202E}  "), "Офис");
        assert_eq!(clean_label(&"я".repeat(100)).chars().count(), MAX_LABEL);
        assert_eq!(clean_label("..."), "");
    }
}
