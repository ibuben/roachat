//! Password-encrypted backup file (SPEC.md §15).
//!
//! ```text
//! file   = magic "RCHBAK01" | m_cost(4, LE, KiB) | t_cost(4) | p_cost(4) | salt(16) | nonce(24) | ciphertext
//! key    = Argon2id(password, salt, m_cost, t_cost, p_cost) -> 32 bytes
//! cipher = XChaCha20-Poly1305(key, nonce, json(BackupData), aad = everything before the ciphertext)
//! ```

use crate::store::{Contact, Group, Message};
use anyhow::{anyhow, bail, Result};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};

const MAGIC: &[u8; 8] = b"RCHBAK01";
const HEADER_LEN: usize = 8 + 12 + 16 + 24;
const M_COST_KIB: u32 = 64 * 1024;
const T_COST: u32 = 3;
const P_COST: u32 = 1;
pub const MIN_PASSWORD_CHARS: usize = 8;

#[derive(Serialize, Deserialize)]
pub struct BackupData {
    pub version: u32,
    pub created_at: u64,
    /// Root secret key, hex.
    pub secret: String,
    pub contacts: Vec<Contact>,
    #[serde(default)]
    pub groups: Vec<Group>,
    /// Empty when the backup was made without history.
    pub messages: Vec<Message>,
}

fn derive_key(password: &str, salt: &[u8], m: u32, t: u32, p: u32) -> Result<[u8; 32]> {
    let params = Params::new(m, t, p, Some(32)).map_err(|e| anyhow!("argon2 params: {e}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("argon2: {e}"))?;
    Ok(key)
}

pub fn encrypt(data: &BackupData, password: &str) -> Result<Vec<u8>> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        bail!("password must be at least {MIN_PASSWORD_CHARS} characters");
    }
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&M_COST_KIB.to_le_bytes());
    header.extend_from_slice(&T_COST.to_le_bytes());
    header.extend_from_slice(&P_COST.to_le_bytes());
    header.extend_from_slice(&salt);
    header.extend_from_slice(&nonce);

    let key = derive_key(password, &salt, M_COST_KIB, T_COST, P_COST)?;
    let json = serde_json::to_vec(data)?;
    let ct = XChaCha20Poly1305::new((&key).into())
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: &json, aad: &header })
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut out = header;
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn decrypt(file: &[u8], password: &str) -> Result<BackupData> {
    if file.len() < HEADER_LEN + 16 || &file[..8] != MAGIC {
        bail!("not a Roachat backup file");
    }
    let u32_at = |i: usize| u32::from_le_bytes(file[i..i + 4].try_into().expect("4 bytes"));
    let (m, t, p) = (u32_at(8), u32_at(12), u32_at(16));
    // Refuse absurd parameters from a tampered file (memory/time DoS).
    if m > 1024 * 1024 || t > 20 || p > 16 {
        bail!("unsupported backup parameters");
    }
    let salt = &file[20..36];
    let nonce = &file[36..60];
    let key = derive_key(password, salt, m, t, p)?;
    let json = XChaCha20Poly1305::new((&key).into())
        .decrypt(
            XNonce::from_slice(nonce),
            Payload { msg: &file[HEADER_LEN..], aad: &file[..HEADER_LEN] },
        )
        .map_err(|_| anyhow!("wrong password or damaged file"))?;
    let data: BackupData = serde_json::from_slice(&json)?;
    if data.version != 1 {
        bail!("unsupported backup version {}", data.version);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let data = BackupData {
            version: 1,
            created_at: 1,
            secret: "00".repeat(32),
            contacts: vec![],
            groups: vec![],
            messages: vec![],
        };
        let file = encrypt(&data, "correct horse").unwrap();
        assert_eq!(decrypt(&file, "correct horse").unwrap().secret, data.secret);
        assert!(decrypt(&file, "wrong password").is_err());
        let mut tampered = file.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(decrypt(&tampered, "correct horse").is_err());
        assert!(encrypt(&data, "short").is_err());
    }
}
