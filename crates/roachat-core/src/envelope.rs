//! Fixed-size envelope (SPEC.md §8.1).
//!
//! ```text
//! envelope  = version(1) | flags(1) | nonce(24) | ciphertext(PLAINTEXT_SIZE + 16)
//! plaintext = kind(1) | msg_id(16) | ts(8, BE) | len(2, BE) | body | random padding
//! ```
//! The drop id is bound as associated data, so an envelope cannot be replayed into another drop.

use anyhow::{anyhow, bail, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload as AeadPayload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};

pub const ENVELOPE_SIZE: usize = 1024;
const VERSION: u8 = 0;
const HEADER: usize = 2;
const NONCE: usize = 24;
const TAG: usize = 16;
pub const PLAINTEXT_SIZE: usize = ENVELOPE_SIZE - HEADER - NONCE - TAG;
const META: usize = 1 + 16 + 8 + 2;
/// Maximum body size in bytes (UTF-8).
pub const MAX_BODY: usize = PLAINTEXT_SIZE - META;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Text = 1,
    /// Body: concatenated 16-byte message ids.
    Ack = 2,
    Cover = 3,
    /// Group chats (see `group`): a message, the member list, "I left".
    GroupText = 4,
    GroupState = 5,
    GroupLeave = 6,
    /// A reply: like `Text` / `GroupText`, with the quoted message's 16-byte id
    /// in front of the text (after the group id for a group).
    Reply = 7,
    GroupReply = 8,
    /// A file parked on an anchor node for us (`transport::blob::Notice`). The envelope's
    /// msg_id is the file message's id.
    FileNotice = 9,
}

impl Kind {
    pub fn from_u8(v: u8) -> Result<Self> {
        Ok(match v {
            1 => Kind::Text,
            2 => Kind::Ack,
            3 => Kind::Cover,
            4 => Kind::GroupText,
            5 => Kind::GroupState,
            6 => Kind::GroupLeave,
            7 => Kind::Reply,
            8 => Kind::GroupReply,
            9 => Kind::FileNotice,
            _ => bail!("unknown kind {v}"),
        })
    }
}

impl Kind {
    /// A group chat message (counts for delivery status and the resend window).
    pub fn is_group_text(self) -> bool {
        matches!(self, Kind::GroupText | Kind::GroupReply)
    }
}

/// Length of the quoted message id in a reply.
pub const REPLY_ID: usize = 16;

/// `reply_to | text` of a reply.
pub fn encode_reply(reply_to: &[u8; REPLY_ID], text: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(REPLY_ID + text.len());
    b.extend_from_slice(reply_to);
    b.extend_from_slice(text);
    b
}

/// Splits a reply body into the quoted message id and the text.
pub fn split_reply(body: &[u8]) -> Option<([u8; REPLY_ID], &[u8])> {
    if body.len() < REPLY_ID {
        return None;
    }
    let (id, text) = body.split_at(REPLY_ID);
    Some((id.try_into().ok()?, text))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload {
    pub kind: Kind,
    pub msg_id: [u8; 16],
    pub ts: u64,
    pub body: Vec<u8>,
}

fn aad(header: &[u8], drop: &str) -> Vec<u8> {
    let mut a = Vec::with_capacity(header.len() + drop.len());
    a.extend_from_slice(header);
    a.extend_from_slice(drop.as_bytes());
    a
}

pub fn seal(key: &[u8; 32], drop: &str, p: &Payload) -> Result<Vec<u8>> {
    if p.body.len() > MAX_BODY {
        bail!("message too long ({} > {MAX_BODY} bytes)", p.body.len());
    }
    let mut pt = Vec::with_capacity(PLAINTEXT_SIZE);
    pt.push(p.kind as u8);
    pt.extend_from_slice(&p.msg_id);
    pt.extend_from_slice(&p.ts.to_be_bytes());
    pt.extend_from_slice(&(p.body.len() as u16).to_be_bytes());
    pt.extend_from_slice(&p.body);
    let mut pad = vec![0u8; PLAINTEXT_SIZE - pt.len()];
    OsRng.fill_bytes(&mut pad);
    pt.extend_from_slice(&pad);

    let header = [VERSION, 0u8];
    let mut nonce = [0u8; NONCE];
    OsRng.fill_bytes(&mut nonce);
    let cipher = XChaCha20Poly1305::new(key.into());
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            AeadPayload {
                msg: &pt,
                aad: &aad(&header, drop),
            },
        )
        .map_err(|_| anyhow!("encryption failed"))?;

    let mut out = Vec::with_capacity(ENVELOPE_SIZE);
    out.extend_from_slice(&header);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    debug_assert_eq!(out.len(), ENVELOPE_SIZE);
    Ok(out)
}

pub fn open(key: &[u8; 32], drop: &str, env: &[u8]) -> Result<Payload> {
    if env.len() != ENVELOPE_SIZE {
        bail!("bad envelope size");
    }
    let (header, rest) = env.split_at(HEADER);
    if header[0] != VERSION {
        bail!("unsupported envelope version {}", header[0]);
    }
    let (nonce, ct) = rest.split_at(NONCE);
    let cipher = XChaCha20Poly1305::new(key.into());
    let pt = cipher
        .decrypt(
            XNonce::from_slice(nonce),
            AeadPayload {
                msg: ct,
                aad: &aad(header, drop),
            },
        )
        .map_err(|_| anyhow!("decryption failed"))?;
    let kind = Kind::from_u8(pt[0])?;
    let msg_id: [u8; 16] = pt[1..17].try_into().expect("16 bytes");
    let ts = u64::from_be_bytes(pt[17..25].try_into().expect("8 bytes"));
    let len = u16::from_be_bytes([pt[25], pt[26]]) as usize;
    if len > MAX_BODY {
        bail!("bad body length");
    }
    Ok(Payload {
        kind,
        msg_id,
        ts,
        body: pt[META..META + len].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let key = [7u8; 32];
        let p = Payload {
            kind: Kind::Text,
            msg_id: [1u8; 16],
            ts: 42,
            body: "привет".as_bytes().to_vec(),
        };
        let env = seal(&key, "drop-a", &p).unwrap();
        assert_eq!(env.len(), ENVELOPE_SIZE);
        assert_eq!(open(&key, "drop-a", &env).unwrap(), p);
        assert!(open(&key, "drop-b", &env).is_err());
        assert!(open(&[8u8; 32], "drop-a", &env).is_err());
    }

    #[test]
    fn reply_body() {
        let id = [9u8; REPLY_ID];
        let b = encode_reply(&id, "ответ".as_bytes());
        let (got, text) = split_reply(&b).unwrap();
        assert_eq!(got, id);
        assert_eq!(text, "ответ".as_bytes());
        assert!(split_reply(&[1, 2, 3]).is_none());
        assert_eq!(Kind::from_u8(Kind::GroupReply as u8).unwrap(), Kind::GroupReply);
    }

    #[test]
    fn size_limit() {
        let mut p = Payload {
            kind: Kind::Text,
            msg_id: [0; 16],
            ts: 0,
            body: vec![b'x'; MAX_BODY],
        };
        assert!(seal(&[0; 32], "d", &p).is_ok());
        p.body.push(b'x');
        assert!(seal(&[0; 32], "d", &p).is_err());
    }
}
