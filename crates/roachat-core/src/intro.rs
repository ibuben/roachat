//! Introductions: how a message reaches someone who has not added the sender yet.
//!
//! Every ID has a public intro drop, derived from the ID alone. Until the peer answers,
//! the sender also drops a sealed note there that names the sender. The recipient then
//! watches the pair drops of that sender; the sender becomes a contact only once a real
//! message from them decrypts there, so a forged note cannot plant a contact.
//!
//! ```text
//! envelope  = version(1) | flags(1) = 1 | ephemeral X25519 key(32) | nonce(24) | ciphertext
//! plaintext = sender ID(32) | random padding
//! ```
//! Same size as an ordinary envelope, so relays cannot tell the two apart by length.

use crate::envelope::ENVELOPE_SIZE;
use crate::identity::{Identity, UserId};
use anyhow::{anyhow, bail, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload as AeadPayload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use x25519_dalek::{EphemeralSecret, PublicKey as XPublic};

const VERSION: u8 = 0;
const FLAG_INTRO: u8 = 1;
const HEADER: usize = 2;
const EPH: usize = 32;
const NONCE: usize = 24;
const TAG: usize = 16;
const PLAINTEXT_SIZE: usize = ENVELOPE_SIZE - HEADER - EPH - NONCE - TAG;

/// Key of the drops where anyone can introduce themselves to `id`.
pub fn intro_key(id: &UserId) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"roachat/v0/intro-drop");
    h.update(id.0);
    h.finalize().into()
}

fn note_key(shared: &[u8; 32], eph: &[u8; 32], to: &UserId) -> [u8; 32] {
    let mut info = Vec::with_capacity(16 + 64);
    info.extend_from_slice(b"roachat/v0/intro");
    info.extend_from_slice(eph);
    info.extend_from_slice(&to.0);
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(None, shared)
        .expand(&info, &mut out)
        .expect("32 bytes is a valid length");
    out
}

fn aad(header: &[u8], eph: &[u8], drop: &str) -> Vec<u8> {
    [header, eph, drop.as_bytes()].concat()
}

/// Seals a note "`from` is writing to you" for `to`, bound to `drop`.
pub fn seal(to: &UserId, drop: &str, from: &UserId) -> Result<Vec<u8>> {
    let secret = EphemeralSecret::random_from_rng(OsRng);
    let eph = XPublic::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&to.x25519()?);
    if !shared.was_contributory() {
        bail!("weak peer key");
    }
    let key = note_key(shared.as_bytes(), &eph, to);

    let mut pt = vec![0u8; PLAINTEXT_SIZE];
    OsRng.fill_bytes(&mut pt);
    pt[..32].copy_from_slice(&from.0);
    let header = [VERSION, FLAG_INTRO];
    let mut nonce = [0u8; NONCE];
    OsRng.fill_bytes(&mut nonce);
    let ct = XChaCha20Poly1305::new((&key).into())
        .encrypt(
            XNonce::from_slice(&nonce),
            AeadPayload {
                msg: &pt,
                aad: &aad(&header, &eph, drop),
            },
        )
        .map_err(|_| anyhow!("encryption failed"))?;

    let out = [&header[..], &eph, &nonce, &ct].concat();
    debug_assert_eq!(out.len(), ENVELOPE_SIZE);
    Ok(out)
}

/// Opens a note addressed to `me`; returns the sender it names.
pub fn open(me: &Identity, drop: &str, env: &[u8]) -> Result<UserId> {
    if env.len() != ENVELOPE_SIZE || env[0] != VERSION || env[1] != FLAG_INTRO {
        bail!("not an intro");
    }
    let header = &env[..HEADER];
    let eph: [u8; 32] = env[HEADER..HEADER + EPH].try_into().expect("32 bytes");
    let nonce = &env[HEADER + EPH..HEADER + EPH + NONCE];
    let ct = &env[HEADER + EPH + NONCE..];
    let shared = me.x25519_secret().diffie_hellman(&XPublic::from(eph));
    if !shared.was_contributory() {
        bail!("weak key");
    }
    let key = note_key(shared.as_bytes(), &eph, &me.id());
    let pt = XChaCha20Poly1305::new((&key).into())
        .decrypt(
            XNonce::from_slice(nonce),
            AeadPayload {
                msg: ct,
                aad: &aad(header, &eph, drop),
            },
        )
        .map_err(|_| anyhow!("decryption failed"))?;
    let from = UserId(pt[..32].try_into().expect("32 bytes"));
    // Rejects bytes that are not a valid public key.
    from.x25519()?;
    Ok(from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let alice = Identity::generate();
        let bob = Identity::generate();
        let drop = "intro-drop";
        let env = seal(&bob.id(), drop, &alice.id()).unwrap();
        assert_eq!(env.len(), ENVELOPE_SIZE);
        assert_eq!(open(&bob, drop, &env).unwrap(), alice.id());
        assert!(open(&bob, "other-drop", &env).is_err());
        assert!(open(&alice, drop, &env).is_err());
        assert_ne!(intro_key(&alice.id()), intro_key(&bob.id()));
    }
}
