//! Pairwise keys. Stage 0: static-static X25519, no forward secrecy
//! (PQXDH + Double Ratchet come in stage 1, SPEC.md §8).

use crate::identity::{Identity, UserId};
use anyhow::{bail, Result};
use hkdf::Hkdf;
use sha2::Sha256;

pub struct PairKeys {
    /// Derives the drops I write to.
    pub send_drop: [u8; 32],
    /// Derives the drops I read from.
    pub recv_drop: [u8; 32],
    pub send_msg: [u8; 32],
    pub recv_msg: [u8; 32],
}

pub fn pair_keys(me: &Identity, peer: &UserId) -> Result<PairKeys> {
    let my = me.id();
    if my == *peer {
        bail!("cannot add yourself as a contact");
    }
    let shared = me.x25519_secret().diffie_hellman(&peer.x25519()?);
    if !shared.was_contributory() {
        bail!("weak peer key");
    }
    let (lo, hi) = if my < *peer { (my, *peer) } else { (*peer, my) };
    let mut salt = Vec::with_capacity(64);
    salt.extend_from_slice(&lo.0);
    salt.extend_from_slice(&hi.0);
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared.as_bytes());
    let derive = |label: &str, from: &UserId, to: &UserId| {
        let mut info = Vec::with_capacity(96);
        info.extend_from_slice(b"roachat/v0/");
        info.extend_from_slice(label.as_bytes());
        info.extend_from_slice(&from.0);
        info.extend_from_slice(&to.0);
        let mut out = [0u8; 32];
        hk.expand(&info, &mut out).expect("32 bytes is a valid length");
        out
    };
    Ok(PairKeys {
        send_drop: derive("drop", &my, peer),
        recv_drop: derive("drop", peer, &my),
        send_msg: derive("msg", &my, peer),
        recv_msg: derive("msg", peer, &my),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_mirror() {
        let a = Identity::generate();
        let b = Identity::generate();
        let ka = pair_keys(&a, &b.id()).unwrap();
        let kb = pair_keys(&b, &a.id()).unwrap();
        assert_eq!(ka.send_drop, kb.recv_drop);
        assert_eq!(ka.recv_drop, kb.send_drop);
        assert_eq!(ka.send_msg, kb.recv_msg);
        assert_ne!(ka.send_msg, ka.recv_msg);
        assert!(pair_keys(&a, &a.id()).is_err());
    }
}
