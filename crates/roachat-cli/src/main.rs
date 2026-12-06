use anyhow::{bail, Result};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader};
use roachat_core::transport::server;
use roachat_core::{MsgStatus, Node, NodeEvent, NodeOptions};

const USAGE: &str = "\
Roachat CLI (stage 0 prototype)

USAGE:
  roachat [--data DIR] <command>

COMMANDS:
  id                 show your ID
  add <ID> <name>    add a contact
  contacts           list contacts
  send <name|ID> <text>  send one message and wait for delivery
  chat <name|ID>     interactive chat (type a line to send, /status, /quit)
  send-file <name|ID> <path>  send a file peer to peer and wait for it to arrive
  profile [<name> [<about>]]  show or set your profile
  get-profile <name|ID>       ask a contact for their profile (peer to peer)
  listen             print all incoming events

GROUPS (send / send-file also take a group's name or grp-… id):
  groups                          list groups and their members
  group-create <name> <member>... create a group with these contacts
  group-add <group> <member>...   add contacts (admin only)
  group-remove <group> <member>   remove a member (admin only)
  group-leave <group>             leave and delete the group (or decline an invitation)
  group-accept <group>            accept an invitation from someone not in your contacts
  status             show transport status (after a short warm-up)

ANCHOR SERVERS (for a LAN or a national segment when public services are cut off):
  servers                 list anchor servers (own and from contacts)
  server-add <line|link>  add: p2p:<ID>@host:port | nostr:wss://host | mqtt:host:port | roachat://servers?…
  server-rm <line>        remove one of your own servers
  server-link             print a roachat:// link to all your enabled servers
  serve [--port N] [--addr HOST]...
                          run as an anchor node: P2P relay (room for files), DHT and mailboxes
                          for clients, and keeps files for offline recipients (encrypted, 7 days);
                          prints the line and link to give them.
                          Settings and quotas: server.conf in the data dir (written on first start)
  serve-access open|closed  who may use this anchor node: anyone (within quotas) or only allow.txt
  serve-allow <ID> [note]   allow an ID on a closed node (takes effect within seconds)
  serve-deny <ID>           remove an ID (its connections are cut within seconds)
  serve-list                show access mode, quotas and the allow list

BACKUP:
  words                    show your 24 recovery words
  export <file> [--history]  save a password-encrypted backup
  import <file>            REPLACE this profile with a backup file
  restore-words <24 words> REPLACE this profile with the ID from recovery words
  (password: env ROACHAT_PASSWORD, otherwise asked on stdin)

Default data dir: %APPDATA%\\Roachat-cli";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut data = std::env::var("APPDATA")
        .map(|a| PathBuf::from(a).join("Roachat-cli"))
        .unwrap_or_else(|_| PathBuf::from(".roachat"));
    if args.first().map(String::as_str) == Some("--data") {
        if args.len() < 2 {
            bail!("--data needs a directory");
        }
        data = PathBuf::from(&args[1]);
        args.drain(..2);
    }
    let Some(cmd) = args.first().cloned() else {
        println!("{USAGE}");
        return Ok(());
    };

    if cmd == "serve" {
        return serve(&data, &args[1..]).await;
    }
    if cmd.starts_with("serve-") {
        return serve_admin(&data, &cmd, &args[1..]);
    }
    let node = Node::start(&data).await?;
    match cmd.as_str() {
        "servers" => {
            for a in node.anchors()? {
                let from = if a.source.is_empty() { "own".to_string() } else { format!("from {}", name_of(&node, &a.source)) };
                let st = if a.active { "active" } else if a.enabled { "unused (limit)" } else { "off" };
                println!("{:<6} {:<10} {:<14} {}{}", a.kind, st, from, a.line, if a.name.is_empty() { String::new() } else { format!("  \"{}\"", a.name) });
            }
            let s = node.anchor_settings();
            println!("share with contacts: {}, use contacts' servers: {}", s.share, s.accept);
        }
        "server-add" => {
            if args.len() < 2 {
                bail!("usage: server-add <line|link>");
            }
            let b = node.preview_anchors(&args[1..].join(" "))?;
            node.add_anchors(&args[1..].join(" ")).await?;
            for a in b.servers {
                println!("added {}", a.line());
            }
        }
        "server-rm" => {
            let Some(line) = args.get(1) else { bail!("usage: server-rm <line>") };
            node.remove_anchor(line, "").await?;
        }
        "server-link" => println!("{}", node.anchor_link(&[])?),
        "id" => println!("{}", node.id()),
        "add" => {
            if args.len() < 3 {
                bail!("usage: add <ID> <name>");
            }
            let c = node.add_contact(&args[1], &args[2..].join(" ")).await?;
            println!("added {} ({})", c.name, c.id);
        }
        "contacts" => {
            for c in node.contacts()? {
                println!("{:<20} {}", c.name, c.id);
            }
        }
        "status" => {
            tokio::time::sleep(std::time::Duration::from_secs(8)).await;
            print_status(&node);
        }
        "listen" => {
            println!("you are {}", node.id());
            let mut rx = node.subscribe();
            while let Ok(ev) = rx.recv().await {
                match ev {
                    NodeEvent::Message { message } if !message.outgoing => {
                        let mut from = name_of(&node, &message.contact);
                        if let Some(s) = &message.sender {
                            from = format!("{from} / {}", name_of(&node, s));
                        }
                        match &message.file {
                            Some(f) => println!("[{from}] file {} ({} bytes)", f.name, f.size),
                            None => println!("[{from}] {}", message.body),
                        }
                    }
                    NodeEvent::Group { group } => println!(
                        "  # group {} \"{}\" v{} {} members{}",
                        group.id,
                        group.name,
                        group.version,
                        group.members.len(),
                        if !group.active { " (you are out)" } else if group.invited { " (invitation: group-accept to join)" } else { "" }
                    ),
                    NodeEvent::ContactUpdated { contact } => println!(
                        "  * profile of {}: {:?} {:?}{}",
                        contact.id,
                        contact.profile_name,
                        contact.info,
                        if contact.avatar.is_empty() { "" } else { " +avatar" }
                    ),
                    NodeEvent::Contact { contact } => {
                        println!("  + new contact {} (wrote first)", contact.id)
                    }
                    NodeEvent::Transport { status } => println!(
                        "  ~ {} {} {}",
                        status.name,
                        if status.up { "up" } else { "down" },
                        status.detail
                    ),
                    _ => {}
                }
            }
        }
        "words" => println!("{}", node.recovery_words()),
        "export" => {
            let Some(file) = args.get(1) else { bail!("usage: export <file> [--history]") };
            let history = args.iter().any(|a| a == "--history");
            let bytes = node.export_backup(&password()?, history)?;
            std::fs::write(file, bytes)?;
            println!("backup saved to {file}");
        }
        "import" => {
            let Some(file) = args.get(1) else { bail!("usage: import <file>") };
            let bytes = std::fs::read(file)?;
            let id = node.restore_from_backup(&bytes, &password()?)?;
            println!("profile restored: {id}");
        }
        "restore-words" => {
            let id = node.restore_from_words(&args[1..].join(" "))?;
            println!("profile restored: {id}");
        }
        "send" => {
            if args.len() < 3 {
                bail!("usage: send <name|ID> <text>");
            }
            let chat = find_chat(&node, &args[1])?;
            let mut events = node.subscribe();
            let m = node.send(&chat, &args[2..].join(" "), None).await?;
            let started = std::time::Instant::now();
            let deadline = tokio::time::sleep(std::time::Duration::from_secs(90));
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = &mut deadline => { println!("not confirmed yet (will be retried on next start)"); break }
                    ev = events.recv() => if let Ok(NodeEvent::Status { msg_id, status, .. }) = ev {
                        if msg_id == m.msg_id {
                            println!("{:?} after {:.1}s", status, started.elapsed().as_secs_f32());
                            if status == MsgStatus::Delivered { break }
                        }
                    }
                }
            }
        }
        "send-file" => {
            if args.len() < 3 {
                bail!("usage: send-file <name|ID> <path>");
            }
            let chat = find_chat(&node, &args[1])?;
            let path = PathBuf::from(&args[2]);
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let data = std::fs::read(&path)?;
            let mut events = node.subscribe();
            let started = std::time::Instant::now();
            let m = node.send_file(&chat, &name, data).await?;
            loop {
                if let Ok(NodeEvent::Status { msg_id, status, .. }) = events.recv().await {
                    if msg_id == m.msg_id && matches!(status, MsgStatus::Delivered | MsgStatus::Failed) {
                        println!("{:?} after {:.1}s", status, started.elapsed().as_secs_f32());
                        break;
                    }
                }
            }
        }
        "profile" => {
            if args.len() >= 2 {
                let me = node.my_profile()?;
                let info = if args.len() >= 3 { args[2..].join(" ") } else { me.info };
                node.set_profile(&args[1], &info, &me.avatar)?;
            }
            let p = node.my_profile()?;
            println!("name:  {}\nabout: {}\navatar: {}", p.name, p.info, if p.avatar.is_empty() { "no" } else { "yes" });
        }
        "get-profile" => {
            let Some(who) = args.get(1) else { bail!("usage: get-profile <name|ID>") };
            let contact = node.find_contact(who)?;
            let mut events = node.subscribe();
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            if !node.request_profile(&contact.id).await? {
                bail!("not reachable peer to peer right now");
            }
            let wait = tokio::time::sleep(std::time::Duration::from_secs(30));
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    _ = &mut wait => bail!("no answer"),
                    ev = events.recv() => if let Ok(NodeEvent::ContactUpdated { contact: c }) = ev {
                        if c.id == contact.id {
                            println!("name:  {}\nabout: {}\navatar: {}", c.profile_name, c.info, if c.avatar.is_empty() { "no" } else { "yes" });
                            break;
                        }
                    }
                }
            }
        }
        "groups" => {
            for g in node.groups()? {
                println!("{} \"{}\" v{}{}", g.id, g.name, g.version, if g.active { "" } else { " (you are out)" });
                for (i, m) in g.members.iter().enumerate() {
                    let name = if m.name.is_empty() { name_of(&node, &m.id) } else { m.name.clone() };
                    println!("  {}{name} {}", if i == 0 { "* " } else { "  " }, m.id);
                }
            }
        }
        "group-create" => {
            if args.len() < 3 {
                bail!("usage: group-create <name> <member>...");
            }
            let ids = contact_ids(&node, &args[2..])?;
            let g = node.create_group(&args[1], &ids).await?;
            println!("{}", g.id);
            // Give the member list a moment to leave.
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
        "group-add" => {
            if args.len() < 3 {
                bail!("usage: group-add <group> <member>...");
            }
            let g = find_group(&node, &args[1])?;
            let ids = contact_ids(&node, &args[2..])?;
            node.add_group_members(&g, &ids).await?;
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
        "group-remove" => {
            if args.len() < 3 {
                bail!("usage: group-remove <group> <member>");
            }
            let g = find_group(&node, &args[1])?;
            let id = node.find_contact(&args[2]).map(|c| c.id).unwrap_or_else(|_| args[2].clone());
            node.remove_group_member(&g, &id).await?;
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
        "group-accept" => {
            let Some(g) = args.get(1) else { bail!("usage: group-accept <group>") };
            node.accept_group(&find_group(&node, g)?).await?;
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
        "group-leave" => {
            let Some(g) = args.get(1) else { bail!("usage: group-leave <group>") };
            node.leave_group(&find_group(&node, g)?).await?;
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
        "chat" => {
            if args.len() < 2 {
                bail!("usage: chat <name|ID>");
            }
            chat(&node, &args[1..].join(" ")).await?;
        }
        _ => println!("{USAGE}"),
    }
    Ok(())
}

/// An anchor node: P2P only (no public Nostr/MQTT), relays with room for many clients
/// and for files, a Kademlia server and mailboxes. Runs until stopped.
async fn serve(data: &std::path::Path, args: &[String]) -> Result<()> {
    let mut port = None;
    let mut addrs: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => port = Some(it.next().ok_or_else(|| anyhow::anyhow!("--port needs a number"))?.parse()?),
            "--addr" => addrs.push(it.next().ok_or_else(|| anyhow::anyhow!("--addr needs a host"))?.clone()),
            other => bail!("unknown option {other}"),
        }
    }
    let node = Node::start_with(data, NodeOptions { server: true, p2p_port: port }).await?;
    let port = node.p2p_port().unwrap_or_default();
    let cfg = server::load(data)?;
    println!("anchor node {}", node.id());
    if cfg.closed {
        let n = server::read_allow(data).map(|l| l.len()).unwrap_or(0);
        println!("access: closed — {n} IDs in {} (serve-allow / serve-deny)", cfg.allow_path().display());
        if n == 0 {
            println!("  nobody can connect yet: add clients with `serve-allow <ID>`");
        }
    } else {
        println!("access: open — anyone, within the quotas in {}", data.join(server::CONF).display());
    }
    println!("listening on QUIC/UDP and TCP port {port} (open both in the firewall)");
    if addrs.is_empty() {
        println!("give clients this line, with the address they reach this machine at:");
        println!("  p2p:{}@<host>:{port}", node.id());
        println!("(or start with --addr <host> to print a ready link)");
    } else {
        let mut servers = Vec::new();
        for h in &addrs {
            let host = if h.contains(':') && !h.starts_with('[') { format!("[{h}]") } else { h.clone() };
            let line = format!("p2p:{}@{host}:{port}", node.id());
            println!("  {line}");
            servers.push(roachat_core::anchors::Anchor::parse(&line)?);
        }
        println!("link: {}", roachat_core::anchors::link(&servers, ""));
    }
    let mut events = node.subscribe();
    let mut last = String::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            ev = events.recv() => if let Ok(NodeEvent::Transport { status }) = ev {
                if status.kind == "p2p" && status.detail != last {
                    println!("  ~ {}", status.detail);
                    last = status.detail;
                }
            }
        }
    }
    Ok(())
}

/// Anchor node administration: works on the data dir, with or without the node running
/// (a running node picks up allow list changes within seconds).
fn serve_admin(data: &std::path::Path, cmd: &str, args: &[String]) -> Result<()> {
    std::fs::create_dir_all(data)?;
    match cmd {
        "serve-access" => {
            let closed = match args.first().map(String::as_str) {
                Some("open") => false,
                Some("closed") => true,
                _ => bail!("usage: serve-access open|closed"),
            };
            server::set_access(data, closed)?;
            println!("access = {} (restart the node to apply)", if closed { "closed" } else { "open" });
        }
        "serve-allow" => {
            let Some(id) = args.first() else { bail!("usage: serve-allow <ID> [note]") };
            let id = roachat_core::UserId::parse(id)?;
            if server::allow_add(data, &id, &args[1..].join(" "))? {
                println!("allowed {id}");
            } else {
                println!("already allowed");
            }
            if !server::load(data)?.closed {
                println!("note: access is open — the list only matters after `serve-access closed`");
            }
        }
        "serve-deny" => {
            let Some(id) = args.first() else { bail!("usage: serve-deny <ID>") };
            let id = roachat_core::UserId::parse(id)?;
            if server::allow_remove(data, &id)? {
                println!("removed {id}");
            } else {
                println!("not on the list");
            }
        }
        "serve-list" => {
            let cfg = server::load(data)?;
            println!("access: {}", if cfg.closed { "closed" } else { "open" });
            println!("{:#?}", cfg.limits);
            let list = server::read_allow(data)?;
            println!("allow list ({}):", list.len());
            for a in list {
                println!("  {} {}", a.id, a.note);
            }
        }
        _ => println!("{USAGE}"),
    }
    Ok(())
}

fn password() -> Result<String> {
    if let Ok(p) = std::env::var("ROACHAT_PASSWORD") {
        return Ok(p);
    }
    eprint!("backup password: ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn name_of(node: &Node, id: &str) -> String {
    if let Ok(g) = node.group(id) {
        return g.name;
    }
    node.contacts()
        .ok()
        .and_then(|cs| cs.into_iter().find(|c| c.id == id).map(|c| c.name))
        .unwrap_or_else(|| id.to_string())
}

fn find_group(node: &Node, q: &str) -> Result<String> {
    let q = q.trim();
    node.groups()?
        .into_iter()
        .find(|g| g.id == q || g.name.to_lowercase() == q.to_lowercase())
        .map(|g| g.id)
        .ok_or_else(|| anyhow::anyhow!("group not found: {q}"))
}

/// A contact's ID, or a group's chat id.
fn find_chat(node: &Node, q: &str) -> Result<String> {
    node.find_contact(q).map(|c| c.id).or_else(|_| find_group(node, q))
}

fn contact_ids(node: &Node, names: &[String]) -> Result<Vec<String>> {
    names.iter().map(|n| node.find_contact(n).map(|c| c.id)).collect()
}

fn print_status(node: &Node) {
    for s in node.transport_statuses() {
        println!(
            "{:<28} {:<5} {}",
            s.name,
            if s.up { "UP" } else { "down" },
            s.detail
        );
    }
}

async fn chat(node: &Node, who: &str) -> Result<()> {
    let contact = node.find_contact(who)?;
    println!("chat with {} — type to send, /status, /quit", contact.name);
    for m in node.history(&contact.id, 20)? {
        let who = if m.outgoing { "me" } else { contact.name.as_str() };
        println!("{who}: {}", m.body);
    }
    let mut events = node.subscribe();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                match line.trim() {
                    "" => {}
                    "/quit" => break,
                    "/status" => print_status(node),
                    text => match node.send(&contact.id, text, None).await {
                        Ok(m) => println!("  … sending {}", &m.msg_id[..8]),
                        Err(e) => println!("  ! {e}"),
                    },
                }
            }
            ev = events.recv() => match ev {
                Ok(NodeEvent::Message { message }) if !message.outgoing && message.contact == contact.id => {
                    println!("{}: {}", contact.name, message.body);
                }
                Ok(NodeEvent::Status { contact: c, msg_id, status }) if c == contact.id => {
                    let s = match status {
                        MsgStatus::Sent => "sent",
                        MsgStatus::Delivered => "delivered ✓",
                        _ => continue,
                    };
                    println!("  · {} {s}", &msg_id[..8]);
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    }
    Ok(())
}
