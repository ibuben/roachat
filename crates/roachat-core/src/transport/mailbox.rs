//! Mailbox storage on a P2P node (SPEC.md §10.4, stage 1b).
//!
//! Every desktop node keeps envelopes for offline recipients that happen to be
//! close (in Kademlia terms) to the recipient's mailbox key. Entries are bound to
//! the recipient: only the recipient's own PeerId may fetch or delete them.

use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

/// How long a mailbox keeps an envelope.
pub const TTL_SECS: u64 = 7 * 24 * 3600;
/// Days a recipient looks back when fetching.
pub const FETCH_DAYS: u64 = 8;
/// Quotas of a mailbox store. An ordinary node keeps a little for others; an anchor
/// node (`transport::server`) much more.
#[derive(Clone, Copy, Debug)]
pub struct MailboxLimits {
    pub total: i64,
    pub per_key: i64,
    pub per_sender_hour: i64,
}

impl Default for MailboxLimits {
    fn default() -> Self {
        MailboxLimits { total: 50_000, per_key: 2_000, per_sender_hour: 600 } // ≈ 50 MB
    }
}
pub const FETCH_PAGE: usize = 200;

pub fn day_of(t: u64) -> u64 {
    t / 86_400
}

/// Mailbox key of a recipient for a given day. Also the Kademlia key that
/// selects which nodes act as the mailbox.
pub fn mbox_key(recipient: &[u8; 32], day: u64) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"roachat/mbox/v0");
    h.update(recipient);
    h.update(day.to_be_bytes());
    h.finalize().to_vec()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MboxItem {
    pub id: u64,
    #[serde(with = "serde_bytes")]
    pub from: Vec<u8>,
    pub drop: String,
    pub epoch: u64,
    #[serde(with = "serde_bytes")]
    pub envelope: Vec<u8>,
}

pub struct MailboxStore {
    conn: Connection,
    limits: MailboxLimits,
}

impl MailboxStore {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, MailboxLimits::default())
    }

    pub fn open_with(path: &Path, limits: MailboxLimits) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS items(
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                key BLOB NOT NULL, sender BLOB NOT NULL, drop_id TEXT NOT NULL,
                epoch INTEGER NOT NULL, env BLOB NOT NULL, env_hash BLOB NOT NULL UNIQUE,
                stored_at INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS items_by_key ON items(key, id);
             CREATE INDEX IF NOT EXISTS items_by_sender ON items(sender, stored_at);",
        )?;
        Ok(Self { conn, limits })
    }

    /// Returns Ok(true) if stored (or already present), Ok(false) if refused by quota.
    pub fn store(&self, key: &[u8], sender: &[u8; 32], drop: &str, epoch: u64, env: &[u8], now: u64) -> Result<bool> {
        let total: i64 = self.conn.query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))?;
        if total >= self.limits.total {
            return Ok(false);
        }
        let per_key: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM items WHERE key=?1", [key], |r| r.get(0))?;
        if per_key >= self.limits.per_key {
            return Ok(false);
        }
        let per_sender: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM items WHERE sender=?1 AND stored_at>?2",
            params![&sender[..], now.saturating_sub(3600)],
            |r| r.get(0),
        )?;
        if per_sender >= self.limits.per_sender_hour {
            return Ok(false);
        }
        let hash = Sha256::digest(env).to_vec();
        self.conn.execute(
            "INSERT OR IGNORE INTO items(key, sender, drop_id, epoch, env, env_hash, stored_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![key, &sender[..], drop, epoch, env, hash, now],
        )?;
        Ok(true)
    }

    /// Up to `FETCH_PAGE` items with id > `after`; the bool says whether more remain.
    pub fn fetch(&self, key: &[u8], after: u64) -> Result<(Vec<MboxItem>, bool)> {
        let mut st = self.conn.prepare(
            "SELECT id, sender, drop_id, epoch, env FROM items WHERE key=?1 AND id>?2 ORDER BY id LIMIT ?3",
        )?;
        let rows = st.query_map(params![key, after, FETCH_PAGE as i64 + 1], |r| {
            Ok(MboxItem {
                id: r.get(0)?,
                from: r.get(1)?,
                drop: r.get(2)?,
                epoch: r.get(3)?,
                envelope: r.get(4)?,
            })
        })?;
        let mut items: Vec<MboxItem> = rows.collect::<Result<_, _>>()?;
        let more = items.len() > FETCH_PAGE;
        items.truncate(FETCH_PAGE);
        Ok((items, more))
    }

    pub fn delete(&self, key: &[u8], ids: &[u64]) -> Result<u32> {
        let mut n = 0;
        for id in ids {
            n += self
                .conn
                .execute("DELETE FROM items WHERE key=?1 AND id=?2", params![key, id])? as u32;
        }
        Ok(n)
    }

    pub fn expire(&self, now: u64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM items WHERE stored_at<?1",
            [now.saturating_sub(TTL_SECS)],
        )?;
        Ok(())
    }

    pub fn count(&self) -> u64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_fetch_delete() {
        let dir = std::env::temp_dir().join(format!("rch-mbox-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mailbox.db");
        let _ = std::fs::remove_file(&path);
        let m = MailboxStore::open(&path).unwrap();
        let key = mbox_key(&[1; 32], 100);
        assert!(m.store(&key, &[2; 32], "d1", 5, &[9; 1024], 1000).unwrap());
        assert!(m.store(&key, &[2; 32], "d1", 5, &[9; 1024], 1000).unwrap()); // duplicate ignored
        assert!(m.store(&key, &[2; 32], "d2", 6, &[8; 1024], 1000).unwrap());
        let (items, more) = m.fetch(&key, 0).unwrap();
        assert_eq!(items.len(), 2);
        assert!(!more);
        assert!(m.fetch(&mbox_key(&[3; 32], 100), 0).unwrap().0.is_empty());
        assert_eq!(m.delete(&key, &[items[0].id]).unwrap(), 1);
        assert_eq!(m.count(), 1);
        m.expire(1000 + TTL_SECS + 1).unwrap();
        assert_eq!(m.count(), 0);
        drop(m);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
