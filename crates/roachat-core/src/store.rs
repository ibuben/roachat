//! Local storage. Stage 0: plain SQLite (SQLCipher comes in stage 1, SPEC.md В§15).

use crate::identity::Identity;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MsgStatus {
    /// Outgoing, not yet accepted by any transport.
    Pending,
    /// Outgoing, accepted by at least one transport.
    Sent,
    /// Outgoing, acknowledged by the recipient.
    Delivered,
    /// Incoming.
    Received,
    /// Outgoing file that could not be handed over peer to peer.
    Failed,
}

impl MsgStatus {
    fn as_str(self) -> &'static str {
        match self {
            MsgStatus::Pending => "pending",
            MsgStatus::Sent => "sent",
            MsgStatus::Delivered => "delivered",
            MsgStatus::Received => "received",
            MsgStatus::Failed => "failed",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "sent" => MsgStatus::Sent,
            "delivered" => MsgStatus::Delivered,
            "received" => MsgStatus::Received,
            "failed" => MsgStatus::Failed,
            _ => MsgStatus::Pending,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Contact {
    pub id: String,
    /// Name to show: the one the user gave, else the one from the peer's profile.
    pub name: String,
    pub added_at: u64,
    /// The user named this contact themselves (a profile name never overrides it).
    #[serde(default = "yes")]
    pub named: bool,
    /// From the peer's profile (fetched on request, peer to peer).
    #[serde(default)]
    pub profile_name: String,
    #[serde(default)]
    pub info: String,
    /// `data:` URL, or empty.
    #[serde(default)]
    pub avatar: String,
    /// When the profile was last received (0 = never).
    #[serde(default)]
    pub profile_at: u64,
    /// No notifications for this contact's messages.
    #[serde(default)]
    pub muted: bool,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Blocked {
    pub id: String,
    pub name: String,
    pub blocked_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub contact: String,
    pub msg_id: String,
    pub outgoing: bool,
    pub body: String,
    /// Sender's timestamp.
    pub ts: u64,
    /// Local timestamp (send or receive time), used for ordering.
    pub local_ts: u64,
    pub status: MsgStatus,
    /// Attachment; `body` is empty for a file message.
    #[serde(default)]
    pub file: Option<FileInfo>,
    /// Group chats: who wrote an incoming message (`contact` is the group's chat id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// A reply: the quoted message's id in the same chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupMember {
    pub id: String,
    /// Contact name, else the name from their profile, else empty.
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Group {
    /// Chat id, `grp-<hex>`.
    pub id: String,
    pub name: String,
    /// Membership version: only a newer state from the admin replaces it.
    pub version: u32,
    /// The admin comes first.
    pub members: Vec<GroupMember>,
    /// We are a member (false: we were removed; the history stays).
    pub active: bool,
    /// An invitation from someone who is not a contact, not accepted yet: nothing from
    /// the group is taken in (no messages, files or channels to its members) until it is.
    #[serde(default)]
    pub invited: bool,
    pub muted: bool,
    pub created_at: u64,
    /// The group's picture (`data:` URL, or empty). Set by the admin; members fetch it
    /// from the admin peer to peer.
    #[serde(default)]
    pub avatar: String,
}

/// One envelope of a group message on its way to one member (or a file for them).
pub struct OutRow {
    pub grp: String,
    pub msg_id: String,
    pub member: String,
    pub kind: u8,
    pub body: Vec<u8>,
    pub ts: u64,
    pub attempts: u32,
}

/// How long the ids of deleted received messages are kept: longer than any copy
/// can come back (mailbox and Nostr keep envelopes 7 days).
const DELETED_KEEP: u64 = 8 * 24 * 3600;

/// `group_outbox.kind` of a file (envelope kinds are 1 and up).
pub const OUT_FILE: u8 = 0;

pub struct Retry {
    pub contact: String,
    pub msg_id: String,
    pub body: String,
    pub ts: u64,
    pub attempts: u32,
    pub reply_to: Option<String>,
}

pub struct FileRetry {
    pub contact: String,
    pub msg_id: String,
    pub attempts: u32,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS contacts(
                id TEXT PRIMARY KEY, name TEXT NOT NULL, added_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS messages(
                contact TEXT NOT NULL, msg_id TEXT NOT NULL, outgoing INTEGER NOT NULL,
                body TEXT NOT NULL, ts INTEGER NOT NULL, local_ts INTEGER NOT NULL,
                status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                next_retry INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(contact, msg_id, outgoing));
             CREATE INDEX IF NOT EXISTS messages_by_contact ON messages(contact, local_ts);
             CREATE TABLE IF NOT EXISTS blocked(
                id TEXT PRIMARY KEY, name TEXT NOT NULL, blocked_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS groups(
                id TEXT PRIMARY KEY, name TEXT NOT NULL, version INTEGER NOT NULL,
                active INTEGER NOT NULL, muted INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
                invited INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS group_members(
                grp TEXT NOT NULL, member TEXT NOT NULL, pos INTEGER NOT NULL,
                since INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(grp, member));
             CREATE TABLE IF NOT EXISTS member_names(member TEXT PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS left_groups(id TEXT PRIMARY KEY, version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS group_outbox(
                grp TEXT NOT NULL, msg_id TEXT NOT NULL, member TEXT NOT NULL, kind INTEGER NOT NULL,
                body BLOB NOT NULL, ts INTEGER NOT NULL, status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0, next_retry INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(msg_id, member));
             CREATE INDEX IF NOT EXISTS group_outbox_due ON group_outbox(status, next_retry);
             CREATE TABLE IF NOT EXISTS deleted_messages(
                contact TEXT NOT NULL, msg_id TEXT NOT NULL, deleted_at INTEGER NOT NULL,
                PRIMARY KEY(contact, msg_id));
             CREATE TABLE IF NOT EXISTS blob_inbox(
                chat TEXT NOT NULL, msg_id TEXT NOT NULL, sender TEXT NOT NULL, notice BLOB NOT NULL,
                ts INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, next_try INTEGER NOT NULL DEFAULT 0,
                added INTEGER NOT NULL, PRIMARY KEY(chat, msg_id));
             CREATE TABLE IF NOT EXISTS anchors(
                line TEXT NOT NULL, source TEXT NOT NULL, name TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1, hidden INTEGER NOT NULL DEFAULT 0,
                added INTEGER NOT NULL, PRIMARY KEY(line, source));",
        )?;
        // Columns added after the first release.
        for (table, col, def) in [
            ("contacts", "named", "INTEGER NOT NULL DEFAULT 1"),
            ("contacts", "profile_name", "TEXT NOT NULL DEFAULT ''"),
            ("contacts", "info", "TEXT NOT NULL DEFAULT ''"),
            ("contacts", "avatar", "BLOB"),
            ("contacts", "profile_at", "INTEGER NOT NULL DEFAULT 0"),
            ("contacts", "muted", "INTEGER NOT NULL DEFAULT 0"),
            ("messages", "file_name", "TEXT"),
            ("messages", "file_size", "INTEGER"),
            ("messages", "sender", "TEXT"),
            ("messages", "reply_to", "TEXT"),
            ("group_members", "since", "INTEGER NOT NULL DEFAULT 0"),
            ("groups", "invited", "INTEGER NOT NULL DEFAULT 0"),
            ("groups", "avatar", "BLOB"),
            // When the picture was last got from the admin (0 = to fetch again).
            ("groups", "avatar_at", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            let exists: bool = conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1)"),
                [col],
                |r| r.get(0),
            )?;
            if !exists {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"))?;
                if col == "named" {
                    // Contacts added automatically before were named by their short ID.
                    conn.execute("UPDATE contacts SET named=0 WHERE name LIKE 'roa1%…%'", [])?;
                }
            }
        }
        Ok(Self { conn })
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_meta(&self, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM meta WHERE key=?1", [key])?;
        Ok(())
    }

    /// Swaps in a new identity, keeping contacts and history. Restart the node afterwards.
    pub fn set_identity(&self, identity: &Identity, now: u64) -> Result<()> {
        self.set_meta("identity", &identity.secret_bytes())?;
        self.delete_meta("words_confirmed")?;
        self.delete_meta("words_reminder_hidden")?;
        // Contacts know only the old ID: introduce ourselves to each of them again.
        self.set_u64("id_since", now)
    }

    pub fn get_u64(&self, key: &str) -> Result<Option<u64>> {
        Ok(self
            .get_meta(key)?
            .and_then(|v| v.try_into().ok())
            .map(u64::from_be_bytes))
    }

    pub fn set_u64(&self, key: &str, v: u64) -> Result<()> {
        self.set_meta(key, &v.to_be_bytes())
    }

    pub fn load_or_create_identity(&self) -> Result<Identity> {
        if let Some(secret) = self.get_meta("identity")? {
            return Identity::from_secret(&secret);
        }
        let id = Identity::generate();
        self.set_meta("identity", &id.secret_bytes())?;
        Ok(id)
    }

    /// Adds a contact or renames it. `named`: the user typed this name (else it is a placeholder).
    pub fn upsert_contact(&self, id: &str, name: &str, named: bool, now: u64) -> Result<Contact> {
        self.conn.execute(
            "INSERT INTO contacts(id, name, added_at, named) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, named=excluded.named",
            params![id, name, now, named],
        )?;
        self.contact(id)?.ok_or_else(|| anyhow::anyhow!("contact vanished"))
    }

    const CONTACT_COLS: &'static str = "id, name, added_at, named, profile_name, info, avatar, profile_at, muted";

    fn contact_row(r: &rusqlite::Row) -> rusqlite::Result<Contact> {
        let name: String = r.get(1)?;
        let named: bool = r.get(3)?;
        let profile_name: String = r.get(4)?;
        let avatar: Option<Vec<u8>> = r.get(6)?;
        Ok(Contact {
            id: r.get(0)?,
            name: if !named && !profile_name.is_empty() { profile_name.clone() } else { name },
            added_at: r.get(2)?,
            named,
            profile_name,
            info: r.get(5)?,
            avatar: avatar.map(|a| crate::profile::data_url(&a)).unwrap_or_default(),
            profile_at: r.get(7)?,
            muted: r.get(8)?,
        })
    }

    pub fn contact(&self, id: &str) -> Result<Option<Contact>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {} FROM contacts WHERE id=?1", Self::CONTACT_COLS),
                [id],
                Self::contact_row,
            )
            .optional()?)
    }

    pub fn contacts(&self) -> Result<Vec<Contact>> {
        let mut st = self.conn.prepare(&format!("SELECT {} FROM contacts", Self::CONTACT_COLS))?;
        let rows = st.query_map([], Self::contact_row)?;
        let mut v: Vec<Contact> = rows.collect::<Result<_, _>>()?;
        v.sort_by_key(|c| c.name.to_lowercase());
        Ok(v)
    }

    pub fn set_muted(&self, id: &str, muted: bool) -> Result<()> {
        self.conn.execute("UPDATE contacts SET muted=?2 WHERE id=?1", params![id, muted])?;
        Ok(())
    }

    /// The contact's profile is to be fetched again (when they are next online).
    pub fn mark_profile_stale(&self, id: &str) -> Result<()> {
        self.conn.execute("UPDATE contacts SET profile_at=0 WHERE id=?1", [id])?;
        Ok(())
    }

    /// Stores a contact's profile as they sent it.
    pub fn set_contact_profile(&self, id: &str, name: &str, info: &str, avatar: Option<&[u8]>, now: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE contacts SET profile_name=?2, info=?3, avatar=?4, profile_at=?5 WHERE id=?1",
            params![id, name, info, avatar, now],
        )?;
        Ok(())
    }

    /// Removes a contact and the whole conversation with them.
    pub fn delete_contact(&self, id: &str, now: u64) -> Result<()> {
        self.forget_messages(id, now)?;
        self.conn.execute("DELETE FROM contacts WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn clear_chat(&self, id: &str, now: u64) -> Result<()> {
        self.forget_messages(id, now)
    }

    /// Deletes a chat's messages. The ids of received ones are kept for a while: the
    /// same envelopes are still in the drops and mailboxes (and the sender may resend),
    /// and must not bring the messages back.
    fn forget_messages(&self, id: &str, now: u64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM deleted_messages WHERE deleted_at < ?1",
            [now.saturating_sub(DELETED_KEEP)],
        )?;
        self.conn.execute(
            "INSERT OR IGNORE INTO deleted_messages(contact, msg_id, deleted_at)
             SELECT contact, msg_id, ?2 FROM messages WHERE contact=?1 AND outgoing=0",
            params![id, now],
        )?;
        self.conn.execute("DELETE FROM messages WHERE contact=?1", [id])?;
        Ok(())
    }

    /// Whether a received message was deleted by the user (so a copy arriving again is dropped).
    pub fn was_deleted(&self, contact: &str, msg_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM deleted_messages WHERE contact=?1 AND msg_id=?2)",
            params![contact, msg_id],
            |r| r.get(0),
        )?)
    }

    pub fn block(&self, id: &str, name: &str, now: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO blocked(id, name, blocked_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name",
            params![id, name, now],
        )?;
        Ok(())
    }

    pub fn unblock(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM blocked WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn blocked(&self) -> Result<Vec<Blocked>> {
        let mut st = self
            .conn
            .prepare("SELECT id, name, blocked_at FROM blocked ORDER BY blocked_at DESC")?;
        let rows = st.query_map([], |r| {
            Ok(Blocked {
                id: r.get(0)?,
                name: r.get(1)?,
                blocked_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether the peer has shown they know us (wrote to us or acknowledged a message)
    /// since `since`, e.g. since we changed our ID.
    pub fn peer_confirmed(&self, contact: &str, since: u64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages
               WHERE contact=?1 AND local_ts>=?2 AND (outgoing=0 OR status='delivered'))",
            params![contact, since],
            |r| r.get(0),
        )?)
    }

    pub fn insert_outgoing(
        &self,
        contact: &str,
        msg_id: &str,
        body: &str,
        ts: u64,
        next_retry: u64,
        file: Option<&FileInfo>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO messages(contact, msg_id, outgoing, body, ts, local_ts, status, attempts, next_retry,
                                  file_name, file_size)
             VALUES(?1, ?2, 1, ?3, ?4, ?4, 'pending', 0, ?5, ?6, ?7)",
            params![contact, msg_id, body, ts, next_retry, file.map(|f| &f.name), file.map(|f| f.size)],
        )?;
        Ok(())
    }

    /// Returns false if the message was already stored (duplicate).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_incoming(
        &self,
        contact: &str,
        msg_id: &str,
        body: &str,
        ts: u64,
        now: u64,
        file: Option<&FileInfo>,
        sender: Option<&str>,
    ) -> Result<bool> {
        // A message the user deleted counts as a duplicate.
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO messages(contact, msg_id, outgoing, body, ts, local_ts, status, file_name, file_size,
                                            sender)
             SELECT ?1, ?2, 0, ?3, ?4, ?5, 'received', ?6, ?7, ?8
             WHERE NOT EXISTS(SELECT 1 FROM deleted_messages WHERE contact=?1 AND msg_id=?2)",
            params![contact, msg_id, body, ts, now, file.map(|f| &f.name), file.map(|f| f.size), sender],
        )?;
        Ok(n > 0)
    }

    /// Marks a stored message as a reply to `reply_to` (a message id in the same chat).
    pub fn set_reply_to(&self, contact: &str, msg_id: &str, outgoing: bool, reply_to: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET reply_to=?4 WHERE contact=?1 AND msg_id=?2 AND outgoing=?3",
            params![contact, msg_id, outgoing, reply_to],
        )?;
        Ok(())
    }

    /// Whether the chat has a message with this id, sent or received.
    pub fn chat_has(&self, contact: &str, msg_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE contact=?1 AND msg_id=?2)",
            params![contact, msg_id],
            |r| r.get(0),
        )?)
    }

    pub fn has_message(&self, contact: &str, msg_id: &str, outgoing: bool) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE contact=?1 AND msg_id=?2 AND outgoing=?3)",
            params![contact, msg_id, outgoing],
            |r| r.get(0),
        )?)
    }

    pub fn message(&self, contact: &str, msg_id: &str, outgoing: bool) -> Result<Option<Message>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {} FROM messages WHERE contact=?1 AND msg_id=?2 AND outgoing=?3", Self::MSG_COLS),
                params![contact, msg_id, outgoing],
                Self::message_row,
            )
            .optional()?)
    }

    /// Sets an outgoing file message's status (files move both ways: failed -> pending on resend).
    pub fn set_file_status(&self, contact: &str, msg_id: &str, status: MsgStatus) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET status=?3 WHERE contact=?1 AND msg_id=?2 AND outgoing=1 AND file_name IS NOT NULL",
            params![contact, msg_id, status.as_str()],
        )?;
        Ok(())
    }

    /// Moves an outgoing message forward (pending -> sent -> delivered). Returns true if changed.
    pub fn advance_status(&self, contact: &str, msg_id: &str, status: MsgStatus) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE messages SET status=?3
             WHERE contact=?1 AND msg_id=?2 AND outgoing=1 AND status!='delivered'
               AND (?3='delivered' OR status='pending')",
            params![contact, msg_id, status.as_str()],
        )?;
        Ok(n > 0)
    }

    const MSG_COLS: &'static str = "contact, msg_id, outgoing, body, ts, local_ts, status, file_name, file_size, sender, reply_to";

    fn message_row(r: &rusqlite::Row) -> rusqlite::Result<Message> {
        let file_name: Option<String> = r.get(7)?;
        let file_size: Option<u64> = r.get(8)?;
        Ok(Message {
            contact: r.get(0)?,
            msg_id: r.get(1)?,
            outgoing: r.get::<_, i64>(2)? != 0,
            body: r.get(3)?,
            ts: r.get(4)?,
            local_ts: r.get(5)?,
            status: MsgStatus::parse(&r.get::<_, String>(6)?),
            file: file_name.map(|name| FileInfo {
                name,
                size: file_size.unwrap_or(0),
            }),
            sender: r.get(9)?,
            reply_to: r.get(10)?,
        })
    }

    pub fn history(&self, contact: &str, limit: u32) -> Result<Vec<Message>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {} FROM messages WHERE contact=?1 ORDER BY local_ts DESC, rowid DESC LIMIT ?2",
            Self::MSG_COLS
        ))?;
        let rows = st.query_map(params![contact, limit], Self::message_row)?;
        let mut v: Vec<Message> = rows.collect::<Result<_, _>>()?;
        v.reverse();
        Ok(v)
    }

    pub fn due_retries(&self, now: u64, max_age: u64) -> Result<Vec<Retry>> {
        let mut st = self.conn.prepare(
            "SELECT contact, msg_id, body, ts, attempts, reply_to FROM messages
             WHERE outgoing=1 AND status IN ('pending','sent') AND next_retry<=?1 AND ts>?2
               AND file_name IS NULL AND contact NOT LIKE 'grp-%'",
        )?;
        let rows = st.query_map(params![now, now.saturating_sub(max_age)], |r| {
            Ok(Retry {
                contact: r.get(0)?,
                msg_id: r.get(1)?,
                body: r.get(2)?,
                ts: r.get(3)?,
                attempts: r.get(4)?,
                reply_to: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Outgoing files to hand over again: failed ones whose time has come (next_retry > 0
    /// means automatic retries are on), sent after `now - max_age`.
    pub fn due_file_retries(&self, now: u64, max_age: u64) -> Result<Vec<FileRetry>> {
        let mut st = self.conn.prepare(
            "SELECT contact, msg_id, attempts FROM messages
             WHERE outgoing=1 AND file_name IS NOT NULL AND status='failed'
               AND next_retry>0 AND next_retry<=?1 AND ts>?2",
        )?;
        let rows = st.query_map(params![now, now.saturating_sub(max_age)], |r| {
            Ok(FileRetry {
                contact: r.get(0)?,
                msg_id: r.get(1)?,
                attempts: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The contact is online: make their failed files (sent after `now - max_age`) due now.
    /// Returns how many there are.
    pub fn wake_file_retries(&self, contact: &str, now: u64, max_age: u64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE messages SET next_retry=?2
             WHERE contact=?1 AND outgoing=1 AND file_name IS NOT NULL AND status='failed'
               AND next_retry>0 AND ts>?3",
            params![contact, now, now.saturating_sub(max_age)],
        )?)
    }

    /// Files that were being sent when the app stopped: mark them failed, retry at `retry_at`.
    pub fn fail_interrupted_files(&self, retry_at: u64) -> Result<usize> {
        self.conn.execute(
            "UPDATE group_outbox SET status='failed', next_retry=?1 WHERE kind=0 AND status='pending'",
            params![retry_at],
        )?;
        self.conn.execute(
            "UPDATE messages SET status='failed'
             WHERE outgoing=1 AND file_name IS NOT NULL AND status='pending' AND contact LIKE 'grp-%'
               AND EXISTS(SELECT 1 FROM group_outbox o WHERE o.msg_id=messages.msg_id AND o.status='failed')",
            [],
        )?;
        Ok(self.conn.execute(
            "UPDATE messages SET status='failed', next_retry=?1
             WHERE outgoing=1 AND file_name IS NOT NULL AND status='pending' AND contact NOT LIKE 'grp-%'",
            params![retry_at],
        )?)
    }

    /// Contacts we exchanged messages with since `since`, most recent first.
    pub fn recent_contacts(&self, since: u64, limit: u32) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT m.contact FROM messages m JOIN contacts c ON c.id=m.contact
             WHERE m.local_ts>=?1 GROUP BY m.contact ORDER BY MAX(m.local_ts) DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![since, limit], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn schedule_retry(&self, contact: &str, msg_id: &str, attempts: u32, next_retry: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET attempts=?3, next_retry=?4 WHERE contact=?1 AND msg_id=?2 AND outgoing=1",
            params![contact, msg_id, attempts, next_retry],
        )?;
        Ok(())
    }

    pub fn all_messages(&self) -> Result<Vec<Message>> {
        let mut v = Vec::new();
        for c in self.contacts()? {
            v.extend(self.history(&c.id, u32::MAX)?);
        }
        for g in self.groups()? {
            v.extend(self.history(&g.id, u32::MAX)?);
        }
        Ok(v)
    }

    /// Replaces the whole profile (identity, contacts, history) in one transaction.
    /// The running node keeps the old identity in memory: restart it afterwards.
    pub fn replace_profile(
        &mut self,
        identity: &Identity,
        contacts: &[Contact],
        groups: &[Group],
        messages: &[Message],
        now: u64,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        for t in ["messages", "contacts", "groups", "group_members", "group_outbox", "member_names"] {
            tx.execute(&format!("DELETE FROM {t}"), [])?;
        }
        tx.execute(
            "INSERT INTO meta(key, value) VALUES('identity', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [&identity.secret_bytes()[..]],
        )?;
        // Look back 24 h on store-and-forward channels after the restart.
        tx.execute(
            "INSERT INTO meta(key, value) VALUES('last_seen', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [&now.saturating_sub(24 * 3600).to_be_bytes()[..]],
        )?;
        for c in contacts {
            tx.execute(
                "INSERT OR REPLACE INTO contacts(id, name, added_at, named, profile_name, info, avatar, profile_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    c.id,
                    c.name,
                    c.added_at,
                    c.named,
                    c.profile_name,
                    c.info,
                    crate::profile::parse_data_url(&c.avatar),
                    c.profile_at
                ],
            )?;
        }
        for g in groups {
            Self::write_group(&tx, g)?;
            // Kept from the backup, but asked for again: the admin may have changed it.
            tx.execute(
                "UPDATE groups SET avatar=?2, avatar_at=0 WHERE id=?1",
                params![g.id, crate::profile::parse_data_url(&g.avatar)],
            )?;
            for m in &g.members {
                let known = contacts.iter().any(|c| c.id == m.id);
                if !known && !m.name.is_empty() {
                    tx.execute(
                        "INSERT OR REPLACE INTO member_names(member, name) VALUES(?1, ?2)",
                        params![m.id, m.name],
                    )?;
                }
            }
        }
        for m in messages {
            // Pending files cannot be resumed from a backup: their bytes are not in it.
            let status = match (m.status, &m.file) {
                (MsgStatus::Pending | MsgStatus::Sent, Some(_)) => MsgStatus::Failed,
                (s, _) => s,
            };
            tx.execute(
                "INSERT OR IGNORE INTO messages(contact, msg_id, outgoing, body, ts, local_ts, status, attempts, next_retry,
                                                file_name, file_size, sender)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10, ?11)",
                params![
                    m.contact,
                    m.msg_id,
                    m.outgoing as i64,
                    m.body,
                    m.ts,
                    m.local_ts,
                    status.as_str(),
                    now,
                    m.file.as_ref().map(|f| &f.name),
                    m.file.as_ref().map(|f| f.size),
                    m.sender
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

// ---- groups ----
impl Store {
    fn write_group(c: &Connection, g: &Group) -> Result<()> {
        c.execute(
            "INSERT INTO groups(id, name, version, active, muted, created_at, invited) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, version=excluded.version, active=excluded.active",
            params![g.id, g.name, g.version, g.active, g.muted, g.created_at, g.invited],
        )?;
        // Members who stay keep the version they joined in; new ones joined in this one.
        let since: std::collections::HashMap<String, u32> = {
            let mut st = c.prepare("SELECT member, since FROM group_members WHERE grp=?1")?;
            let rows = st.query_map([&g.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        c.execute("DELETE FROM group_members WHERE grp=?1", [&g.id])?;
        for (pos, m) in g.members.iter().enumerate() {
            c.execute(
                "INSERT INTO group_members(grp, member, pos, since) VALUES(?1, ?2, ?3, ?4)",
                params![g.id, m.id, pos as i64, since.get(&m.id).copied().unwrap_or(g.version)],
            )?;
        }
        Ok(())
    }

    /// Adds or replaces a group with its member list (`muted` and `created_at` stay as first stored).
    pub fn save_group(&self, g: &Group) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        Self::write_group(&tx, g)?;
        tx.commit()?;
        Ok(())
    }

    fn members_of(&self, id: &str) -> Result<Vec<GroupMember>> {
        let mut st = self.conn.prepare(
            "SELECT m.member,
                    CASE WHEN c.id IS NULL THEN COALESCE(n.name, '')
                         WHEN c.named=0 AND c.profile_name!='' THEN c.profile_name
                         ELSE c.name END
             FROM group_members m
             LEFT JOIN contacts c ON c.id=m.member
             LEFT JOIN member_names n ON n.member=m.member
             WHERE m.grp=?1 ORDER BY m.pos",
        )?;
        let rows = st.query_map([id], |r| {
            Ok(GroupMember {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn group(&self, id: &str) -> Result<Option<Group>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, name, version, active, muted, created_at, invited, avatar FROM groups WHERE id=?1",
                [id],
                |r| {
                    let avatar: Option<Vec<u8>> = r.get(7)?;
                    Ok(Group {
                        avatar: avatar.map(|a| crate::profile::data_url(&a)).unwrap_or_default(),
                        id: r.get(0)?,
                        name: r.get(1)?,
                        version: r.get(2)?,
                        members: Vec::new(),
                        active: r.get(3)?,
                        invited: r.get(6)?,
                        muted: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                },
            )
            .optional()?;
        let Some(mut g) = row else { return Ok(None) };
        g.members = self.members_of(id)?;
        Ok(Some(g))
    }

    pub fn groups(&self) -> Result<Vec<Group>> {
        let ids: Vec<String> = {
            let mut st = self.conn.prepare("SELECT id FROM groups")?;
            let rows = st.query_map([], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let mut v = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(g) = self.group(&id)? {
                v.push(g);
            }
        }
        v.sort_by_key(|g| g.name.to_lowercase());
        Ok(v)
    }

    /// Stores the group's picture (None: no picture) as got at `at` (0: to fetch again).
    pub fn set_group_avatar(&self, id: &str, avatar: Option<&[u8]>, at: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE groups SET avatar=?2, avatar_at=?3 WHERE id=?1",
            params![id, avatar, at],
        )?;
        Ok(())
    }

    /// The group's picture is to be fetched again from its admin (it may have changed).
    pub fn mark_group_avatar_stale(&self, id: &str) -> Result<()> {
        self.conn.execute("UPDATE groups SET avatar_at=0 WHERE id=?1", [id])?;
        Ok(())
    }

    /// Groups we are in whose picture is to be fetched from `admin`.
    pub fn stale_group_avatars(&self, admin: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT g.id FROM groups g JOIN group_members m ON m.grp=g.id AND m.pos=0
             WHERE m.member=?1 AND g.avatar_at=0 AND g.active=1 AND g.invited=0",
        )?;
        let rows = st.query_map([admin], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The member-list version in which `member` joined the group (as we saw it).
    pub fn member_since(&self, grp: &str, member: &str) -> Result<Option<u32>> {
        Ok(self
            .conn
            .query_row(
                "SELECT since FROM group_members WHERE grp=?1 AND member=?2",
                params![grp, member],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The member-list version a group had when we left it (None: never left it).
    pub fn left_version(&self, id: &str) -> Result<Option<u32>> {
        Ok(self
            .conn
            .query_row("SELECT version FROM left_groups WHERE id=?1", [id], |r| r.get(0))
            .optional()?)
    }

    /// The user accepted the invitation.
    pub fn accept_group(&self, id: &str) -> Result<()> {
        self.conn.execute("UPDATE groups SET invited=0 WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn set_group_active(&self, id: &str, active: bool) -> Result<()> {
        self.conn.execute("UPDATE groups SET active=?2 WHERE id=?1", params![id, active])?;
        Ok(())
    }

    pub fn set_group_muted(&self, id: &str, muted: bool) -> Result<()> {
        self.conn.execute("UPDATE groups SET muted=?2 WHERE id=?1", params![id, muted])?;
        Ok(())
    }

    /// Removes a group, its conversation and its messages still on their way. Member
    /// lists and "I left" stay queued until the others have them.
    pub fn delete_group(&self, id: &str) -> Result<()> {
        // A member list still on its way from before must not bring the group back.
        self.conn.execute(
            "INSERT OR REPLACE INTO left_groups(id, version) SELECT id, version FROM groups WHERE id=?1",
            [id],
        )?;
        for sql in [
            "DELETE FROM messages WHERE contact=?1",
            "DELETE FROM group_outbox WHERE grp=?1 AND kind IN (0, 4, 8)",
            "DELETE FROM group_members WHERE grp=?1",
            "DELETE FROM groups WHERE id=?1",
        ] {
            self.conn.execute(sql, [id])?;
        }
        Ok(())
    }

    /// A group member's name from their profile (for members who are not contacts).
    pub fn set_member_name(&self, member: &str, name: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO member_names(member, name) VALUES(?1, ?2)
             ON CONFLICT(member) DO UPDATE SET name=excluded.name",
            params![member, name],
        )?;
        Ok(())
    }

    /// The profile name we have for a group member who is not a contact.
    pub fn member_name(&self, member: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT name FROM member_names WHERE member=?1", [member], |r| r.get(0))
            .optional()?)
    }

    /// Everyone in the groups we are in (ourselves included), and whoever still has
    /// group envelopes coming from us (e.g. "I left").
    pub fn group_peers(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT m.member FROM group_members m JOIN groups g ON g.id=m.grp WHERE g.active=1 AND g.invited=0
             UNION SELECT member FROM group_outbox WHERE status IN ('pending','sent')",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether `member` is in one of the groups we are in.
    pub fn shares_group(&self, member: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM group_members m JOIN groups g ON g.id=m.grp
               WHERE g.active=1 AND m.member=?1)",
            [member],
            |r| r.get(0),
        )?)
    }

    pub fn outbox_add(&self, r: &OutRow, status: MsgStatus, next_retry: u64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO group_outbox(grp, msg_id, member, kind, body, ts, status, attempts, next_retry)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![r.grp, r.msg_id, r.member, r.kind, r.body, r.ts, status.as_str(), r.attempts, next_retry],
        )?;
        Ok(())
    }

    /// Sets one member's status of a group message. Returns true if it changed.
    pub fn outbox_set(&self, msg_id: &str, member: &str, status: MsgStatus) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE group_outbox SET status=?3 WHERE msg_id=?1 AND member=?2 AND status!=?3 AND status!='delivered'",
            params![msg_id, member, status.as_str()],
        )? > 0)
    }

    /// Accepted by a transport: pending -> sent. Returns true if it changed.
    pub fn outbox_mark_sent(&self, msg_id: &str, member: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE group_outbox SET status='sent' WHERE msg_id=?1 AND member=?2 AND status='pending'",
            params![msg_id, member],
        )? > 0)
    }

    /// The member acknowledged an envelope: returns its group and kind if this is news.
    pub fn outbox_ack(&self, msg_id: &str, member: &str) -> Result<Option<(String, u8)>> {
        let row: Option<(String, u8)> = self
            .conn
            .query_row(
                "SELECT grp, kind FROM group_outbox
                 WHERE msg_id=?1 AND member=?2 AND kind!=0 AND status!='delivered'",
                params![msg_id, member],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if row.is_some() {
            self.conn.execute(
                "UPDATE group_outbox SET status='delivered', next_retry=0 WHERE msg_id=?1 AND member=?2",
                params![msg_id, member],
            )?;
        }
        Ok(row)
    }

    fn out_rows(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<OutRow>> {
        let mut st = self.conn.prepare(sql)?;
        let rows = st.query_map(p, |r| {
            Ok(OutRow {
                grp: r.get(0)?,
                msg_id: r.get(1)?,
                member: r.get(2)?,
                kind: r.get(3)?,
                body: r.get(4)?,
                ts: r.get(5)?,
                attempts: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Group envelopes not yet acknowledged whose time has come (sent after `now - max_age`).
    pub fn outbox_due(&self, now: u64, max_age: u64) -> Result<Vec<OutRow>> {
        self.out_rows(
            "SELECT grp, msg_id, member, kind, body, ts, attempts FROM group_outbox
             WHERE kind!=0 AND status IN ('pending','sent') AND next_retry<=?1 AND ts>?2",
            params![now, now.saturating_sub(max_age)],
        )
    }

    /// Group files to hand over again (failed, automatic retry due).
    pub fn outbox_due_files(&self, now: u64, max_age: u64) -> Result<Vec<OutRow>> {
        self.out_rows(
            "SELECT grp, msg_id, member, kind, body, ts, attempts FROM group_outbox
             WHERE kind=0 AND status='failed' AND next_retry>0 AND next_retry<=?1 AND ts>?2",
            params![now, now.saturating_sub(max_age)],
        )
    }

    /// Failed file copies of one group message.
    pub fn outbox_failed(&self, msg_id: &str) -> Result<Vec<OutRow>> {
        self.out_rows(
            "SELECT grp, msg_id, member, kind, body, ts, attempts FROM group_outbox
             WHERE msg_id=?1 AND kind=0 AND status='failed'",
            params![msg_id],
        )
    }

    pub fn outbox_schedule(&self, msg_id: &str, member: &str, attempts: u32, next_retry: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE group_outbox SET attempts=?3, next_retry=?4 WHERE msg_id=?1 AND member=?2",
            params![msg_id, member, attempts, next_retry],
        )?;
        Ok(())
    }

    /// The member is online: whatever is still on its way to them becomes due now.
    pub fn outbox_wake(&self, member: &str, now: u64, max_age: u64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE group_outbox SET next_retry=?2
             WHERE member=?1 AND ts>?3 AND next_retry>0
               AND ((kind!=0 AND status IN ('pending','sent')) OR (kind=0 AND status='failed'))",
            params![member, now, now.saturating_sub(max_age)],
        )?)
    }

    /// Stops sending a group's undelivered envelopes to a member (`kind`: only of that kind).
    pub fn outbox_forget(&self, grp: &str, member: &str, kind: Option<u8>) -> Result<()> {
        self.conn.execute(
            "DELETE FROM group_outbox WHERE grp=?1 AND member=?2 AND status!='delivered'
               AND (?3 IS NULL OR kind=?3)",
            params![grp, member, kind],
        )?;
        Ok(())
    }

    /// Where each copy of a group message is.
    pub fn outbox_statuses(&self, msg_id: &str) -> Result<Vec<MsgStatus>> {
        let mut st = self.conn.prepare("SELECT status FROM group_outbox WHERE msg_id=?1")?;
        let rows = st.query_map([msg_id], |r| r.get::<_, String>(0))?;
        Ok(rows.map(|r| r.map(|s| MsgStatus::parse(&s))).collect::<Result<_, _>>()?)
    }

    /// Sets an outgoing message's status. Returns true if it changed.
    pub fn set_status(&self, chat: &str, msg_id: &str, status: MsgStatus) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE messages SET status=?3 WHERE contact=?1 AND msg_id=?2 AND outgoing=1 AND status!=?3",
            params![chat, msg_id, status.as_str()],
        )? > 0)
    }

    /// Whether the member has shown they know us: acknowledged a group envelope, or wrote.
    pub fn member_confirmed(&self, member: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM group_outbox WHERE member=?1 AND status='delivered' AND kind!=0)
                 OR EXISTS(SELECT 1 FROM messages WHERE sender=?1)",
            [member],
            |r| r.get(0),
        )?)
    }

    // ---- files parked on anchor nodes for us (transport::blob) ----

    /// Remembers a file to fetch. False if it is known already.
    pub fn add_blob_inbox(&self, chat: &str, msg_id: &str, sender: &str, notice: &[u8], ts: u64, now: u64) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO blob_inbox(chat, msg_id, sender, notice, ts, added) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![chat, msg_id, sender, notice, ts, now],
        )? > 0)
    }

    /// Files due for a (re)try; ones older than `max_age` are dropped first.
    pub fn due_blob_inbox(&self, now: u64, max_age: u64) -> Result<Vec<BlobInbox>> {
        self.conn.execute("DELETE FROM blob_inbox WHERE added < ?1", [now.saturating_sub(max_age)])?;
        let mut st = self.conn.prepare(
            "SELECT chat, msg_id, sender, notice, ts, attempts FROM blob_inbox WHERE next_try <= ?1",
        )?;
        let rows = st.query_map([now], |r| {
            Ok(BlobInbox {
                chat: r.get(0)?,
                msg_id: r.get(1)?,
                sender: r.get(2)?,
                notice: r.get(3)?,
                ts: r.get(4)?,
                attempts: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn retry_blob_inbox(&self, chat: &str, msg_id: &str, attempts: u32, next_try: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE blob_inbox SET attempts=?3, next_try=?4 WHERE chat=?1 AND msg_id=?2",
            params![chat, msg_id, attempts, next_try],
        )?;
        Ok(())
    }

    pub fn remove_blob_inbox(&self, chat: &str, msg_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM blob_inbox WHERE chat=?1 AND msg_id=?2", params![chat, msg_id])?;
        Ok(())
    }

    // ---- anchor servers (crate::anchors) ----

    /// Anchors not removed by the user: own ones first (in the order added), then
    /// those from contacts (newest first).
    pub fn anchors(&self) -> Result<Vec<AnchorRow>> {
        let mut st = self.conn.prepare(
            "SELECT line, source, name, enabled, added FROM anchors WHERE hidden=0
             ORDER BY source!='' , CASE WHEN source='' THEN added ELSE -added END, line",
        )?;
        let rows = st.query_map([], |r| {
            Ok(AnchorRow {
                line: r.get(0)?,
                source: r.get(1)?,
                name: r.get(2)?,
                enabled: r.get(3)?,
                added: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Adds (or brings back and enables) one of the user's own anchors.
    /// False if `max` own anchors are there already and this one is new.
    pub fn add_own_anchor(&self, line: &str, name: &str, now: u64, max: usize) -> Result<bool> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM anchors WHERE line=?1 AND source='')",
            [line],
            |r| r.get(0),
        )?;
        if !exists {
            let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM anchors WHERE source=''", [], |r| r.get(0))?;
            if n as usize >= max {
                return Ok(false);
            }
        }
        self.conn.execute(
            "INSERT INTO anchors(line, source, name, enabled, hidden, added) VALUES(?1, '', ?2, 1, 0, ?3)
             ON CONFLICT(line, source) DO UPDATE SET enabled=1, hidden=0,
                name=CASE WHEN excluded.name!='' THEN excluded.name ELSE name END",
            params![line, name, now],
        )?;
        Ok(true)
    }

    /// Own anchors are deleted; ones from a contact are hidden, so the contact's next
    /// list does not bring them back.
    pub fn remove_anchor(&self, line: &str, source: &str) -> Result<()> {
        if source.is_empty() {
            self.conn.execute("DELETE FROM anchors WHERE line=?1 AND source=''", [line])?;
        } else {
            self.conn
                .execute("UPDATE anchors SET hidden=1 WHERE line=?1 AND source=?2", params![line, source])?;
        }
        Ok(())
    }

    pub fn set_anchor_enabled(&self, line: &str, source: &str, enabled: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE anchors SET enabled=?3 WHERE line=?1 AND source=?2",
            params![line, source, enabled],
        )?;
        Ok(())
    }

    /// Replaces what a contact told us. Lines the user hid stay hidden; at most `max_total`
    /// rows come from all contacts together. True if anything changed.
    pub fn replace_contact_anchors(&self, contact: &str, lines: &[String], now: u64, max_total: usize) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let old: Vec<String> = {
            let mut st = tx.prepare("SELECT line FROM anchors WHERE source=?1")?;
            let v = st.query_map([contact], |r| r.get(0))?.collect::<Result<_, _>>()?;
            v
        };
        let mut changed = false;
        for l in &old {
            if !lines.contains(l) {
                tx.execute("DELETE FROM anchors WHERE line=?1 AND source=?2", params![l, contact])?;
                changed = true;
            }
        }
        let others: i64 = tx.query_row(
            "SELECT COUNT(*) FROM anchors WHERE source!='' AND source!=?1",
            [contact],
            |r| r.get(0),
        )?;
        let mut room = max_total.saturating_sub(others as usize);
        for l in lines {
            if room == 0 {
                break;
            }
            room -= 1;
            if !old.contains(l) {
                tx.execute(
                    "INSERT OR IGNORE INTO anchors(line, source, name, enabled, hidden, added)
                     VALUES(?1, ?2, '', 1, 0, ?3)",
                    params![l, contact, now],
                )?;
                changed = true;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Forgets what a contact told us (deleted or blocked). True if there was anything.
    pub fn delete_contact_anchors(&self, contact: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM anchors WHERE source=?1", [contact])? > 0)
    }
}

/// A file parked on an anchor node, waiting to be fetched (`transport::blob`).
#[derive(Clone, Debug)]
pub struct BlobInbox {
    /// The chat it goes to: the sender's ID, or a group's chat id.
    pub chat: String,
    pub msg_id: String,
    /// Who sent it (their ID).
    pub sender: String,
    pub notice: Vec<u8>,
    pub ts: u64,
    pub attempts: u32,
}

/// One stored anchor (see `crate::anchors`). `source`: "" = added by the user,
/// else the ID of the contact who told us about it.
#[derive(Clone, Debug, Serialize)]
pub struct AnchorRow {
    pub line: String,
    pub source: String,
    pub name: String,
    pub enabled: bool,
    pub added: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_from_contacts() {
        let dir = std::env::temp_dir().join(format!("rch-store-anchors-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roachat.db");
        let _ = std::fs::remove_file(&path);
        let s = Store::open(&path).unwrap();
        assert!(s.add_own_anchor("mqtt:a.uz:8883", "A", 1, 2).unwrap());
        assert!(s.add_own_anchor("mqtt:b.uz:8883", "", 2, 2).unwrap());
        assert!(!s.add_own_anchor("mqtt:c.uz:8883", "", 3, 2).unwrap()); // over the cap
        assert!(s.add_own_anchor("mqtt:a.uz:8883", "", 4, 2).unwrap()); // existing: fine
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(s.replace_contact_anchors("roa1x", &l(&["mqtt:x1.uz:8883", "mqtt:x2.uz:8883"]), 10, 3).unwrap());
        assert!(!s.replace_contact_anchors("roa1x", &l(&["mqtt:x1.uz:8883", "mqtt:x2.uz:8883"]), 11, 3).unwrap());
        // The total cap leaves room for one more from another contact.
        s.replace_contact_anchors("roa1y", &l(&["mqtt:y1.uz:8883", "mqtt:y2.uz:8883"]), 12, 3).unwrap();
        let rows = s.anchors().unwrap();
        assert_eq!(rows.iter().filter(|r| !r.source.is_empty()).count(), 3);
        assert_eq!(rows[0].line, "mqtt:a.uz:8883");
        assert_eq!(rows[0].name, "A");
        // Hidden ones do not come back with the next list.
        s.remove_anchor("mqtt:x1.uz:8883", "roa1x").unwrap();
        s.replace_contact_anchors("roa1x", &l(&["mqtt:x1.uz:8883", "mqtt:x2.uz:8883"]), 13, 3).unwrap();
        assert!(!s.anchors().unwrap().iter().any(|r| r.line == "mqtt:x1.uz:8883"));
        assert!(s.delete_contact_anchors("roa1x").unwrap());
        assert!(s.anchors().unwrap().iter().all(|r| r.source != "roa1x"));
    }

    #[test]
    fn file_retry_schedule() {
        let dir = std::env::temp_dir().join(format!("rch-store-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roachat.db");
        let _ = std::fs::remove_file(&path);
        let s = Store::open(&path).unwrap();
        let f = FileInfo { name: "a.txt".into(), size: 3 };
        s.upsert_contact("alice", "Alice", true, 1000).unwrap();
        // One file cut off mid-transfer, one text (never a file retry).
        s.insert_outgoing("alice", "f1", "", 1000, 0, Some(&f)).unwrap();
        s.insert_outgoing("alice", "t1", "hi", 1000, 1030, None).unwrap();
        s.set_reply_to("alice", "t1", true, "f1").unwrap();
        // A cleared message does not come back when its envelope is read again.
        let file = Some(&f);
        assert!(s.insert_incoming("alice", "in1", "hey", 1000, 1001, None, None).unwrap());
        assert!(s.insert_incoming("alice", "in2", "", 1000, 1001, file, None).unwrap());
        s.clear_chat("alice", 2000).unwrap();
        assert!(!s.insert_incoming("alice", "in1", "hey", 1000, 2001, None, None).unwrap());
        assert!(s.was_deleted("alice", "in2").unwrap());
        assert!(s.history("alice", 10).unwrap().is_empty());
        // The ids are forgotten after a while.
        s.clear_chat("alice", 2000 + DELETED_KEEP + 1).unwrap();
        assert!(!s.was_deleted("alice", "in1").unwrap());
        s.insert_outgoing("alice", "f1", "", 1000, 0, Some(&f)).unwrap();
        s.insert_outgoing("alice", "t1", "hi", 1000, 1030, None).unwrap();
        s.set_reply_to("alice", "t1", true, "f1").unwrap();
        assert!(s.chat_has("alice", "f1").unwrap());
        assert!(!s.chat_has("bob", "f1").unwrap());
        assert_eq!(s.message("alice", "t1", true).unwrap().unwrap().reply_to.as_deref(), Some("f1"));
        assert_eq!(s.fail_interrupted_files(1020).unwrap(), 1);
        assert!(s.due_file_retries(1010, 3600).unwrap().is_empty());
        let due = s.due_file_retries(1020, 3600).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].msg_id, "f1");
        // Failed again, retry far away; coming online makes it due at once.
        s.schedule_retry("alice", "f1", 1, 5000).unwrap();
        assert!(s.due_file_retries(1100, 3600).unwrap().is_empty());
        assert_eq!(s.wake_file_retries("alice", 1100, 3600).unwrap(), 1);
        assert_eq!(s.due_file_retries(1100, 3600).unwrap()[0].attempts, 1);
        // Too old: left for the user to resend by hand.
        assert!(s.due_file_retries(1100 + 3600, 3600).unwrap().is_empty());
        // Delivered: no more retries.
        s.schedule_retry("alice", "f1", 1, 0).unwrap();
        s.set_file_status("alice", "f1", MsgStatus::Delivered).unwrap();
        assert_eq!(s.wake_file_retries("alice", 1200, 3600).unwrap(), 0);
        assert_eq!(s.recent_contacts(900, 10).unwrap(), vec!["alice".to_string()]);
        assert!(s.recent_contacts(2000, 10).unwrap().is_empty());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn contact_name_back_to_profile() {
        let dir = std::env::temp_dir().join(format!("rch-store-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roachat.db");
        let _ = std::fs::remove_file(&path);
        let s = Store::open(&path).unwrap();
        s.upsert_contact("bob", "Бобби", true, 1).unwrap();
        s.set_contact_profile("bob", "Bob", "", None, 5).unwrap();
        // The user's own name wins over the profile.
        let c = s.contact("bob").unwrap().unwrap();
        assert_eq!((c.name.as_str(), c.named, c.profile_at), ("Бобби", true, 5));
        // Name cleared: the known profile name shows at once, and a fresh one is wanted.
        s.upsert_contact("bob", "roa1short…", false, 6).unwrap();
        s.mark_profile_stale("bob").unwrap();
        let c = s.contact("bob").unwrap().unwrap();
        assert_eq!((c.name.as_str(), c.named, c.profile_at), ("Bob", false, 0));
        // The new profile arrives and becomes the name.
        s.set_contact_profile("bob", "Robert", "", None, 7).unwrap();
        let c = s.contact("bob").unwrap().unwrap();
        assert_eq!((c.name.as_str(), c.profile_at), ("Robert", 7));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_avatar() {
        let dir = std::env::temp_dir().join(format!("rch-store-gavatar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roachat.db");
        let _ = std::fs::remove_file(&path);
        let s = Store::open(&path).unwrap();
        let m = |id: &str| GroupMember { id: id.into(), name: String::new() };
        let g = Group {
            id: "grp-01".into(),
            name: "Team".into(),
            version: 1,
            members: vec![m("alice"), m("me")],
            active: true,
            invited: false,
            muted: false,
            created_at: 1,
            avatar: String::new(),
        };
        s.save_group(&g).unwrap();
        // New group: its picture is still to be fetched from the admin (first member).
        assert_eq!(s.stale_group_avatars("alice").unwrap(), ["grp-01"]);
        assert!(s.stale_group_avatars("me").unwrap().is_empty());
        let png = b"\x89PNG\r\n\x1a\nrest";
        s.set_group_avatar("grp-01", Some(png), 10).unwrap();
        assert!(s.stale_group_avatars("alice").unwrap().is_empty());
        // A new member list keeps the picture; it only asks for it again.
        s.save_group(&Group { version: 2, ..g.clone() }).unwrap();
        s.mark_group_avatar_stale("grp-01").unwrap();
        let got = s.group("grp-01").unwrap().unwrap();
        assert_eq!(crate::profile::parse_data_url(&got.avatar).as_deref(), Some(&png[..]));
        assert_eq!(s.stale_group_avatars("alice").unwrap(), ["grp-01"]);
        // Not asked while it is an invitation not accepted yet.
        s.save_group(&Group { id: "grp-02".into(), invited: true, ..g.clone() }).unwrap();
        assert_eq!(s.stale_group_avatars("alice").unwrap(), ["grp-01"]);
        s.set_group_avatar("grp-01", None, 11).unwrap();
        assert_eq!(s.group("grp-01").unwrap().unwrap().avatar, "");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_outbox() {
        let dir = std::env::temp_dir().join(format!("rch-store-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roachat.db");
        let _ = std::fs::remove_file(&path);
        let s = Store::open(&path).unwrap();
        s.upsert_contact("bob", "Bob", true, 1).unwrap();
        s.set_member_name("carol", "Carol P").unwrap();
        let m = |id: &str| GroupMember { id: id.into(), name: String::new() };
        let g = Group {
            id: "grp-01".into(),
            name: "Team".into(),
            version: 1,
            members: vec![m("me"), m("bob"), m("carol")],
            active: true,
            invited: false,
            muted: false,
            created_at: 1,
            avatar: String::new(),
        };
        s.save_group(&g).unwrap();
        let got = s.group("grp-01").unwrap().unwrap();
        let names: Vec<&str> = got.members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["", "Bob", "Carol P"]);
        assert!(s.shares_group("carol").unwrap());
        // An invitation from a stranger: its members get no channels until accepted,
        // and a newer member list keeps it pending.
        let inv = Group { id: "grp-02".into(), invited: true, members: vec![m("eve"), m("me")], ..g.clone() };
        s.save_group(&inv).unwrap();
        s.save_group(&Group { invited: false, version: 2, ..inv.clone() }).unwrap();
        assert!(s.group("grp-02").unwrap().unwrap().invited);
        assert!(!s.group_peers().unwrap().contains(&"eve".to_string()));
        s.accept_group("grp-02").unwrap();
        assert!(!s.group("grp-02").unwrap().unwrap().invited);
        assert!(s.group_peers().unwrap().contains(&"eve".to_string()));
        s.delete_group("grp-02").unwrap();
        // Carol leaves in v2 and is invited again in v3: she is a member since v3.
        s.save_group(&Group { version: 2, members: vec![m("me"), m("bob")], ..g.clone() }).unwrap();
        s.save_group(&Group { version: 3, ..g.clone() }).unwrap();
        assert_eq!(s.member_since("grp-01", "bob").unwrap(), Some(1));
        assert_eq!(s.member_since("grp-01", "carol").unwrap(), Some(3));
        assert!(!s.shares_group("dave").unwrap());

        // One message to two members.
        s.insert_outgoing("grp-01", "m1", "hi", 1000, 0, None).unwrap();
        for member in ["bob", "carol"] {
            let r = OutRow {
                grp: "grp-01".into(),
                msg_id: "m1".into(),
                member: member.into(),
                kind: 4,
                body: b"x".to_vec(),
                ts: 1000,
                attempts: 0,
            };
            s.outbox_add(&r, MsgStatus::Pending, 1030).unwrap();
        }
        // 1:1 retries never pick up group messages.
        assert!(s.due_retries(5000, 1 << 40).unwrap().is_empty());
        assert!(s.outbox_due(1020, 3600).unwrap().is_empty());
        assert_eq!(s.outbox_due(1030, 3600).unwrap().len(), 2);
        assert!(s.outbox_mark_sent("m1", "bob").unwrap());
        assert!(!s.outbox_mark_sent("m1", "bob").unwrap());
        assert_eq!(s.outbox_ack("m1", "bob").unwrap(), Some(("grp-01".into(), 4)));
        assert_eq!(s.outbox_ack("m1", "bob").unwrap(), None);
        assert!(s.member_confirmed("bob").unwrap());
        assert!(!s.member_confirmed("carol").unwrap());
        let mut st = s.outbox_statuses("m1").unwrap();
        st.sort_by_key(|x| x.as_str());
        assert_eq!(st, [MsgStatus::Delivered, MsgStatus::Pending]);
        // Carol comes online: due at once.
        s.outbox_schedule("m1", "carol", 3, 9000).unwrap();
        assert!(s.outbox_due(1100, 3600).unwrap().is_empty());
        assert_eq!(s.outbox_wake("carol", 1100, 3600).unwrap(), 1);
        assert_eq!(s.outbox_due(1100, 3600).unwrap()[0].attempts, 3);
        // Carol is removed: nothing more goes to her.
        s.outbox_forget("grp-01", "carol", None).unwrap();
        assert!(s.outbox_due(1100, 3600).unwrap().is_empty());
        assert!(s.set_status("grp-01", "m1", MsgStatus::Delivered).unwrap());
        assert!(!s.set_status("grp-01", "m1", MsgStatus::Delivered).unwrap());

        // Leaving keeps "I left" in the outbox until the others have it.
        let r = OutRow {
            grp: "grp-01".into(),
            msg_id: "l1".into(),
            member: "bob".into(),
            kind: 6,
            body: vec![],
            ts: 1200,
            attempts: 0,
        };
        s.outbox_add(&r, MsgStatus::Pending, 0).unwrap();
        s.delete_group("grp-01").unwrap();
        assert!(s.group("grp-01").unwrap().is_none());
        assert_eq!(s.left_version("grp-01").unwrap(), Some(3));
        assert_eq!(s.left_version("grp-99").unwrap(), None);
        assert_eq!(s.outbox_due(1300, 3600).unwrap()[0].msg_id, "l1");
        assert_eq!(s.group_peers().unwrap(), vec!["bob".to_string()]);
        assert!(s.history("grp-01", 10).unwrap().is_empty());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
