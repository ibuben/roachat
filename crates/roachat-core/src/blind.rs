//! Key blinding (SPEC.md §6.2, after Tor v3 onion services).
//!
//! From the root Ed25519 key `A = a·B` and a public context (label + period, e.g. a day)
//! anyone who knows the ID derives the blinded key `A' = h·A`, where
//! `h = H(label ‖ A ‖ period) mod ℓ`. Only the owner can sign for `A'`: the blinded
//! secret scalar is `a' = h·a`. Signatures are ordinary Ed25519, so any verifier
//! (BEP44 nodes included) accepts them.
//!
//! Without the ID, two blinded keys (different periods or labels) cannot be linked
//! to each other or to the ID; this is what keeps the ID off the wire.

use curve25519_dalek::{edwards::CompressedEdwardsY, scalar::Scalar};
use ed25519_dalek::{
    hazmat::{raw_sign, ExpandedSecretKey},
    VerifyingKey,
};
use sha2::{Digest, Sha512};

fn factor(root: &[u8; 32], label: &[u8], period: u64) -> Scalar {
    let mut h = Sha512::new();
    h.update(b"roachat/blind/v1");
    h.update((label.len() as u64).to_be_bytes());
    h.update(label);
    h.update(root);
    h.update(period.to_be_bytes());
    Scalar::from_hash(h)
}

/// Blinded public key of `root` for `label`/`period`, computable from the ID alone.
/// `None` if `root` is not a valid point.
pub fn blinded_public(root: &[u8; 32], label: &[u8], period: u64) -> Option<[u8; 32]> {
    let a = CompressedEdwardsY(*root).decompress()?;
    Some((a * factor(root, label, period)).compress().to_bytes())
}

/// Signing side of a blinded key: held only by the owner of the root secret.
pub struct BlindedKey {
    esk: ExpandedSecretKey,
    public: VerifyingKey,
}

impl BlindedKey {
    /// `seed` is the 32-byte Ed25519 root secret.
    pub fn new(seed: &[u8; 32], label: &[u8], period: u64) -> Self {
        let root = ed25519_dalek::SigningKey::from_bytes(seed).verifying_key().to_bytes();
        let h = factor(&root, label, period);
        let expanded: [u8; 64] = Sha512::digest(seed).into();
        let esk = ExpandedSecretKey::from_bytes(&expanded);
        let scalar = esk.scalar * h;
        // A fresh nonce prefix per blinded key, so nonces never repeat across keys.
        let mut p = Sha512::new();
        p.update(b"roachat/blind/prefix/v1");
        p.update(esk.hash_prefix);
        p.update(h.as_bytes());
        let hash_prefix: [u8; 32] = p.finalize()[..32].try_into().expect("32 bytes");
        let public = VerifyingKey::from(curve25519_dalek::constants::ED25519_BASEPOINT_TABLE * &scalar);
        Self {
            esk: ExpandedSecretKey { scalar, hash_prefix },
            public,
        }
    }

    pub fn public(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        raw_sign::<Sha512>(&self.esk, msg, &self.public).to_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};

    #[test]
    fn blinded_key_matches_and_verifies() {
        let seed = [7u8; 32];
        let root = ed25519_dalek::SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let k = BlindedKey::new(&seed, b"addr", 20_000);
        assert_eq!(Some(k.public()), blinded_public(&root, b"addr", 20_000));
        assert_ne!(k.public(), root);
        assert_ne!(Some(k.public()), blinded_public(&root, b"addr", 20_001));
        assert_ne!(Some(k.public()), blinded_public(&root, b"other", 20_000));

        let sig = k.sign(b"hello");
        let vk = VerifyingKey::from_bytes(&k.public()).unwrap();
        vk.verify(b"hello", &Signature::from_bytes(&sig)).unwrap();
        assert!(vk.verify(b"hellO", &Signature::from_bytes(&sig)).is_err());
    }
}
