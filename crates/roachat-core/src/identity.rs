use anyhow::{anyhow, bail, Result};
use bech32::{Bech32m, Hrp};
use curve25519_dalek::edwards::CompressedEdwardsY;
use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::rngs::OsRng;
use sha2::{Digest, Sha512};
use std::fmt;
use x25519_dalek::{PublicKey as XPublic, StaticSecret};

const HRP: &str = "roa";

/// Public identity: the Ed25519 root public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UserId(pub [u8; 32]);

impl UserId {
    pub fn parse(s: &str) -> Result<Self> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let (hrp, data) =
            bech32::decode(&s.to_lowercase()).map_err(|e| anyhow!("invalid ID: {e}"))?;
        if hrp.as_str() != HRP {
            bail!("invalid ID: expected prefix '{HRP}1'");
        }
        let bytes: [u8; 32] = data
            .try_into()
            .map_err(|_| anyhow!("invalid ID: wrong length"))?;
        Self::from_bytes(bytes)
    }

    /// An ID from its raw key bytes (checks that they are a valid key).
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self> {
        VerifyingKey::from_bytes(&bytes).map_err(|_| anyhow!("invalid ID: not a valid key"))?;
        Ok(Self(bytes))
    }

    /// The X25519 form of this key (birational map Edwards -> Montgomery).
    pub fn x25519(&self) -> Result<XPublic> {
        let point = CompressedEdwardsY(self.0)
            .decompress()
            .ok_or_else(|| anyhow!("invalid public key"))?;
        Ok(XPublic::from(point.to_montgomery().to_bytes()))
    }

    /// Short form for display, e.g. `roa1qx3f…k9d2a`.
    pub fn short(&self) -> String {
        let s = self.to_string();
        format!("{}…{}", &s[..10], &s[s.len() - 6..])
    }
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hrp = Hrp::parse(HRP).expect("valid hrp");
        let s = bech32::encode::<Bech32m>(hrp, &self.0).map_err(|_| fmt::Error)?;
        f.write_str(&s)
    }
}

impl fmt::Debug for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UserId({})", self.short())
    }
}

/// Private identity (root key). Stage 0: a single device key equals the root key.
pub struct Identity {
    signing: SigningKey,
}

impl Identity {
    pub fn generate() -> Self {
        Self {
            signing: SigningKey::generate(&mut OsRng),
        }
    }

    pub fn from_secret(bytes: &[u8]) -> Result<Self> {
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow!("corrupted identity key"))?;
        Ok(Self {
            signing: SigningKey::from_bytes(&arr),
        })
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }

    pub fn id(&self) -> UserId {
        UserId(self.signing.verifying_key().to_bytes())
    }

    /// Recovery phrase: the 32-byte root secret as 24 BIP39 (English) words.
    pub fn to_words(&self) -> String {
        bip39::Mnemonic::from_entropy(&self.signing.to_bytes())
            .expect("32 bytes is valid BIP39 entropy")
            .to_string()
    }

    /// Restores the identity from its 24 recovery words. Tolerates numbering
    /// ("1. word"), commas, extra spaces and capital letters.
    pub fn from_words(text: &str) -> Result<Self> {
        let words: Vec<String> = text
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .map(|w| w.trim_matches(|c: char| !c.is_alphabetic()).to_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        if words.len() != 24 {
            bail!("expected 24 words, got {}", words.len());
        }
        let m = bip39::Mnemonic::parse_normalized(&words.join(" "))
            .map_err(|e| anyhow!("invalid recovery phrase: {e}"))?;
        Self::from_secret(&m.to_entropy())
    }

    /// X25519 secret matching `UserId::x25519` (same scalar as Ed25519).
    pub(crate) fn x25519_secret(&self) -> StaticSecret {
        let h = Sha512::digest(self.signing.to_bytes());
        let mut s = [0u8; 32];
        s.copy_from_slice(&h[..32]);
        StaticSecret::from(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_roundtrip() {
        let id = Identity::generate().id();
        let s = id.to_string();
        assert!(s.starts_with("roa1"));
        assert_eq!(UserId::parse(&s).unwrap(), id);
        assert_eq!(UserId::parse(&s.to_uppercase()).unwrap(), id);
        assert!(UserId::parse("roa1qqqq").is_err());
    }

    #[test]
    fn words_roundtrip() {
        let me = Identity::generate();
        let words = me.to_words();
        assert_eq!(words.split(' ').count(), 24);
        assert_eq!(Identity::from_words(&words).unwrap().id(), me.id());
        // numbered, comma-separated, upper-case input
        let messy: String = words
            .split(' ')
            .enumerate()
            .map(|(i, w)| format!("{}. {}, ", i + 1, w.to_uppercase()))
            .collect();
        assert_eq!(Identity::from_words(&messy).unwrap().id(), me.id());
        // a wrong word breaks the checksum (fixed key: deterministic)
        let fixed = Identity::from_secret(&[7u8; 32]).unwrap().to_words();
        let mut bad: Vec<&str> = fixed.split(' ').collect();
        bad[0] = if bad[0] == "abandon" { "ability" } else { "abandon" };
        assert!(Identity::from_words(&bad.join(" ")).is_err());
        assert!(Identity::from_words("one two").is_err());
    }

    #[test]
    fn x25519_matches_ed25519() {
        let a = Identity::generate();
        let b = Identity::generate();
        let ab = a.x25519_secret().diffie_hellman(&b.id().x25519().unwrap());
        let ba = b.x25519_secret().diffie_hellman(&a.id().x25519().unwrap());
        assert_eq!(ab.as_bytes(), ba.as_bytes());
    }
}
