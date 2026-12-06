//! Group chats: wire format of group envelopes and the group's membership state.
//!
//! A group has no server and no shared key. Every group message travels to each member
//! separately, over the pairwise channel the sender already has with them (fan-out),
//! so encryption, retries, acknowledgements and mailboxes work exactly as for 1:1 chats.
//!
//! Membership is kept by the admin: the first member of the list. Only the admin's
//! `State` (with a higher version) changes it. An admin who leaves hands the group to
//! the next member simply by sending a state without themself.
//!
//! ```text
//! GroupText  body = gid(16) | utf-8 text
//! GroupState body = gid(16) | version(4, BE) | name_len(1) | name | count(1) | count × member(32)
//! GroupLeave body = gid(16) | version(4, BE): the member list the leaver saw
//! ```
//!
//! "I left" may arrive late (the admin was offline): it only counts against the
//! membership it was sent from, not against a later invitation of the same person.

use crate::envelope::MAX_BODY;
use crate::identity::UserId;
use anyhow::{bail, Result};

pub const GID: usize = 16;
/// The whole member list has to fit in one envelope.
pub const MAX_MEMBERS: usize = 25;
pub const MAX_NAME_CHARS: usize = 64;
const MAX_NAME_BYTES: usize = 128;
/// Longest text of a group message (bytes, UTF-8).
pub const MAX_TEXT: usize = MAX_BODY - GID;
/// Chat ids of groups look like `grp-<32 hex>` (contacts are `roa1…`).
const PREFIX: &str = "grp-";

const _: () = assert!(GID + 4 + 1 + MAX_NAME_BYTES + 1 + MAX_MEMBERS * 32 <= MAX_BODY);

pub fn chat_id(gid: &[u8; GID]) -> String {
    format!("{PREFIX}{}", hex::encode(gid))
}

/// The group id of a group chat id, or None for anything else (e.g. a contact).
pub fn parse_chat(chat: &str) -> Option<[u8; GID]> {
    let h = chat.strip_prefix(PREFIX)?;
    hex::decode(h).ok()?.try_into().ok()
}

/// Checks and trims a group name.
pub fn check_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("name is empty");
    }
    if name.chars().count() > MAX_NAME_CHARS || name.len() > MAX_NAME_BYTES {
        bail!("name is too long");
    }
    Ok(name.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub gid: [u8; GID],
    pub version: u32,
    pub name: String,
    /// The admin comes first.
    pub members: Vec<UserId>,
}

impl State {
    pub fn admin(&self) -> Option<UserId> {
        self.members.first().copied()
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let name = check_name(&self.name)?;
        check_members(&self.members)?;
        let mut b = Vec::with_capacity(GID + 6 + name.len() + 32 * self.members.len());
        b.extend_from_slice(&self.gid);
        b.extend_from_slice(&self.version.to_be_bytes());
        b.push(name.len() as u8);
        b.extend_from_slice(name.as_bytes());
        b.push(self.members.len() as u8);
        for m in &self.members {
            b.extend_from_slice(&m.0);
        }
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<State> {
        let mut r = Reader(b);
        let gid: [u8; GID] = r.take(GID)?.try_into().expect("16 bytes");
        let version = u32::from_be_bytes(r.take(4)?.try_into().expect("4 bytes"));
        let n = r.take(1)?[0] as usize;
        let name = String::from_utf8(r.take(n)?.to_vec())?;
        let name = check_name(&name)?;
        let count = r.take(1)?[0] as usize;
        let mut members = Vec::with_capacity(count);
        for _ in 0..count {
            members.push(UserId::from_bytes(r.take(32)?.try_into().expect("32 bytes"))?);
        }
        if !r.0.is_empty() {
            bail!("trailing bytes");
        }
        check_members(&members)?;
        Ok(State {
            gid,
            version,
            name,
            members,
        })
    }
}

fn check_members(m: &[UserId]) -> Result<()> {
    if m.is_empty() || m.len() > MAX_MEMBERS {
        bail!("a group has 1 to {MAX_MEMBERS} members");
    }
    for (i, a) in m.iter().enumerate() {
        if m[..i].contains(a) {
            bail!("duplicate member");
        }
    }
    Ok(())
}

/// `gid | text` of a group message.
pub fn encode_text(gid: &[u8; GID], text: &str) -> Vec<u8> {
    let mut b = gid.to_vec();
    b.extend_from_slice(text.as_bytes());
    b
}

/// `gid | version` of "I left".
pub fn encode_leave(gid: &[u8; GID], version: u32) -> Vec<u8> {
    let mut b = gid.to_vec();
    b.extend_from_slice(&version.to_be_bytes());
    b
}

/// The version an "I left" was sent from.
pub fn leave_version(rest: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(rest.try_into().ok()?))
}

/// Splits a group envelope body into the group id and the rest.
pub fn split(body: &[u8]) -> Option<([u8; GID], &[u8])> {
    if body.len() < GID {
        return None;
    }
    let (g, rest) = body.split_at(GID);
    Some((g.try_into().ok()?, rest))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            bail!("truncated group state");
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    fn ids(n: usize) -> Vec<UserId> {
        (0..n).map(|_| Identity::generate().id()).collect()
    }

    #[test]
    fn state_roundtrip_at_the_limit() {
        let members = ids(MAX_MEMBERS);
        let admin = members[0];
        let s = State {
            gid: [9; GID],
            version: 7,
            // 64 Cyrillic letters = 128 bytes, the longest name.
            name: "я".repeat(MAX_NAME_CHARS),
            members,
        };
        let b = s.encode().unwrap();
        assert!(b.len() <= MAX_BODY);
        assert_eq!(State::decode(&b).unwrap(), s);
        assert_eq!(s.admin(), Some(admin));
    }

    #[test]
    fn bad_states() {
        let one = ids(1)[0];
        let mut s = State {
            gid: [1; GID],
            version: 1,
            name: "g".into(),
            members: vec![one, one],
        };
        assert!(s.encode().is_err()); // duplicate
        s.members = vec![];
        assert!(s.encode().is_err()); // empty
        s.members = ids(MAX_MEMBERS + 1);
        assert!(s.encode().is_err()); // too many
        s.members = vec![one];
        let b = s.encode().unwrap();
        // Not a valid key in the member list.
        let mut bad = b.clone();
        let n = bad.len();
        let invalid = (0..=255u8).map(|i| [i; 32]).find(|k| UserId::from_bytes(*k).is_err()).unwrap();
        bad[n - 32..].copy_from_slice(&invalid);
        assert!(State::decode(&bad).is_err());
        assert!(State::decode(&b[..b.len() - 1]).is_err());
        let mut longer = b.clone();
        longer.push(0);
        assert!(State::decode(&longer).is_err());
    }

    #[test]
    fn chat_ids() {
        let g = [0xab; GID];
        let c = chat_id(&g);
        assert_eq!(parse_chat(&c), Some(g));
        assert_eq!(parse_chat("roa1qqq"), None);
        assert_eq!(parse_chat("grp-zz"), None);
    }
}
