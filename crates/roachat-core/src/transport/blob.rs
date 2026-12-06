//! Files for offline recipients, kept on anchor nodes (`roachat serve`).
//!
//! When a file cannot be handed over peer to peer, the sender encrypts it with a fresh
//! random key (XChaCha20-Poly1305, chunk by chunk), uploads the ciphertext to one of
//! its anchor nodes for that recipient, and tells the recipient in an ordinary
//! end-to-end envelope (`Kind::FileNotice`): which anchor, which blob, the key, the
//! size and the name. The anchor sees only ciphertext, its size and who it is for;
//! only the recipient may fetch it, and it is deleted once fetched (or after 7 days).
//!
//! Chunk nonces carry the blob id, the chunk index and a "last chunk" flag, so the
//! anchor cannot reorder, swap between blobs or cut a file short without the
//! recipient noticing.

use crate::profile::{CHUNK, MAX_FILE};
use anyhow::{anyhow, bail, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload as AeadPayload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Kept this long, fetched or not.
pub const TTL_SECS: u64 = 7 * 24 * 3600;
/// An upload not finished in this time is dropped.
const UPLOAD_TTL: u64 = 3600;
const TAG: usize = 16;
const AAD: &[u8] = b"roachat/blob/v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BlobReq {
    /// One chunk of a blob for `recipient`, in order (index 0 starts it).
    Put {
        #[serde(with = "serde_bytes")]
        id: Vec<u8>,
        #[serde(with = "serde_bytes")]
        recipient: Vec<u8>,
        /// Plaintext size of the whole file.
        size: u64,
        index: u32,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// One chunk, for the recipient only.
    Get {
        #[serde(with = "serde_bytes")]
        id: Vec<u8>,
        index: u32,
    },
    /// The recipient has it: delete.
    Done {
        #[serde(with = "serde_bytes")]
        id: Vec<u8>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BlobResp {
    Ok,
    Chunk {
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    Missing,
    /// Not an anchor node, not allowed, or over a quota (a short reason).
    Refused(String),
}

/// Number of chunks of a file of `size` bytes (an empty file has one, empty).
pub fn chunks(size: u64) -> u32 {
    size.div_ceil(CHUNK as u64).max(1) as u32
}

/// Stored (encrypted) size of a file of `size` bytes: a tag per chunk.
fn enc_size(size: u64) -> u64 {
    size + chunks(size) as u64 * TAG as u64
}

/// Plaintext length of chunk `index`.
fn plain_len(size: u64, index: u32) -> u64 {
    let start = index as u64 * CHUNK as u64;
    size.saturating_sub(start).min(CHUNK as u64)
}

fn nonce(id: &[u8; 16], index: u32, last: bool) -> [u8; 24] {
    let mut n = [0u8; 24];
    n[..16].copy_from_slice(id);
    n[16..20].copy_from_slice(&index.to_be_bytes());
    n[20] = last as u8;
    n
}

pub fn seal_chunk(key: &[u8; 32], id: &[u8; 16], index: u32, last: bool, plain: &[u8]) -> Vec<u8> {
    XChaCha20Poly1305::new(key.into())
        .encrypt(XNonce::from_slice(&nonce(id, index, last)), AeadPayload { msg: plain, aad: AAD })
        .expect("encryption cannot fail")
}

pub fn open_chunk(key: &[u8; 32], id: &[u8; 16], index: u32, last: bool, sealed: &[u8]) -> Result<Vec<u8>> {
    XChaCha20Poly1305::new(key.into())
        .decrypt(XNonce::from_slice(&nonce(id, index, last)), AeadPayload { msg: sealed, aad: AAD })
        .map_err(|_| anyhow!("file chunk does not decrypt"))
}

/// What the recipient needs to fetch a parked file (the body of `Kind::FileNotice`).
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub blob: [u8; 16],
    pub key: [u8; 32],
    pub size: u64,
    pub group: Option<[u8; crate::group::GID]>,
    /// The anchor, as a `crate::anchors` p2p line.
    pub anchor: String,
    pub name: String,
}

const NOTICE_V: u8 = 1;

impl Notice {
    /// Fits an envelope body: the name is shortened (at a character boundary) if needed.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut b = vec![NOTICE_V];
        b.extend_from_slice(&self.blob);
        b.extend_from_slice(&self.key);
        b.extend_from_slice(&self.size.to_be_bytes());
        match &self.group {
            Some(g) => {
                b.push(g.len() as u8);
                b.extend_from_slice(g);
            }
            None => b.push(0),
        }
        let a = self.anchor.as_bytes();
        if a.len() > 255 {
            bail!("anchor line too long");
        }
        b.push(a.len() as u8);
        b.extend_from_slice(a);
        let room = crate::envelope::MAX_BODY.saturating_sub(b.len());
        let mut name = self.name.as_str();
        while name.len() > room {
            let mut cut = room.min(name.len());
            while !name.is_char_boundary(cut) {
                cut -= 1;
            }
            name = &name[..cut];
        }
        b.extend_from_slice(name.as_bytes());
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Notice> {
        let bad = || anyhow!("bad file notice");
        let mut r = b;
        let mut take = |n: usize| -> Result<&[u8]> {
            if r.len() < n {
                return Err(bad());
            }
            let (h, t) = r.split_at(n);
            r = t;
            Ok(h)
        };
        if take(1)?[0] != NOTICE_V {
            bail!("unknown file notice version");
        }
        let blob: [u8; 16] = take(16)?.try_into().map_err(|_| bad())?;
        let key: [u8; 32] = take(32)?.try_into().map_err(|_| bad())?;
        let size = u64::from_be_bytes(take(8)?.try_into().map_err(|_| bad())?);
        let glen = take(1)?[0] as usize;
        let group = match glen {
            0 => None,
            crate::group::GID => Some(take(glen)?.try_into().map_err(|_| bad())?),
            _ => return Err(bad()),
        };
        let alen = take(1)?[0] as usize;
        let anchor = String::from_utf8(take(alen)?.to_vec()).map_err(|_| bad())?;
        let name = String::from_utf8_lossy(r).into_owned();
        if size > MAX_FILE {
            bail!("file too big");
        }
        Ok(Notice { blob, key, size, group, anchor, name })
    }
}

/// Quotas of a blob store (bytes).
#[derive(Clone, Copy, Debug)]
pub struct BlobLimits {
    pub total: u64,
    pub per_sender_day: u64,
    pub per_recipient: u64,
}

/// Blobs on an anchor node: one ciphertext file each under `dir`, an index in SQLite.
pub struct BlobStore {
    dir: PathBuf,
    conn: Connection,
    limits: BlobLimits,
}

impl BlobStore {
    pub fn open(dir: &Path, limits: BlobLimits) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let conn = Connection::open(dir.join("blobs.db"))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS blobs(
                id BLOB PRIMARY KEY, sender BLOB NOT NULL, recipient BLOB NOT NULL,
                size INTEGER NOT NULL, stored INTEGER NOT NULL, next INTEGER NOT NULL,
                complete INTEGER NOT NULL, created INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS blobs_by_sender ON blobs(sender, created);
             CREATE INDEX IF NOT EXISTS blobs_by_recipient ON blobs(recipient);",
        )?;
        Ok(Self { dir: dir.to_path_buf(), conn, limits })
    }

    fn path(&self, id: &[u8; 16]) -> PathBuf {
        self.dir.join(format!("{}.blob", hex::encode(id)))
    }

    fn sum(&self, sql: &str, p: impl rusqlite::Params) -> Result<u64> {
        Ok(self.conn.query_row(sql, p, |r| r.get::<_, Option<i64>>(0))?.unwrap_or(0) as u64)
    }

    /// One uploaded chunk. Chunks come in order; index 0 (re)starts the blob.
    #[allow(clippy::too_many_arguments)]
    pub fn put(
        &self,
        sender: &[u8; 32],
        recipient: &[u8; 32],
        id: &[u8; 16],
        size: u64,
        index: u32,
        data: &[u8],
        now: u64,
    ) -> Result<BlobResp> {
        if size > MAX_FILE || index >= chunks(size) {
            return Ok(BlobResp::Refused("bad size".into()));
        }
        if data.len() as u64 != plain_len(size, index) + TAG as u64 {
            return Ok(BlobResp::Refused("bad chunk".into()));
        }
        let row: Option<(Vec<u8>, Vec<u8>, i64, i64, bool)> = self
            .conn
            .query_row(
                "SELECT sender, recipient, size, next, complete FROM blobs WHERE id=?1",
                [&id[..]],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        if let Some((s, rcpt, sz, next, complete)) = &row {
            if s != sender || rcpt != recipient || *sz as u64 != enc_size(size) {
                return Ok(BlobResp::Refused("id in use".into()));
            }
            if *complete {
                return Ok(BlobResp::Ok); // a repeated upload
            }
            if index != 0 && index as i64 != *next {
                return Ok(BlobResp::Refused("out of order".into()));
            }
        }
        let path = self.path(id);
        if index == 0 {
            let enc = enc_size(size);
            let others = |sql: &str, who: &[u8; 32]| self.sum(sql, params![&who[..], &id[..]]);
            let total = self.sum("SELECT SUM(size) FROM blobs WHERE id!=?1", [&id[..]])?;
            let by_sender = others(
                &format!("SELECT SUM(size) FROM blobs WHERE sender=?1 AND id!=?2 AND created>{}", now.saturating_sub(86_400)),
                sender,
            )?;
            let for_recipient = others("SELECT SUM(size) FROM blobs WHERE recipient=?1 AND id!=?2", recipient)?;
            if total + enc > self.limits.total {
                return Ok(BlobResp::Refused("anchor is full".into()));
            }
            if by_sender + enc > self.limits.per_sender_day {
                return Ok(BlobResp::Refused("sender quota".into()));
            }
            if for_recipient + enc > self.limits.per_recipient {
                return Ok(BlobResp::Refused("recipient quota".into()));
            }
            std::fs::File::create(&path)?;
            self.conn.execute(
                "INSERT INTO blobs(id, sender, recipient, size, stored, next, complete, created)
                 VALUES(?1, ?2, ?3, ?4, 0, 0, 0, ?5)
                 ON CONFLICT(id) DO UPDATE SET stored=0, next=0, complete=0, created=excluded.created",
                params![&id[..], &sender[..], &recipient[..], enc as i64, now as i64],
            )?;
        } else if row.is_none() {
            return Ok(BlobResp::Refused("unknown blob".into()));
        }
        let mut f = std::fs::OpenOptions::new().append(true).open(&path)?;
        f.write_all(data)?;
        let complete = index + 1 == chunks(size);
        if complete {
            f.sync_all()?;
        }
        self.conn.execute(
            "UPDATE blobs SET next=?2, stored=stored+?3, complete=?4 WHERE id=?1",
            params![&id[..], index as i64 + 1, data.len() as i64, complete],
        )?;
        Ok(BlobResp::Ok)
    }

    /// Chunk `index` of a complete blob, for its recipient only.
    pub fn get(&self, requester: &[u8; 32], id: &[u8; 16], index: u32) -> Result<BlobResp> {
        let row: Option<(Vec<u8>, i64, bool)> = self
            .conn
            .query_row("SELECT recipient, size, complete FROM blobs WHERE id=?1", [&id[..]], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((rcpt, enc, true)) = row else { return Ok(BlobResp::Missing) };
        if rcpt != requester {
            return Ok(BlobResp::Missing); // not telling strangers it exists
        }
        // Recover the plaintext size from the stored one: enc = size + chunks * TAG.
        let enc = enc as u64;
        let n = enc.div_ceil(CHUNK as u64 + TAG as u64).max(1);
        let size = enc - n * TAG as u64;
        if index >= chunks(size) {
            return Ok(BlobResp::Missing);
        }
        let offset = index as u64 * (CHUNK + TAG) as u64;
        let len = plain_len(size, index) + TAG as u64;
        let mut f = std::fs::File::open(self.path(id))?;
        f.seek(SeekFrom::Start(offset))?;
        let mut data = vec![0u8; len as usize];
        f.read_exact(&mut data)?;
        Ok(BlobResp::Chunk { data })
    }

    /// Deletes a blob at its recipient's request.
    pub fn done(&self, requester: &[u8; 32], id: &[u8; 16]) -> Result<BlobResp> {
        let n = self
            .conn
            .execute("DELETE FROM blobs WHERE id=?1 AND recipient=?2", params![&id[..], &requester[..]])?;
        if n > 0 {
            let _ = std::fs::remove_file(self.path(id));
        }
        Ok(BlobResp::Ok)
    }

    /// Drops old blobs and stalled uploads.
    pub fn expire(&self, now: u64) -> Result<()> {
        let mut st = self.conn.prepare("SELECT id FROM blobs WHERE created<?1 OR (complete=0 AND created<?2)")?;
        let old: Vec<Vec<u8>> = st
            .query_map(
                params![now.saturating_sub(TTL_SECS) as i64, now.saturating_sub(UPLOAD_TTL) as i64],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;
        for id in old {
            self.conn.execute("DELETE FROM blobs WHERE id=?1", [&id])?;
            if let Ok(id) = <[u8; 16]>::try_from(id.as_slice()) {
                let _ = std::fs::remove_file(self.path(&id));
            }
        }
        Ok(())
    }

    /// (blobs, megabytes) kept now.
    pub fn usage(&self) -> (u64, u64) {
        let n = self.sum("SELECT COUNT(*) FROM blobs", []).unwrap_or(0);
        let b = self.sum("SELECT SUM(stored) FROM blobs", []).unwrap_or(0);
        (n, b / (1024 * 1024))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_detect_tampering() {
        let key = [7u8; 32];
        let id = [1u8; 16];
        let c = seal_chunk(&key, &id, 0, false, b"hello");
        assert_eq!(open_chunk(&key, &id, 0, false, &c).unwrap(), b"hello");
        assert!(open_chunk(&key, &id, 1, false, &c).is_err()); // moved
        assert!(open_chunk(&key, &id, 0, true, &c).is_err()); // presented as the last one
        assert!(open_chunk(&key, &[2u8; 16], 0, false, &c).is_err()); // another blob
    }

    #[test]
    fn notice_roundtrip_and_long_names() {
        let n = Notice {
            blob: [3; 16],
            key: [4; 32],
            size: 12345,
            group: Some([5; 16]),
            anchor: "p2p:roa1xyz@10.0.0.5:4001".into(),
            name: "отчёт.pdf".into(),
        };
        assert_eq!(Notice::decode(&n.encode().unwrap()).unwrap(), n);
        let long = Notice { name: "я".repeat(1000), group: None, ..n };
        let b = long.encode().unwrap();
        assert!(b.len() <= crate::envelope::MAX_BODY);
        assert!(Notice::decode(&b).unwrap().name.chars().all(|c| c == 'я'));
        assert!(Notice::decode(&b[..20]).is_err());
    }

    #[test]
    fn store_put_get_quota() {
        let dir = std::env::temp_dir().join(format!("rch-blobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let limits = BlobLimits { total: 10 * 1024 * 1024, per_sender_day: 1024 * 1024, per_recipient: 10 * 1024 * 1024 };
        let s = BlobStore::open(&dir, limits).unwrap();
        let (alice, bob, eve) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let key = [9u8; 32];
        let id = [7u8; 16];
        let data: Vec<u8> = (0..(CHUNK + 1000)).map(|i| i as u8).collect();
        let size = data.len() as u64;
        let total = chunks(size);
        assert_eq!(total, 2);
        for i in 0..total {
            let plain = &data[i as usize * CHUNK..((i as usize + 1) * CHUNK).min(data.len())];
            let c = seal_chunk(&key, &id, i, i + 1 == total, plain);
            let r = s.put(&alice, &bob, &id, size, i, &c, 100).unwrap();
            assert!(matches!(r, BlobResp::Ok), "chunk {i}: {r:?}");
        }
        // Only Bob gets it.
        assert!(matches!(s.get(&eve, &id, 0).unwrap(), BlobResp::Missing));
        let mut back = Vec::new();
        for i in 0..total {
            let BlobResp::Chunk { data: c } = s.get(&bob, &id, i).unwrap() else { panic!() };
            back.extend(open_chunk(&key, &id, i, i + 1 == total, &c).unwrap());
        }
        assert_eq!(back, data);
        // Alice is over her daily quota (1 MiB) with another file this size... no: 256 KiB + 1000 fits;
        // a 2 MiB one does not.
        let big = 2 * 1024 * 1024u64;
        let c = seal_chunk(&key, &[8; 16], 0, false, &vec![0u8; CHUNK]);
        assert!(matches!(s.put(&alice, &bob, &[8; 16], big, 0, &c, 100).unwrap(), BlobResp::Refused(_)));
        // Eve cannot delete it; Bob can.
        s.done(&eve, &id).unwrap();
        assert!(matches!(s.get(&bob, &id, 0).unwrap(), BlobResp::Chunk { .. }));
        s.done(&bob, &id).unwrap();
        assert!(matches!(s.get(&bob, &id, 0).unwrap(), BlobResp::Missing));
        assert_eq!(s.usage().0, 0);
    }
}
