//! Roachat core.
//!
//! Stage 0 prototype (see SPEC.md §20):
//! - identity = Ed25519 root key, ID = bech32m `roa1…`;
//! - pairwise static X25519 key agreement (no ratchet yet);
//! - fixed-size 1 KiB envelopes, XChaCha20-Poly1305;
//! - dead drops derived from the pair secret and a 10-minute epoch;
//! - transports: Nostr relays (store-and-forward) and public MQTT brokers (live push).

pub mod anchors;
pub mod backup;
pub mod blind;
pub mod crypto;
pub mod drops;
pub mod envelope;
pub mod group;
pub mod identity;
pub mod intro;
pub mod node;
pub mod profile;
pub mod store;
pub mod transport;

pub use identity::{Identity, UserId};
pub use node::{AnchorSettings, AnchorView, Node, NodeEvent, NodeOptions};
pub use profile::Profile;
pub use store::{AnchorRow, Blocked, Contact, FileInfo, Group, GroupMember, Message, MsgStatus};
pub use transport::{Link, TransportStatus};
