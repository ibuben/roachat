//! Dead-drop addresses: HMAC(key, epoch), rotating every epoch.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

pub const EPOCH_SECS: u64 = 600;
/// How far back to catch up after being offline (24 h).
pub const MAX_HISTORY_EPOCHS: u64 = 24 * 3600 / EPOCH_SECS;

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn epoch_of(t: u64) -> u64 {
    t / EPOCH_SECS
}

/// 160-bit drop id, hex encoded (40 chars).
pub fn drop_id(key: &[u8; 32], epoch: u64) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("any key length");
    mac.update(b"roachat/drop");
    mac.update(&epoch.to_be_bytes());
    hex::encode(&mac.finalize().into_bytes()[..20])
}
