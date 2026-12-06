//! Policy of a dedicated anchor node (`roachat serve`): who may use it and how much.
//!
//! Two files in the node's data directory:
//!
//! - `server.conf` — `key = value` lines: the access mode and the quotas. Written with
//!   the defaults on first start. Unknown keys and bad values stop the node: a typo
//!   must never leave a closed server open. Read at start.
//! - `allow.txt` — the IDs allowed on a closed server, one per line (`roa1… note`,
//!   `#` starts a comment). Re-read while running: removing an ID cuts that client off
//!   within seconds. A broken file keeps the previous list (and says so).
//!
//! `access = closed`: only allowed IDs can connect at all (everyone else is refused
//! right after the handshake), so strangers get no relay, no mailbox and no DHT; the
//! node also stays out of the public BitTorrent DHT and mDNS. `access = open`: anyone,
//! within the quotas (per ID, and per IP against many throwaway IDs).

use crate::identity::UserId;
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONF: &str = "server.conf";
pub const ALLOW: &str = "allow.txt";

#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    /// Envelopes kept for offline recipients, all together (1 KiB each).
    pub mailbox_total: u64,
    /// Envelopes kept for one recipient per day.
    pub mailbox_per_recipient: u64,
    /// Envelopes one sender may leave per hour.
    pub mailbox_per_sender_hour: u64,
    /// Clients holding a relay slot at once.
    pub relay_reservations: u64,
    /// Relayed connections at once, all together and per client.
    pub relay_circuits: u64,
    pub relay_circuits_per_peer: u64,
    /// New relayed connections a client may open per hour.
    pub relay_circuits_per_peer_hour: u64,
    /// One relayed connection ends after this much data or time.
    pub relay_circuit_mb: u64,
    pub relay_circuit_minutes: u64,
    /// Files kept for offline recipients (encrypted, deleted when fetched or after 7 days).
    pub files_total_mb: u64,
    pub files_per_sender_day_mb: u64,
    pub files_per_recipient_mb: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            mailbox_total: 1_000_000,
            mailbox_per_recipient: 5_000,
            mailbox_per_sender_hour: 600,
            relay_reservations: 4096,
            relay_circuits: 4096,
            relay_circuits_per_peer: 32,
            relay_circuits_per_peer_hour: 600,
            relay_circuit_mb: 256,
            relay_circuit_minutes: 60,
            files_total_mb: 10 * 1024,
            files_per_sender_day_mb: 1024,
            files_per_recipient_mb: 2048,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Only IDs in `allow.txt` may connect.
    pub closed: bool,
    pub limits: Limits,
    pub dir: PathBuf,
}

impl ServerConfig {
    pub fn allow_path(&self) -> PathBuf {
        self.dir.join(ALLOW)
    }

    /// Relay limits from the quotas. Per-IP rate limits only on an open server (against
    /// throwaway IDs); a closed one knows its clients, who may share one NAT address.
    pub fn relay_config(&self) -> libp2p::relay::Config {
        use std::num::NonZeroU32;
        let l = &self.limits;
        let n = |v: u64| NonZeroU32::new(v.clamp(1, u32::MAX as u64) as u32).expect("not zero");
        let mut c = libp2p::relay::Config {
            max_reservations: l.relay_reservations as usize,
            max_reservations_per_peer: 4,
            reservation_duration: Duration::from_secs(3600),
            reservation_rate_limiters: Vec::new(),
            max_circuits: l.relay_circuits as usize,
            max_circuits_per_peer: l.relay_circuits_per_peer as usize,
            max_circuit_duration: Duration::from_secs(l.relay_circuit_minutes * 60),
            max_circuit_bytes: l.relay_circuit_mb * 1024 * 1024,
            circuit_src_rate_limiters: Vec::new(),
        }
        .reservation_rate_per_peer(n(60), Duration::from_secs(3600))
        .circuit_src_per_peer(n(l.relay_circuits_per_peer_hour), Duration::from_secs(3600));
        if !self.closed {
            c = c
                .reservation_rate_per_ip(n(120), Duration::from_secs(60))
                .circuit_src_per_ip(n(l.relay_circuits_per_peer_hour.saturating_mul(4)), Duration::from_secs(3600));
        }
        c
    }
}

fn default_conf_text() -> String {
    let l = Limits::default();
    format!(
        "# Roachat anchor node settings. Restart the node after changing this file.\n\
         #\n\
         # access = open    anyone may use the node, within the quotas below\n\
         # access = closed  only the IDs listed in allow.txt may connect at all\n\
         access = open\n\
         \n\
         # Offline mail (envelopes of 1 KiB, kept 7 days)\n\
         mailbox_total = {}\n\
         mailbox_per_recipient = {}\n\
         mailbox_per_sender_hour = {}\n\
         \n\
         # Relay (connects clients that cannot reach each other directly; files go through it)\n\
         relay_reservations = {}\n\
         relay_circuits = {}\n\
         relay_circuits_per_peer = {}\n\
         relay_circuits_per_peer_hour = {}\n\
         relay_circuit_mb = {}\n\
         relay_circuit_minutes = {}\n\
         \n\
         # Files for offline recipients (encrypted; the node cannot read them; kept 7 days)\n\
         files_total_mb = {}\n\
         files_per_sender_day_mb = {}\n\
         files_per_recipient_mb = {}\n",
        l.mailbox_total,
        l.mailbox_per_recipient,
        l.mailbox_per_sender_hour,
        l.relay_reservations,
        l.relay_circuits,
        l.relay_circuits_per_peer,
        l.relay_circuits_per_peer_hour,
        l.relay_circuit_mb,
        l.relay_circuit_minutes,
        l.files_total_mb,
        l.files_per_sender_day_mb,
        l.files_per_recipient_mb,
    )
}

/// Parses `server.conf`. Every key is optional (defaults), but unknown keys and bad
/// values are errors, with the line number.
pub fn parse_conf(text: &str) -> Result<(bool, Limits)> {
    let mut closed = false;
    let mut l = Limits::default();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let at = || format!("{CONF} line {}", i + 1);
        let (k, v) = line.split_once('=').ok_or_else(|| anyhow!("{}: expected key = value", at()))?;
        let (k, v) = (k.trim(), v.trim());
        if k == "access" {
            closed = match v {
                "open" => false,
                "closed" => true,
                _ => bail!("{}: access is open or closed", at()),
            };
            continue;
        }
        let num: u64 = v.parse().map_err(|_| anyhow!("{}: {k} must be a whole number", at()))?;
        let (slot, min, max): (&mut u64, u64, u64) = match k {
            "mailbox_total" => (&mut l.mailbox_total, 0, 100_000_000),
            "mailbox_per_recipient" => (&mut l.mailbox_per_recipient, 0, 1_000_000),
            "mailbox_per_sender_hour" => (&mut l.mailbox_per_sender_hour, 0, 1_000_000),
            "relay_reservations" => (&mut l.relay_reservations, 0, 1_000_000),
            "relay_circuits" => (&mut l.relay_circuits, 0, 1_000_000),
            "relay_circuits_per_peer" => (&mut l.relay_circuits_per_peer, 0, 10_000),
            "relay_circuits_per_peer_hour" => (&mut l.relay_circuits_per_peer_hour, 1, 1_000_000),
            "relay_circuit_mb" => (&mut l.relay_circuit_mb, 1, 100_000),
            "relay_circuit_minutes" => (&mut l.relay_circuit_minutes, 1, 7 * 24 * 60),
            "files_total_mb" => (&mut l.files_total_mb, 0, 100_000_000),
            "files_per_sender_day_mb" => (&mut l.files_per_sender_day_mb, 0, 1_000_000),
            "files_per_recipient_mb" => (&mut l.files_per_recipient_mb, 0, 1_000_000),
            _ => bail!("{}: unknown setting {k}", at()),
        };
        if num < min || num > max {
            bail!("{}: {k} must be between {min} and {max}", at());
        }
        *slot = num;
    }
    Ok((closed, l))
}

/// Reads `server.conf` from `dir`, writing it with the defaults if missing.
pub fn load(dir: &Path) -> Result<ServerConfig> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(CONF);
    if !path.exists() {
        std::fs::write(&path, default_conf_text()).with_context(|| format!("writing {}", path.display()))?;
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let (closed, limits) = parse_conf(&text)?;
    Ok(ServerConfig { closed, limits, dir: dir.to_path_buf() })
}

/// Sets `access = open|closed` in `server.conf`, keeping the rest of the file.
pub fn set_access(dir: &Path, closed: bool) -> Result<()> {
    load(dir)?;
    let path = dir.join(CONF);
    let text = std::fs::read_to_string(&path)?;
    let value = if closed { "closed" } else { "open" };
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            let key = l.split('#').next().unwrap_or("").split('=').next().unwrap_or("").trim();
            if key == "access" && !found {
                found = true;
                format!("access = {value}")
            } else {
                l.to_string()
            }
        })
        .collect();
    if !found {
        out.insert(0, format!("access = {value}"));
    }
    std::fs::write(&path, out.join("\n") + "\n")?;
    Ok(())
}

/// One entry of `allow.txt`.
#[derive(Clone, Debug, PartialEq)]
pub struct Allowed {
    pub id: UserId,
    pub note: String,
}

/// Parses `allow.txt`: `roa1… [note]` per line, `#` comments. Bad IDs are errors
/// (with the line number), not skipped: the admin should know the list is not applied.
pub fn parse_allow(text: &str) -> Result<Vec<Allowed>> {
    let mut v: Vec<Allowed> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (id, note) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let id = UserId::parse(id).with_context(|| format!("{ALLOW} line {}", i + 1))?;
        if !v.iter().any(|a| a.id == id) {
            v.push(Allowed { id, note: note.trim().to_string() });
        }
    }
    Ok(v)
}

/// The allow list; empty if the file does not exist.
pub fn read_allow(dir: &Path) -> Result<Vec<Allowed>> {
    match std::fs::read_to_string(dir.join(ALLOW)) {
        Ok(t) => parse_allow(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Adds an ID to `allow.txt` (keeps comments and the other lines). False if it was there.
pub fn allow_add(dir: &Path, id: &UserId, note: &str) -> Result<bool> {
    if read_allow(dir)?.iter().any(|a| a.id == *id) {
        return Ok(false);
    }
    let path = dir.join(ALLOW);
    let mut text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        "# IDs allowed on this node when access = closed (server.conf). One per line, a note after it.\n".into()
    });
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let note: String = note.chars().filter(|c| !c.is_control() && *c != '#').take(80).collect();
    text.push_str(&format!("{id} {}\n", note.trim()));
    write_atomic(&path, &text)?;
    Ok(true)
}

/// Removes an ID from `allow.txt`. False if it was not there.
pub fn allow_remove(dir: &Path, id: &UserId) -> Result<bool> {
    let path = dir.join(ALLOW);
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(false) };
    let mut removed = false;
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            let first = l.split('#').next().unwrap_or("").split_whitespace().next().unwrap_or("");
            let hit = UserId::parse(first).is_ok_and(|x| x == *id);
            removed |= hit;
            !hit
        })
        .collect();
    if removed {
        write_atomic(&path, &(kept.join("\n") + "\n"))?;
    }
    Ok(removed)
}

/// Write then rename: the running node never reads a half-written list.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn conf_is_strict() {
        let (closed, l) = parse_conf(&default_conf_text()).unwrap();
        assert!(!closed);
        assert_eq!(l, Limits::default());
        let (closed, l) = parse_conf("access = closed # staff only\nrelay_circuit_mb = 50").unwrap();
        assert!(closed);
        assert_eq!(l.relay_circuit_mb, 50);
        for bad in ["acess = closed", "access = close", "relay_circuit_mb = 0", "relay_circuit_mb = lots", "garbage"] {
            assert!(parse_conf(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn allow_list_edits() {
        let dir = std::env::temp_dir().join(format!("rch-allow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (Identity::generate().id(), Identity::generate().id());
        assert!(read_allow(&dir).unwrap().is_empty());
        assert!(allow_add(&dir, &a, "Иван, бухгалтерия").unwrap());
        assert!(!allow_add(&dir, &a, "again").unwrap());
        assert!(allow_add(&dir, &b, "").unwrap());
        let list = read_allow(&dir).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].note, "Иван, бухгалтерия");
        assert!(allow_remove(&dir, &a).unwrap());
        assert_eq!(read_allow(&dir).unwrap(), vec![Allowed { id: b, note: String::new() }]);
        // A broken line is an error, not silently dropped.
        std::fs::write(dir.join(ALLOW), "roa1broken\n").unwrap();
        assert!(read_allow(&dir).is_err());
        // Access mode is switched in place.
        set_access(&dir, true).unwrap();
        assert!(load(&dir).unwrap().closed);
        set_access(&dir, false).unwrap();
        assert!(!load(&dir).unwrap().closed);
    }
}
