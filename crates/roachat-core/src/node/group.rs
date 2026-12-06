//! Group chats on top of the pairwise channels (wire format and rules: `crate::group`).
//!
//! Every group envelope goes to each member on its own and is tracked per member in
//! the store's group outbox until that member acknowledges it, like a 1:1 message.
//! Files go to each member peer to peer, also tracked per member.

use super::{Node, NodeEvent, FILE_RETRY_DELAYS, FILE_RETRY_MAX_AGE, RETRY_DELAYS, RETRY_MAX_AGE};
use crate::crypto::pair_keys;
use crate::drops::now_secs;
use crate::envelope::{self, Kind, Payload, REPLY_ID};
use crate::group::{self, State, GID, MAX_MEMBERS, MAX_TEXT};
use crate::identity::UserId;
use crate::profile::{self, MAX_FILE};
use crate::store::{FileInfo, Group, GroupMember, Message, MsgStatus, OutRow, OUT_FILE};
use crate::transport::Direct;
use anyhow::{anyhow, bail, Result};
use rand::{rngs::OsRng, RngCore};
use std::sync::Arc;

/// Member lists and "I left" keep being resent for this long (messages: `RETRY_MAX_AGE`).
const CONTROL_MAX_AGE: u64 = 7 * 24 * 3600;

fn new_id() -> [u8; 16] {
    let mut id = [0u8; 16];
    OsRng.fill_bytes(&mut id);
    id
}

/// `grp-1a2b3c4d` of a group chat id, enough to tell groups apart in a log.
fn short_gid(chat: &str) -> &str {
    chat.get(..12).unwrap_or(chat)
}

fn state_of(g: &Group) -> Result<State> {
    Ok(State {
        gid: group::parse_chat(&g.id).ok_or_else(|| anyhow!("unknown group"))?,
        version: g.version,
        name: g.name.clone(),
        members: g.members.iter().map(|m| UserId::parse(&m.id)).collect::<Result<_>>()?,
    })
}

fn group_of(s: &State, active: bool, muted: bool, created_at: u64) -> Group {
    Group {
        id: group::chat_id(&s.gid),
        name: s.name.clone(),
        version: s.version,
        members: s
            .members
            .iter()
            .map(|m| GroupMember {
                id: m.to_string(),
                name: String::new(),
            })
            .collect(),
        active,
        invited: false,
        muted,
        created_at,
        avatar: String::new(), // kept apart in the store: see `set_group_avatar`
    }
}

impl Node {
    pub fn groups(&self) -> Result<Vec<Group>> {
        self.inner.store.lock().unwrap().groups()
    }

    pub fn group(&self, chat: &str) -> Result<Group> {
        self.inner
            .store
            .lock()
            .unwrap()
            .group(chat)?
            .ok_or_else(|| anyhow!("unknown group"))
    }

    /// The group, if we are its admin and still in it.
    fn admin_group(&self, chat: &str) -> Result<(Group, State)> {
        let g = self.group(chat)?;
        let s = state_of(&g)?;
        if !g.active || s.admin() != Some(self.id()) {
            bail!("only the group's admin can do this");
        }
        Ok((g, s))
    }

    /// Contacts to put in a group (checked: known, not us, no repeats).
    fn contacts_for_group(&self, ids: &[String], into: &mut Vec<UserId>) -> Result<()> {
        let me = self.id();
        for id in ids {
            let u = UserId::parse(id)?;
            if u == me || into.contains(&u) {
                continue;
            }
            if self.inner.store.lock().unwrap().contact(&u.to_string())?.is_none() {
                bail!("unknown contact");
            }
            into.push(u);
        }
        if into.len() > MAX_MEMBERS {
            bail!("too many members (max {MAX_MEMBERS})");
        }
        Ok(())
    }

    /// Creates a group with us as admin and invites the given contacts.
    pub async fn create_group(&self, name: &str, members: &[String]) -> Result<Group> {
        let name = group::check_name(name)?;
        let mut list = vec![self.id()];
        self.contacts_for_group(members, &mut list)?;
        if list.len() < 2 {
            bail!("add at least one member");
        }
        let s = State {
            gid: new_id(),
            version: 1,
            name,
            members: list,
        };
        s.encode()?;
        let g = self.store_group(&group_of(&s, true, false, now_secs())).await?;
        self.send_state(&s, &[]);
        Ok(g)
    }

    pub async fn rename_group(&self, chat: &str, name: &str) -> Result<Group> {
        let (g, mut s) = self.admin_group(chat)?;
        s.name = group::check_name(name)?;
        s.version += 1;
        let g = self.store_group(&group_of(&s, true, g.muted, g.created_at)).await?;
        self.send_state(&s, &[]);
        Ok(g)
    }

    /// Sets the group's picture (`data:` URL; empty removes it). Admin only.
    /// The member list goes out with a new version: that tells the members to fetch the
    /// picture from us, peer to peer (it does not fit in an envelope).
    pub async fn set_group_avatar(&self, chat: &str, avatar: &str) -> Result<Group> {
        let (g, mut s) = self.admin_group(chat)?;
        let avatar = if avatar.trim().is_empty() {
            None
        } else {
            let b = profile::parse_data_url(avatar).ok_or_else(|| anyhow!("bad avatar data"))?;
            profile::check_avatar(&b)?;
            Some(b)
        };
        self.inner.store.lock().unwrap().set_group_avatar(chat, avatar.as_deref(), now_secs())?;
        s.version += 1;
        let g = self.store_group(&group_of(&s, true, g.muted, g.created_at)).await?;
        self.send_state(&s, &[]);
        Ok(g)
    }

    /// Asks the admin for the pictures of their groups we have not got (or that may have
    /// changed). Best effort: tried again when they are next seen online.
    pub(super) fn fetch_group_avatars(&self, admin: UserId) {
        if admin == self.id() {
            return;
        }
        let Ok(chats) = self.inner.store.lock().unwrap().stale_group_avatars(&admin.to_string()) else {
            return;
        };
        for chat in chats {
            let Some(gid) = group::parse_chat(&chat) else { continue };
            let node = self.clone();
            tokio::spawn(async move {
                let _ = node.direct(admin, Direct::GroupAvatarGet { group: gid.to_vec() }).await;
            });
        }
    }

    /// A member asks for the picture of a group we run.
    pub(super) fn on_group_avatar_get(&self, from: UserId, gid: &[u8]) -> Result<()> {
        let gid: [u8; GID] = gid.try_into().map_err(|_| anyhow!("bad group id"))?;
        let chat = group::chat_id(&gid);
        let Some(g) = self.inner.store.lock().unwrap().group(&chat)? else { return Ok(()) };
        let me = self.id().to_string();
        let asker = from.to_string();
        let admin = g.members.first().is_some_and(|m| m.id == me);
        if !g.active || !admin || !g.members.iter().any(|m| m.id == asker) {
            return Ok(());
        }
        let avatar = profile::parse_data_url(&g.avatar).unwrap_or_default();
        let node = self.clone();
        tokio::spawn(async move {
            node.direct(from, Direct::GroupAvatar { group: gid.to_vec(), avatar }).await;
        });
        Ok(())
    }

    /// The picture of a group, from its admin.
    pub(super) fn on_group_avatar(&self, from: UserId, gid: &[u8], avatar: Vec<u8>) -> Result<()> {
        let gid: [u8; GID] = gid.try_into().map_err(|_| anyhow!("bad group id"))?;
        let chat = group::chat_id(&gid);
        let store = self.inner.store.lock().unwrap();
        let Some(g) = store.group(&chat)? else { return Ok(()) };
        let from = from.to_string();
        if !g.active || g.invited || g.members.first().is_none_or(|m| m.id != from) {
            return Ok(());
        }
        let avatar = (!avatar.is_empty()).then_some(avatar);
        if let Some(a) = &avatar {
            profile::check_avatar(a)?;
        }
        store.set_group_avatar(&chat, avatar.as_deref(), now_secs())?;
        if let Some(g) = store.group(&chat)? {
            let _ = self.inner.events.send(NodeEvent::Group { group: g });
        }
        Ok(())
    }

    pub async fn add_group_members(&self, chat: &str, ids: &[String]) -> Result<Group> {
        let (g, mut s) = self.admin_group(chat)?;
        self.contacts_for_group(ids, &mut s.members)?;
        if s.members.len() == g.members.len() {
            return Ok(g);
        }
        s.version += 1;
        let g = self.store_group(&group_of(&s, true, g.muted, g.created_at)).await?;
        self.send_state(&s, &[]);
        Ok(g)
    }

    pub async fn remove_group_member(&self, chat: &str, id: &str) -> Result<Group> {
        let (g, mut s) = self.admin_group(chat)?;
        let who = UserId::parse(id)?;
        if who == self.id() {
            bail!("leave the group instead");
        }
        let before = s.members.len();
        s.members.retain(|m| *m != who);
        if s.members.len() == before {
            return Ok(g);
        }
        s.version += 1;
        self.inner.store.lock().unwrap().outbox_forget(chat, id, None)?;
        let g = self.store_group(&group_of(&s, true, g.muted, g.created_at)).await?;
        // They learn they are out from the new list.
        self.send_state(&s, &[who]);
        Ok(g)
    }

    /// Accepts an invitation from someone who is not a contact: from now on the group
    /// works like any other (messages of the last 24 h are picked up too).
    pub async fn accept_group(&self, chat: &str) -> Result<Group> {
        let g = self.group(chat)?;
        if !g.invited {
            return Ok(g);
        }
        eprintln!("[roachat] group invitation {} accepted by the user", short_gid(chat));
        self.inner.store.lock().unwrap().accept_group(chat)?;
        let g = self.store_group(&Group { invited: false, ..g }).await?;
        if let Some(admin) = g.members.first().and_then(|m| UserId::parse(&m.id).ok()) {
            self.fetch_group_avatars(admin);
        }
        Ok(g)
    }

    pub fn set_group_muted(&self, chat: &str, muted: bool) -> Result<Group> {
        self.group(chat)?;
        self.inner.store.lock().unwrap().set_group_muted(chat, muted)?;
        self.group(chat)
    }

    /// Leaves the group (an admin hands it to the next member), or declines an invitation,
    /// and deletes it here,
    /// with its history and files. Async: the envelopes go out on the node's runtime.
    pub async fn leave_group(&self, chat: &str) -> Result<()> {
        let g = self.group(chat)?;
        let me = self.id();
        if g.active {
            let s = state_of(&g)?;
            let mut rest: Vec<UserId> = s.members.iter().copied().filter(|m| *m != me).collect();
            if g.invited {
                eprintln!("[roachat] group invitation {} declined by the user", short_gid(chat));
                // A declined invitation: only the admin has a channel with us; they tell the rest.
                rest.retain(|m| Some(*m) == s.admin());
            }
            if !rest.is_empty() {
                if s.admin() == Some(me) {
                    let next = State {
                        version: s.version + 1,
                        members: rest,
                        ..s
                    };
                    self.send_state(&next, &[]);
                } else {
                    let body = group::encode_leave(&s.gid, s.version);
                    self.fanout(chat, new_id(), Kind::GroupLeave, body, now_secs(), &rest);
                }
            }
        }
        // The member list and "I left" stay in the outbox until the others have them.
        self.inner.store.lock().unwrap().delete_group(chat)?;
        let _ = std::fs::remove_dir_all(self.files_dir(chat));
        Ok(())
    }

    /// Stores a group, starts watching members we had no channel with, and tells the UI.
    async fn store_group(&self, g: &Group) -> Result<Group> {
        let g = {
            let store = self.inner.store.lock().unwrap();
            store.save_group(g)?;
            store.group(&g.id)?.ok_or_else(|| anyhow!("group vanished"))?
        };
        // Not before an invitation is accepted: its members could be anyone.
        if g.active && !g.invited {
            let ids: Vec<UserId> = g.members.iter().filter_map(|m| UserId::parse(&m.id).ok()).collect();
            if self.add_group_peers(&ids) {
                // They may have written already: look back 24 h.
                self.refresh_watch(Some(0)).await;
            }
        }
        let _ = self.inner.events.send(NodeEvent::Group { group: g.clone() });
        Ok(g)
    }

    /// Opens pairwise channels to group members we don't have one with. True if any.
    /// Members who are not contacts get their profile asked for (for their name).
    pub(super) fn add_group_peers(&self, ids: &[UserId]) -> bool {
        let me = self.id();
        let mut added = false;
        for &u in ids {
            if u == me || self.inner.blocked.lock().unwrap().contains(&u) {
                continue;
            }
            // A group member is watched for good, not as a stranger who may be dropped.
            self.inner.pending.lock().unwrap().remove(&u);
            // (Someone who introduced themself first already has a channel.)
            self.ask_member_name(u);
            if self.inner.peers.lock().unwrap().contains_key(&u) {
                continue;
            }
            let Ok(keys) = pair_keys(&self.inner.identity, &u) else { continue };
            self.inner.peers.lock().unwrap().insert(u, Arc::new(keys));
            added = true;
        }
        added
    }

    /// A member who is not a contact and whose name we don't know: ask for their profile.
    pub(super) fn ask_member_name(&self, u: UserId) {
        let id = u.to_string();
        let unknown = {
            let store = self.inner.store.lock().unwrap();
            matches!(store.contact(&id), Ok(None))
                && matches!(store.member_name(&id), Ok(None))
                && store.shares_group(&id).unwrap_or(false)
        };
        if unknown {
            self.fetch_profile_later(u);
        }
    }

    /// Sends the member list to every member, and to `also` (members just removed).
    fn send_state(&self, s: &State, also: &[UserId]) {
        let Ok(body) = s.encode() else { return };
        let me = self.id();
        let chat = group::chat_id(&s.gid);
        let to: Vec<UserId> = s.members.iter().chain(also).copied().filter(|m| *m != me).collect();
        {
            // An older list still on its way is no longer worth sending.
            let store = self.inner.store.lock().unwrap();
            for m in &to {
                let _ = store.outbox_forget(&chat, &m.to_string(), Some(Kind::GroupState as u8));
            }
        }
        self.fanout(&chat, new_id(), Kind::GroupState, body, now_secs(), &to);
    }

    /// Queues one envelope for each of `to` and sends it.
    fn fanout(&self, chat: &str, msg_id: [u8; 16], kind: Kind, body: Vec<u8>, ts: u64, to: &[UserId]) {
        let msg_hex = hex::encode(msg_id);
        let now = now_secs();
        for &m in to {
            let row = OutRow {
                grp: chat.to_string(),
                msg_id: msg_hex.clone(),
                member: m.to_string(),
                kind: kind as u8,
                body: body.clone(),
                ts,
                attempts: 0,
            };
            if self.inner.store.lock().unwrap().outbox_add(&row, MsgStatus::Pending, now + RETRY_DELAYS[0]).is_err() {
                continue;
            }
            let node = self.clone();
            tokio::spawn(async move { node.transmit_group(m, row, 0).await });
        }
    }

    /// Sends one queued group envelope to one member.
    async fn transmit_group(&self, peer: UserId, row: OutRow, attempt: u32) {
        let Ok(kind) = Kind::from_u8(row.kind) else { return };
        let Ok(msg_id) = <[u8; 16]>::try_from(hex::decode(&row.msg_id).unwrap_or_default().as_slice()) else {
            return;
        };
        // Until a member has answered they may not watch our channel yet: introduce ourselves.
        let confirmed = attempt == 0 && {
            let store = self.inner.store.lock().unwrap();
            store.member_confirmed(&row.member).unwrap_or(false)
                || store.peer_confirmed(&row.member, self.inner.id_since).unwrap_or(false)
        };
        let p = Payload {
            kind,
            msg_id,
            ts: row.ts,
            body: row.body,
        };
        let intro = async {
            if !confirmed {
                self.transmit_intro(peer).await;
            }
        };
        let ((), sent) = tokio::join!(intro, self.transmit(peer, &p));
        if sent
            && kind.is_group_text()
            && self.inner.store.lock().unwrap().outbox_mark_sent(&row.msg_id, &row.member).unwrap_or(false)
        {
            self.update_group_status(&row.grp, &row.msg_id, false);
        }
    }

    /// Sums up the members' copies into the message's own status.
    fn update_group_status(&self, chat: &str, msg_id: &str, file: bool) {
        let store = self.inner.store.lock().unwrap();
        let Ok(all) = store.outbox_statuses(msg_id) else { return };
        if all.is_empty() {
            return;
        }
        let has = |s: MsgStatus| all.contains(&s);
        let status = if all.iter().all(|s| *s == MsgStatus::Delivered) {
            MsgStatus::Delivered
        } else if file {
            if has(MsgStatus::Failed) && !has(MsgStatus::Pending) {
                MsgStatus::Failed
            } else {
                MsgStatus::Pending
            }
        } else if has(MsgStatus::Sent) || has(MsgStatus::Delivered) {
            MsgStatus::Sent
        } else {
            MsgStatus::Pending
        };
        if store.set_status(chat, msg_id, status).unwrap_or(false) {
            let _ = self.inner.events.send(NodeEvent::Status {
                contact: chat.to_string(),
                msg_id: msg_id.to_string(),
                status,
            });
        }
    }

    /// The other members, or an error if we are not in the group.
    fn recipients(&self, g: &Group) -> Result<Vec<UserId>> {
        if !g.active {
            bail!("you are not in this group");
        }
        if g.invited {
            bail!("accept the invitation first");
        }
        let me = self.id();
        Ok(g.members
            .iter()
            .filter_map(|m| UserId::parse(&m.id).ok())
            .filter(|m| *m != me)
            .collect())
    }

    pub(super) async fn send_group(&self, chat: &str, text: &str, reply_to: Option<&str>) -> Result<Message> {
        let g = self.group(chat)?;
        let to = self.recipients(&g)?;
        let gid = group::parse_chat(chat).expect("a group chat");
        let reply = self.reply_target(chat, reply_to)?;
        let text = text.trim_end();
        if text.is_empty() {
            bail!("empty message");
        }
        let max = MAX_TEXT - if reply.is_some() { REPLY_ID } else { 0 };
        if text.len() > max {
            bail!("message too long: {} bytes, max {max}", text.len());
        }
        let msg_id = new_id();
        let msg_hex = hex::encode(msg_id);
        let ts = now_secs();
        let status = if to.is_empty() { MsgStatus::Delivered } else { MsgStatus::Pending };
        {
            let store = self.inner.store.lock().unwrap();
            store.insert_outgoing(chat, &msg_hex, text, ts, 0, None)?;
            store.set_status(chat, &msg_hex, status)?;
            if let Some(r) = &reply {
                store.set_reply_to(chat, &msg_hex, true, &hex::encode(r))?;
            }
        }
        let message = Message {
            contact: chat.to_string(),
            msg_id: msg_hex,
            outgoing: true,
            body: text.to_string(),
            ts,
            local_ts: ts,
            status,
            file: None,
            sender: None,
            reply_to: reply.map(hex::encode),
        };
        let _ = self.inner.events.send(NodeEvent::Message {
            message: message.clone(),
        });
        match reply {
            Some(r) => {
                let body = [&gid[..], &envelope::encode_reply(&r, text.as_bytes())].concat();
                self.fanout(chat, msg_id, Kind::GroupReply, body, ts, &to);
            }
            None => self.fanout(chat, msg_id, Kind::GroupText, group::encode_text(&gid, text), ts, &to),
        }
        Ok(message)
    }

    pub(super) async fn send_group_file(&self, chat: &str, name: &str, data: Vec<u8>) -> Result<Message> {
        let g = self.group(chat)?;
        let to = self.recipients(&g)?;
        let gid = group::parse_chat(chat).expect("a group chat");
        let name = profile::clean_file_name(name);
        if data.len() as u64 > MAX_FILE {
            bail!("file is too big (max {} MB)", MAX_FILE / 1024 / 1024);
        }
        if profile::is_executable(&name, &data[..data.len().min(16)]) {
            bail!("programs and scripts cannot be sent");
        }
        let msg_id = new_id();
        let msg_hex = hex::encode(msg_id);
        let ts = now_secs();
        std::fs::create_dir_all(self.files_dir(chat))?;
        std::fs::write(self.file_path(chat, &msg_hex, true), &data)?;
        let file = FileInfo {
            name: name.clone(),
            size: data.len() as u64,
        };
        let status = if to.is_empty() { MsgStatus::Delivered } else { MsgStatus::Pending };
        {
            let store = self.inner.store.lock().unwrap();
            store.insert_outgoing(chat, &msg_hex, "", ts, 0, Some(&file))?;
            store.set_status(chat, &msg_hex, status)?;
            for m in &to {
                let row = OutRow {
                    grp: chat.to_string(),
                    msg_id: msg_hex.clone(),
                    member: m.to_string(),
                    kind: OUT_FILE,
                    body: Vec::new(),
                    ts,
                    attempts: 0,
                };
                store.outbox_add(&row, MsgStatus::Pending, 0)?;
            }
        }
        let message = Message {
            contact: chat.to_string(),
            msg_id: msg_hex,
            outgoing: true,
            body: String::new(),
            ts,
            local_ts: ts,
            status,
            file: Some(file),
            sender: None,
            reply_to: None,
        };
        let _ = self.inner.events.send(NodeEvent::Message {
            message: message.clone(),
        });
        let data = Arc::new(data);
        for m in to {
            let node = self.clone();
            let (name, data) = (name.clone(), data.clone());
            tokio::spawn(async move { node.transfer_file(m, msg_id, ts, name, data, 0, Some(gid)).await });
        }
        Ok(message)
    }

    /// Hands a group file again to the members who did not get it.
    pub(super) fn resend_group_file(&self, chat: &str, msg_id: &str) -> Result<()> {
        let rows = self.inner.store.lock().unwrap().outbox_failed(msg_id)?;
        for r in rows.into_iter().filter(|r| r.grp == chat) {
            self.start_group_file(&r, 0)?;
        }
        Ok(())
    }

    fn start_group_file(&self, r: &OutRow, attempts: u32) -> Result<()> {
        let gid = group::parse_chat(&r.grp).ok_or_else(|| anyhow!("unknown group"))?;
        let peer = UserId::parse(&r.member)?;
        let id: [u8; 16] = hex::decode(&r.msg_id)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| anyhow!("bad message id"))?;
        if self.inner.sending.lock().unwrap().contains(&(peer, id)) {
            return Ok(());
        }
        let m = self
            .inner
            .store
            .lock()
            .unwrap()
            .message(&r.grp, &r.msg_id, true)?
            .ok_or_else(|| anyhow!("no such message"))?;
        let Some(file) = m.file else { bail!("not a file") };
        let data = std::fs::read(self.file_path(&r.grp, &r.msg_id, true))
            .map_err(|_| anyhow!("the file is no longer on this device"))?;
        self.inner.store.lock().unwrap().outbox_set(&r.msg_id, &r.member, MsgStatus::Pending)?;
        self.update_group_status(&r.grp, &r.msg_id, true);
        let node = self.clone();
        tokio::spawn(async move {
            node.transfer_file(peer, id, m.ts, file.name, Arc::new(data), attempts, Some(gid)).await
        });
        Ok(())
    }

    /// A group file reached a member, or not (then it is tried again later).
    pub(super) fn group_file_done(&self, gid: &[u8; GID], peer: UserId, msg_id: &str, ok: bool, attempts: u32) {
        let chat = group::chat_id(gid);
        let member = peer.to_string();
        {
            let store = self.inner.store.lock().unwrap();
            if ok {
                let _ = store.outbox_set(msg_id, &member, MsgStatus::Delivered);
                let _ = store.outbox_schedule(msg_id, &member, attempts, 0);
            } else {
                let delay = FILE_RETRY_DELAYS[(attempts as usize).min(FILE_RETRY_DELAYS.len() - 1)];
                let _ = store.outbox_set(msg_id, &member, MsgStatus::Failed);
                let _ = store.outbox_schedule(msg_id, &member, attempts + 1, now_secs() + delay);
            }
        }
        self.update_group_status(&chat, msg_id, true);
    }

    /// Resends unacknowledged group envelopes and failed group files whose time has come.
    pub(super) fn process_group_retries(&self, now: u64) {
        let (due, files) = {
            let store = self.inner.store.lock().unwrap();
            (
                store.outbox_due(now, CONTROL_MAX_AGE).unwrap_or_default(),
                store.outbox_due_files(now, FILE_RETRY_MAX_AGE).unwrap_or_default(),
            )
        };
        for r in due {
            if Kind::from_u8(r.kind).is_ok_and(Kind::is_group_text) && r.ts + RETRY_MAX_AGE < now {
                continue;
            }
            let attempts = r.attempts + 1;
            let delay = RETRY_DELAYS[(attempts as usize).min(RETRY_DELAYS.len() - 1)];
            let _ = self.inner.store.lock().unwrap().outbox_schedule(&r.msg_id, &r.member, attempts, now + delay);
            let Ok(peer) = UserId::parse(&r.member) else { continue };
            let node = self.clone();
            tokio::spawn(async move { node.transmit_group(peer, r, attempts).await });
        }
        for r in files {
            if self.start_group_file(&r, r.attempts).is_err() {
                // The file or the group is gone: stop trying.
                let _ = self.inner.store.lock().unwrap().outbox_schedule(&r.msg_id, &r.member, r.attempts, 0);
            }
        }
    }

    /// The member is online: send them what is still on its way, without waiting.
    pub(super) fn wake_group_outbox(&self, peer: UserId, now: u64) {
        let woke = self
            .inner
            .store
            .lock()
            .unwrap()
            .outbox_wake(&peer.to_string(), now, CONTROL_MAX_AGE)
            .unwrap_or(0);
        if woke > 0 {
            self.process_group_retries(now);
        }
    }

    /// The member acknowledged a group envelope.
    pub(super) fn on_group_ack(&self, peer: UserId, msg_id: &str) {
        let acked = self.inner.store.lock().unwrap().outbox_ack(msg_id, &peer.to_string());
        if let Ok(Some((chat, kind))) = acked {
            if Kind::from_u8(kind).is_ok_and(Kind::is_group_text) {
                self.update_group_status(&chat, msg_id, false);
            }
        }
    }

    /// A group envelope from `peer`. Returns whether to acknowledge it: not when it may
    /// make sense later (a message from a group whose member list has not arrived yet).
    pub(super) async fn on_group_payload(&self, peer: UserId, p: &Payload) -> Result<bool> {
        let Some((gid, rest)) = group::split(&p.body) else {
            return Ok(true);
        };
        let chat = group::chat_id(&gid);
        let from = peer.to_string();
        let (existing, left) = {
            let store = self.inner.store.lock().unwrap();
            (store.group(&chat)?, store.left_version(&chat)?)
        };
        let is_member = |g: &Group| g.members.iter().any(|m| m.id == from);
        match p.kind {
            Kind::GroupText | Kind::GroupReply => {
                // Unknown group: its member list may still be on the way (ask again later);
                // one we left: nothing more to do with it.
                let Some(g) = existing else { return Ok(left.is_some()) };
                if g.invited {
                    return Ok(false); // after acceptance they arrive with the 24 h look-back
                }
                if !g.active {
                    return Ok(true); // we are out: they will learn it from the admin
                }
                if !is_member(&g) {
                    return Ok(false); // maybe newer than our member list
                }
                let (reply, text) = if p.kind == Kind::GroupReply {
                    match envelope::split_reply(rest) {
                        Some((r, t)) => (Some(hex::encode(r)), t),
                        None => return Ok(true),
                    }
                } else {
                    (None, rest)
                };
                let body = String::from_utf8_lossy(text).into_owned();
                let msg_hex = hex::encode(p.msg_id);
                let now = now_secs();
                let inserted = {
                    let store = self.inner.store.lock().unwrap();
                    let inserted = store.insert_incoming(&chat, &msg_hex, &body, p.ts, now, None, Some(&from))?;
                    if let (true, Some(r)) = (inserted, &reply) {
                        store.set_reply_to(&chat, &msg_hex, false, r)?;
                    }
                    inserted
                };
                if inserted {
                    let _ = self.inner.events.send(NodeEvent::Message {
                        message: Message {
                            contact: chat,
                            msg_id: msg_hex,
                            outgoing: false,
                            body,
                            ts: p.ts,
                            local_ts: now,
                            status: MsgStatus::Received,
                            file: None,
                            sender: Some(from),
                            reply_to: reply,
                        },
                    });
                }
                Ok(true)
            }
            Kind::GroupState => {
                let s = State::decode(&p.body)?;
                let me = self.id();
                let (muted, created_at) = match &existing {
                    None => {
                        // An invitation: only from the admin, and only if it includes us.
                        if s.admin() != Some(peer) || !s.members.contains(&me) {
                            return Ok(true);
                        }
                        // Left before: only a newer list (a new invitation) brings it back.
                        if left.is_some_and(|v| s.version <= v) {
                            return Ok(true);
                        }
                        (false, now_secs())
                    }
                    Some(g) => {
                        // From the admin we know; or, if we were removed, from whoever runs it now.
                        let admin_ok = g.members.first().map(|m| m.id.as_str()) == Some(from.as_str())
                            || (!g.active && s.admin() == Some(peer));
                        if !admin_ok || s.version <= g.version {
                            return Ok(true);
                        }
                        // Stop sending to whoever is out now.
                        let store = self.inner.store.lock().unwrap();
                        for m in &g.members {
                            if UserId::parse(&m.id).is_ok_and(|u| !s.members.contains(&u)) {
                                store.outbox_forget(&chat, &m.id, None)?;
                            }
                        }
                        (g.muted, g.created_at)
                    }
                };
                let active = s.members.contains(&me);
                let mut g = group_of(&s, active, muted, created_at);
                if existing.is_none() {
                    // From a stranger: wait until the user accepts. Their name helps decide.
                    let from_contact = self.inner.store.lock().unwrap().contact(&from)?.is_some();
                    g.invited = !from_contact;
                    if g.invited {
                        self.fetch_profile_later(peer);
                    }
                }
                let new = existing.is_none();
                let stored = self.store_group(&g).await?;
                // A new version may come with a new picture: ask the admin for it.
                if stored.active && !stored.invited {
                    if let Some(admin) = s.admin() {
                        self.inner.store.lock().unwrap().mark_group_avatar_stale(&chat)?;
                        self.fetch_group_avatars(admin);
                    }
                }
                if new {
                    // Whether an invitation waits for the user or is joined at once (inviter
                    // is a contact) matters for safety: keep a trace of every decision.
                    eprintln!(
                        "[roachat] group invitation {} v{} from {}: inviter is {}a contact -> {} (stored invited={})",
                        short_gid(&chat),
                        s.version,
                        peer.short(),
                        if g.invited { "not " } else { "" },
                        if g.invited { "asks the user" } else { "joined" },
                        stored.invited,
                    );
                }
                Ok(true)
            }
            Kind::GroupLeave => {
                let Some(g) = existing else { return Ok(true) };
                if !g.active || !is_member(&g) {
                    return Ok(true);
                }
                // Sent before they were invited again: it is about the old membership.
                let since = self.inner.store.lock().unwrap().member_since(&chat, &from)?.unwrap_or(0);
                if group::leave_version(rest).is_none_or(|v| v < since) {
                    return Ok(true);
                }
                let mut s = state_of(&g)?;
                let was_admin = s.admin() == Some(peer);
                s.members.retain(|m| *m != peer);
                self.inner.store.lock().unwrap().outbox_forget(&chat, &from, None)?;
                // The admin makes it official; the others just stop writing to them
                // (an admin who left hands over to the next member, the same everywhere).
                let me_admin = s.admin() == Some(self.id());
                if me_admin && !was_admin {
                    s.version += 1;
                }
                self.store_group(&group_of(&s, true, g.muted, g.created_at)).await?;
                if me_admin && !was_admin {
                    self.send_state(&s, &[]);
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    /// Whether `from` may send us a file for this group (we and they are in it).
    pub(super) fn group_file_allowed(&self, gid: &[u8; GID], from: UserId) -> bool {
        let chat = group::chat_id(gid);
        let from = from.to_string();
        matches!(
            self.inner.store.lock().unwrap().group(&chat),
            Ok(Some(g)) if g.active && !g.invited && g.members.iter().any(|m| m.id == from)
        )
    }

    /// A profile from a group member who is not a contact: keep their name.
    pub(super) fn member_profile(&self, from: UserId, name: &str) -> Result<()> {
        let id = from.to_string();
        let groups = {
            let store = self.inner.store.lock().unwrap();
            store.set_member_name(&id, name)?;
            store.groups()?
        };
        for g in groups.into_iter().filter(|g| g.members.iter().any(|m| m.id == id)) {
            let _ = self.inner.events.send(NodeEvent::Group { group: g });
        }
        Ok(())
    }
}
