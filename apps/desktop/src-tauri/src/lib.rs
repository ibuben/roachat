//! Shared app code for desktop (main.rs) and mobile (Android/iOS entry point).

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_fs::{FsExt, OpenOptions};
#[cfg(not(target_os = "android"))]
use tauri_plugin_notification::NotificationExt;
use tokio::sync::broadcast::error::RecvError;
use roachat_core::{
    anchors::Batch, envelope::MAX_BODY, AnchorSettings, AnchorView, Blocked, Contact, Group, Link, Message, Node,
    NodeEvent, Profile, TransportStatus,
};

/// Whether the user is looking at the app (the UI reports it). While not, incoming
/// messages raise a system notification.
#[derive(Clone)]
struct Visible(Arc<AtomicBool>);

/// Interface language for texts made here (notifications, file dialogs): set by the
/// UI at start and when the user switches it. English until then.
static ENGLISH: AtomicBool = AtomicBool::new(true);

fn tr(ru: &'static str, en: &'static str) -> &'static str {
    if ENGLISH.load(Ordering::Relaxed) { en } else { ru }
}

#[tauri::command]
fn set_lang(lang: String) {
    ENGLISH.store(lang != "ru", Ordering::Relaxed);
}

#[tauri::command]
fn set_visible(visible: State<'_, Visible>, value: bool) {
    visible.0.store(value, Ordering::Relaxed);
}

/// A system notification for an incoming message (pops up with the system sound on
/// Android: the "messages" channel is created by the app's Kotlin side).
fn notify_incoming(app: &AppHandle, node: &Node, m: &Message) {
    let contacts = node.contacts().unwrap_or_default();
    let contact_name = |id: &str| contacts.iter().find(|c| c.id == id).map(|c| c.name.clone());
    let mut body = match &m.file {
        Some(f) => format!("{} {}", tr("Файл:", "File:"), f.name),
        None => m.body.chars().take(200).collect(),
    };
    let name = if let Some(sender) = &m.sender {
        // A group: its name on top, who wrote in front of the text.
        let Ok(g) = node.group(&m.contact) else { return };
        if g.muted {
            return;
        }
        let who = contact_name(sender)
            .or_else(|| g.members.iter().find(|x| &x.id == sender).map(|x| x.name.clone()))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| tr("Участник", "Member").into());
        body = format!("{who}: {body}");
        g.name
    } else {
        let contact = contacts.iter().find(|c| c.id == m.contact);
        if contact.is_some_and(|c| c.muted) {
            return;
        }
        contact.map(|c| c.name.clone()).unwrap_or_else(|| "Roachat".into())
    };
    post_notification(app, &m.msg_id, &name, &body);
}

/// An invitation to a group from someone who is not a contact (it waits for the user).
fn notify_invitation(app: &AppHandle, g: &Group) {
    let admin = g.members.first();
    let who = admin
        .map(|m| m.name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| admin.map(|m| format!("{}…", m.id.get(..10).unwrap_or(&m.id))))
        .unwrap_or_default();
    let body = if ENGLISH.load(Ordering::Relaxed) {
        format!("{who} is inviting you. Open to accept or decline.")
    } else {
        format!("{who} приглашает вас. Откройте, чтобы принять или отклонить.")
    };
    let key = g.id.trim_start_matches("grp-");
    post_notification(app, key, &if ENGLISH.load(Ordering::Relaxed) { format!("Invitation to the group “{}”", g.name) } else { format!("Приглашение в группу «{}»", g.name) }, &body);
}

/// `key`: hex; its first 8 digits make the Android notification id (one per message).
fn post_notification(app: &AppHandle, key: &str, title: &str, body: &str) {
    #[cfg(target_os = "android")]
    {
        let _ = app;
        let id = u32::from_str_radix(key.get(..8).unwrap_or("0"), 16).unwrap_or(0) as i32;
        if let Err(e) = android_notify::post(id, title, body) {
            eprintln!("[roachat] notification: {e}");
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = key;
        let _ = app.notification().builder().title(title).body(body).auto_cancel().show();
    }
}

/// Posts notifications through the app's Kotlin `Notifier` with the application
/// context, so they work with no activity (swiped from recents): Tauri plugins live
/// in the activity and stop answering when it is destroyed.
#[cfg(target_os = "android")]
mod android_notify {
    use jni::objects::{GlobalRef, JClass, JObject, JValue};
    use jni::JavaVM;
    use std::sync::OnceLock;

    struct Jni {
        vm: JavaVM,
        app_context: GlobalRef,
        notifier: GlobalRef,
    }
    static JNI: OnceLock<Jni> = OnceLock::new();

    /// Call once while the first activity is alive (from `setup`).
    pub fn init() -> Result<(), String> {
        let ac = ndk_context::android_context();
        let vm = unsafe { JavaVM::from_raw(ac.vm().cast()) }.map_err(|e| e.to_string())?;
        let (app_context, notifier) = {
            let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
            let activity = unsafe { JObject::from_raw(ac.context().cast()) };
            let res: jni::errors::Result<_> = (|| {
                let app = env
                    .call_method(&activity, "getApplicationContext", "()Landroid/content/Context;", &[])?
                    .l()?;
                // App classes are not visible to FindClass on native threads: use the app's loader.
                let loader = env.call_method(&app, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
                let name = env.new_string("org.roachat.app.Notifier")?;
                let cls = env
                    .call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?
                    .l()?;
                Ok((env.new_global_ref(app)?, env.new_global_ref(cls)?))
            })();
            std::mem::forget(activity); // not ours to release
            res.map_err(|e| e.to_string())?
        };
        let _ = JNI.set(Jni { vm, app_context, notifier });
        Ok(())
    }

    pub fn post(id: i32, title: &str, body: &str) -> Result<(), String> {
        let j = JNI.get().ok_or("not initialised")?;
        let mut env = j.vm.attach_current_thread().map_err(|e| e.to_string())?;
        let res: jni::errors::Result<()> = (|| {
            let cls = unsafe { JClass::from_raw(j.notifier.as_obj().as_raw()) };
            let t = env.new_string(title)?;
            let b = env.new_string(body)?;
            env.call_static_method(
                &cls,
                "post",
                "(Landroid/content/Context;ILjava/lang/String;Ljava/lang/String;)V",
                &[JValue::Object(j.app_context.as_obj()), JValue::Int(id), JValue::Object(&t), JValue::Object(&b)],
            )?;
            std::mem::forget(cls); // borrowed from the global ref
            Ok(())
        })();
        if res.is_err() {
            let _ = env.exception_clear();
        }
        res.map_err(|e| e.to_string())
    }
}

// ---- anchor servers ----

/// A `roachat://` link the system handed us, waiting for the UI (which asks the user
/// before anything is added). One at a time: a newer link replaces an unseen one.
#[derive(Default)]
struct PendingLink(std::sync::Mutex<Option<String>>);

/// Takes a link the app was opened with. Only server links are passed on; nothing is
/// added here: the UI shows what the link holds and asks first.
fn on_link(app: &AppHandle, url: &str) {
    let lower = url.to_ascii_lowercase();
    if url.len() > 4096 || !lower.starts_with("roachat://servers") {
        return;
    }
    *app.state::<PendingLink>().0.lock().unwrap() = Some(url.to_string());
    let _ = app.emit("roachat-link", ());
    // Desktop: bring the window forward (a phone opens the app itself).
    #[cfg(desktop)]
    if let Some(w) = app.webview_windows().into_values().next() {
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

#[tauri::command]
fn take_link(pending: State<'_, PendingLink>) -> Option<String> {
    pending.0.lock().unwrap().take()
}

#[tauri::command]
fn anchors(node: State<'_, Node>) -> R<Vec<AnchorView>> {
    node.anchors().map_err(err)
}

#[tauri::command]
fn preview_anchors(node: State<'_, Node>, text: String) -> R<Batch> {
    node.preview_anchors(&text).map_err(err)
}

#[tauri::command]
async fn add_anchors(node: State<'_, Node>, text: String) -> R<Vec<AnchorView>> {
    node.add_anchors(&text).await.map_err(err)
}

#[tauri::command]
async fn remove_anchor(node: State<'_, Node>, line: String, source: String) -> R<()> {
    node.remove_anchor(&line, &source).await.map_err(err)
}

#[tauri::command]
async fn set_anchor_enabled(node: State<'_, Node>, line: String, source: String, enabled: bool) -> R<()> {
    node.set_anchor_enabled(&line, &source, enabled).await.map_err(err)
}

#[tauri::command]
fn anchor_link(node: State<'_, Node>, lines: Vec<String>) -> R<String> {
    node.anchor_link(&lines).map_err(err)
}

#[tauri::command]
fn anchor_settings(node: State<'_, Node>) -> AnchorSettings {
    node.anchor_settings()
}

#[tauri::command]
async fn set_anchor_settings(node: State<'_, Node>, share: bool, accept: bool) -> R<AnchorSettings> {
    node.set_anchor_settings(share, accept).await.map_err(err)
}

#[tauri::command]
fn set_muted(node: State<'_, Node>, id: String, muted: bool) -> R<Contact> {
    node.set_muted(&id, muted).map_err(err)
}

// ---- groups ----

#[tauri::command]
fn groups(node: State<'_, Node>) -> R<Vec<Group>> {
    node.groups().map_err(err)
}

#[tauri::command]
async fn create_group(node: State<'_, Node>, name: String, members: Vec<String>) -> R<Group> {
    node.create_group(&name, &members).await.map_err(err)
}

#[tauri::command]
async fn set_group_avatar(node: State<'_, Node>, id: String, avatar: String) -> R<Group> {
    node.set_group_avatar(&id, &avatar).await.map_err(err)
}

#[tauri::command]
async fn rename_group(node: State<'_, Node>, id: String, name: String) -> R<Group> {
    node.rename_group(&id, &name).await.map_err(err)
}

#[tauri::command]
async fn add_group_members(node: State<'_, Node>, id: String, members: Vec<String>) -> R<Group> {
    node.add_group_members(&id, &members).await.map_err(err)
}

#[tauri::command]
async fn remove_group_member(node: State<'_, Node>, id: String, member: String) -> R<Group> {
    node.remove_group_member(&id, &member).await.map_err(err)
}

#[tauri::command]
async fn accept_group(node: State<'_, Node>, id: String) -> R<Group> {
    node.accept_group(&id).await.map_err(err)
}

#[tauri::command]
fn set_group_muted(node: State<'_, Node>, id: String, muted: bool) -> R<Group> {
    node.set_group_muted(&id, muted).map_err(err)
}

/// Async: it sends "I left" (sync commands run on a thread with no Tokio runtime).
#[tauri::command]
async fn leave_group(node: State<'_, Node>, id: String) -> R<()> {
    node.leave_group(&id).await.map_err(err)
}

#[tauri::command]
fn peer_link(node: State<'_, Node>, id: String) -> R<Link> {
    node.peer_link(&id).map_err(err)
}

/// Tries to reach the contact peer to peer now. True if they answered.
#[tauri::command]
async fn probe_peer(node: State<'_, Node>, id: String) -> R<bool> {
    node.probe_peer(&id).await.map_err(err)
}

/// Opens a file from the chat in the system's app for it (viewer, gallery, player).
#[tauri::command]
async fn open_file(app: AppHandle, node: State<'_, Node>, contact: String, msg_id: String, outgoing: bool, name: String) -> R<()> {
    let bytes = node.file_bytes(&contact, &msg_id, outgoing).map_err(err)?;
    // A copy under its real name (apps pick the viewer by extension), in the cache.
    let name = roachat_core::profile::clean_file_name(&name);
    // The system runs programs and scripts it is asked to "open": never hand it one
    // (files received before the checks were tightened, or a name the UI got wrong).
    if roachat_core::profile::is_executable(&name, &bytes[..bytes.len().min(16)]) {
        return Err("programs and scripts cannot be opened from the chat".into());
    }
    let dir = app.path().app_cache_dir().map_err(|e| e.to_string())?.join("open").join(&msg_id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(name);
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    mark_from_internet(&path);
    open_path(&app, &path)
}

/// Windows: the "downloaded from the Internet" mark (Zone.Identifier stream), so
/// SmartScreen, Office Protected View and macro blocking treat the file as untrusted.
#[cfg(target_os = "windows")]
fn mark_from_internet(path: &std::path::Path) {
    let mut ads = path.as_os_str().to_owned();
    ads.push(":Zone.Identifier");
    if let Err(e) = std::fs::write(&ads, "[ZoneTransfer]\r\nZoneId=3\r\n") {
        eprintln!("[roachat] zone mark: {e}");
    }
}

#[cfg(not(target_os = "windows"))]
fn mark_from_internet(_path: &std::path::Path) {}

/// Opens a web link from a message in the browser (the UI asked the user first).
/// Only http(s) with a host; the address is re-encoded by the URL parser, so what
/// reaches the system is exactly what the user was shown.
#[tauri::command]
fn open_link(app: AppHandle, url: String) -> R<()> {
    if url.len() > 8192 {
        return Err("link is too long".into());
    }
    let u = tauri::Url::parse(url.trim()).map_err(|_| "not a link".to_string())?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none_or(str::is_empty) {
        return Err("only http and https links open".into());
    }
    open_url(&app, u.as_str())
}

#[cfg(target_os = "android")]
fn open_url(app: &AppHandle, url: &str) -> R<()> {
    #[derive(serde::Serialize)]
    struct Args<'a> {
        url: &'a str,
    }
    app.state::<Opener>().0.run_mobile_plugin::<()>("openUrl", Args { url }).map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
fn open_url(_app: &AppHandle, url: &str) -> R<()> {
    // No shell in between: the URL is one argument. It starts with http(s)://, so
    // the program can't take it for an option.
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(url).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
struct Opener(tauri::plugin::PluginHandle<tauri::Wry>);

#[cfg(target_os = "android")]
fn open_path(app: &AppHandle, path: &std::path::Path) -> R<()> {
    #[derive(serde::Serialize)]
    struct Args {
        path: String,
    }
    app.state::<Opener>()
        .0
        .run_mobile_plugin::<()>("open", Args { path: path.to_string_lossy().into_owned() })
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
fn open_path(_app: &AppHandle, path: &std::path::Path) -> R<()> {
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(path).spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// The Kotlin side of `open_file` (FileOpenerPlugin in the app's Android project).
fn opener_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("roachat-opener")
        .setup(|_app, _api| {
            #[cfg(target_os = "android")]
            {
                let h = _api.register_android_plugin("org.roachat.app", "FileOpenerPlugin")?;
                _app.manage(Opener(h));
            }
            Ok(())
        })
        .build()
}

type R<T> = Result<T, String>;

fn err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

#[tauri::command]
fn my_id(node: State<'_, Node>) -> String {
    node.id().to_string()
}

#[tauri::command]
fn max_body() -> usize {
    MAX_BODY
}

#[tauri::command]
fn contacts(node: State<'_, Node>) -> R<Vec<Contact>> {
    node.contacts().map_err(err)
}

#[tauri::command]
async fn add_contact(node: State<'_, Node>, id: String, name: String) -> R<Contact> {
    node.add_contact(&id, &name).await.map_err(err)
}

// Async: clearing the name fetches the profile in the background (needs the runtime).
#[tauri::command]
async fn rename_contact(node: State<'_, Node>, id: String, name: String) -> R<Contact> {
    node.rename_contact(&id, &name).map_err(err)
}

#[tauri::command]
async fn delete_contact(node: State<'_, Node>, id: String) -> R<()> {
    node.delete_contact(&id).await.map_err(err)
}

#[tauri::command]
fn clear_chat(node: State<'_, Node>, id: String) -> R<()> {
    node.clear_chat(&id).map_err(err)
}

#[tauri::command]
async fn block_contact(node: State<'_, Node>, id: String) -> R<()> {
    node.block_contact(&id).await.map_err(err)
}

#[tauri::command]
fn unblock(node: State<'_, Node>, id: String) -> R<()> {
    node.unblock(&id).map_err(err)
}

#[tauri::command]
fn blocked(node: State<'_, Node>) -> R<Vec<Blocked>> {
    node.blocked().map_err(err)
}

#[tauri::command]
fn my_profile(node: State<'_, Node>) -> R<Profile> {
    node.my_profile().map_err(err)
}

#[tauri::command]
fn set_profile(node: State<'_, Node>, name: String, info: String, avatar: String) -> R<Profile> {
    node.set_profile(&name, &info, &avatar).map_err(err)
}

#[tauri::command]
async fn request_profile(node: State<'_, Node>, id: String) -> R<bool> {
    node.request_profile(&id).await.map_err(err)
}

/// Replaces the ID with a new one (contacts and history stay) and restarts.
#[tauri::command]
fn change_id(app: AppHandle, node: State<'_, Node>) -> R<()> {
    node.change_id().map_err(err)?;
    relaunch(&app)
}

/// Decodes a header value that the UI percent-encoded (file names may be non-ASCII).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file's bytes come as the request body; contact and name in headers.
/// On Android Tauri has no custom-protocol IPC: the body arrives via postMessage
/// as a JSON array of numbers instead of raw bytes.
#[tauri::command]
async fn send_file(node: State<'_, Node>, request: tauri::ipc::Request<'_>) -> R<Message> {
    let data = match request.body() {
        tauri::ipc::InvokeBody::Raw(b) => b.clone(),
        tauri::ipc::InvokeBody::Json(v) => {
            serde_json::from_value::<Vec<u8>>(v.clone()).map_err(|_| "expected file bytes".to_string())?
        }
    };
    let header = |k: &str| {
        request
            .headers()
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(percent_decode)
            .ok_or_else(|| format!("missing {k}"))
    };
    let contact = header("x-contact")?;
    let name = header("x-name")?;
    node.send_file(&contact, &name, data).await.map_err(err)
}

#[tauri::command]
async fn resend_file(node: State<'_, Node>, contact: String, msg_id: String) -> R<()> {
    node.resend_file(&contact, &msg_id).await.map_err(err)
}

/// Raw bytes of a sent or received file (the UI shows images from them).
#[tauri::command]
fn file_bytes(node: State<'_, Node>, contact: String, msg_id: String, outgoing: bool) -> R<tauri::ipc::Response> {
    node.file_bytes(&contact, &msg_id, outgoing)
        .map(tauri::ipc::Response::new)
        .map_err(err)
}

/// Asks where to save a file from the chat. Returns the path, or None if cancelled.
#[tauri::command]
async fn save_file(
    app: AppHandle,
    node: State<'_, Node>,
    contact: String,
    msg_id: String,
    outgoing: bool,
    name: String,
) -> R<Option<String>> {
    let bytes = node.file_bytes(&contact, &msg_id, outgoing).map_err(err)?;
    tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = app.dialog().file().set_title(tr("Сохранить файл", "Save file")).set_file_name(&name).blocking_save_file()
        else {
            return Ok(None);
        };
        let shown = path.to_string();
        let plain = path.as_path().map(|p| p.to_path_buf());
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        let mut f = app.fs().open(path, opts).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        f.sync_all().ok();
        drop(f);
        if let Some(p) = plain {
            mark_from_internet(&p);
        }
        Ok(Some(shown))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn history(node: State<'_, Node>, contact: String) -> R<Vec<Message>> {
    node.history(&contact, 500).map_err(err)
}

#[tauri::command]
async fn send(node: State<'_, Node>, contact: String, text: String, reply_to: Option<String>) -> R<Message> {
    node.send(&contact, &text, reply_to.as_deref()).await.map_err(err)
}

#[tauri::command]
fn transports(node: State<'_, Node>) -> Vec<TransportStatus> {
    node.transport_statuses()
}

// ---- backup & restore ----

#[tauri::command]
fn recovery_words(node: State<'_, Node>) -> String {
    node.recovery_words()
}

#[tauri::command]
fn words_confirmed(node: State<'_, Node>) -> bool {
    node.words_confirmed()
}

#[tauri::command]
fn confirm_words(node: State<'_, Node>) -> R<()> {
    node.confirm_words().map_err(err)
}

#[tauri::command]
fn words_reminder_hidden(node: State<'_, Node>) -> bool {
    node.words_reminder_hidden()
}

#[tauri::command]
fn hide_words_reminder(node: State<'_, Node>) -> R<()> {
    node.hide_words_reminder().map_err(err)
}

/// Asks where to save, then writes the encrypted backup. Returns the path, or None if cancelled.
#[tauri::command]
async fn export_backup(
    app: AppHandle,
    node: State<'_, Node>,
    password: String,
    include_history: bool,
) -> R<Option<String>> {
    let node = node.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .set_title(tr("Сохранить резервную копию Roachat", "Save Roachat backup"))
            .set_file_name("roachat-backup.rcb")
            .add_filter(tr("Резервная копия Roachat", "Roachat backup"), &["rcb"])
            .blocking_save_file()
        else {
            return Ok(None);
        };
        // Argon2id takes a moment; we are on a blocking thread already.
        let bytes = node.export_backup(&password, include_history).map_err(err)?;
        let shown = path.to_string();
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        let mut f = app.fs().open(path, opts).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        f.sync_all().ok();
        Ok(Some(shown))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn pick_backup_file(app: AppHandle) -> R<Option<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let picked = app
            .dialog()
            .file()
            .set_title(tr("Выберите резервную копию Roachat", "Choose a Roachat backup"))
            .add_filter(tr("Резервная копия Roachat", "Roachat backup"), &["rcb"])
            .blocking_pick_file();
        match picked {
            None => Ok(None),
            // A plain path on desktop, a content:// URI on Android.
            Some(p) => Ok(Some(p.to_string())),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Replaces the profile and restarts the app on success.
#[tauri::command]
async fn restore_backup(app: AppHandle, node: State<'_, Node>, path: String, password: String) -> R<()> {
    let node = node.inner().clone();
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path: FilePath = path.parse().map_err(|e: std::convert::Infallible| e.to_string())?;
        let bytes = app2.fs().read(path).map_err(|e| e.to_string())?;
        node.restore_from_backup(&bytes, &password).map_err(err)
    })
    .await
    .map_err(|e| e.to_string())??;
    relaunch(&app)
}

#[tauri::command]
fn restore_words(app: AppHandle, node: State<'_, Node>, words: String) -> R<()> {
    node.restore_from_words(&words).map_err(err)?;
    relaunch(&app)
}

/// After a profile swap the node must start over with the new identity.
#[cfg(desktop)]
fn relaunch(app: &AppHandle) -> ! {
    app.restart()
}

/// Mobile apps cannot respawn themselves: exit, the user opens the app again.
#[cfg(mobile)]
fn relaunch(app: &AppHandle) -> ! {
    app.cleanup_before_exit();
    std::process::exit(0)
}

/// Android: Rust's stderr goes nowhere. Pipe it into logcat (tag "roachat") and turn
/// on P2P diagnostics when `adb shell setprop debug.roachat.p2p 1` was set.
#[cfg(target_os = "android")]
fn android_diagnostics() {
    use std::ffi::{c_char, c_int, CStr, CString};
    use std::io::{BufRead, BufReader};
    use std::os::fd::FromRawFd;
    #[link(name = "log")]
    extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }
    extern "C" {
        fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
        fn pipe(fds: *mut c_int) -> c_int;
        fn dup2(old: c_int, new: c_int) -> c_int;
    }
    let mut buf = [0 as c_char; 92];
    let on = unsafe { __system_property_get(c"debug.roachat.p2p".as_ptr(), buf.as_mut_ptr()) } > 0
        && unsafe { CStr::from_ptr(buf.as_ptr()) }.to_bytes() == b"1";
    if on {
        std::env::set_var("ROACHAT_P2P_DEBUG", "1");
    }
    let mut fds = [0 as c_int; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 || unsafe { dup2(fds[1], 2) } < 0 {
        return;
    }
    let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            if let Ok(text) = CString::new(line) {
                unsafe { __android_log_write(4 /* INFO */, c"roachat".as_ptr(), text.as_ptr()) };
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "android")]
    android_diagnostics();
    let builder = tauri::Builder::default();
    // Desktop: a second launch (e.g. by a roachat:// link) hands its arguments to the
    // running app, and the deep-link plugin turns them into an open-url event.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
        if let Some(w) = app.webview_windows().into_values().next() {
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
    }));
    builder
        .plugin(tauri_plugin_deep_link::init())
        .manage(PendingLink::default())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(opener_plugin())
        .setup(|app| {
            // ROACHAT_DATA lets you run a second profile on the same machine.
            let dir = match std::env::var_os("ROACHAT_DATA") {
                Some(d) => PathBuf::from(d),
                None => app.path().app_data_dir()?,
            };
            let node = tauri::async_runtime::block_on(Node::start(&dir))?;
            #[cfg(target_os = "android")]
            if let Err(e) = android_notify::init() {
                eprintln!("[roachat] notifications unavailable: {e}");
            }
            // roachat:// links: registered by the installer; on Windows and Linux also at
            // run time, so a portable copy or a dev build gets them too.
            #[cfg(any(windows, target_os = "linux"))]
            if let Err(e) = app.deep_link().register_all() {
                eprintln!("[roachat] link scheme: {e}");
            }
            {
                let h = app.handle().clone();
                app.deep_link().on_open_url(move |ev| {
                    for u in ev.urls() {
                        on_link(&h, u.as_str());
                    }
                });
                if let Ok(Some(urls)) = app.deep_link().get_current() {
                    for u in urls {
                        on_link(app.handle(), u.as_str());
                    }
                }
            }
            let handle = app.handle().clone();
            let mut rx = node.subscribe();
            let visible = Visible(Arc::new(AtomicBool::new(true)));
            app.manage(visible.clone());
            let node2 = node.clone();
            tauri::async_runtime::spawn(async move {
                // Invitations already announced (a group event also comes on every change).
                let mut invited: std::collections::HashSet<String> = node2
                    .groups()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|g| g.invited)
                    .map(|g| g.id)
                    .collect();
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if let NodeEvent::Group { group } = &ev {
                                let hidden = cfg!(target_os = "android") || !visible.0.load(Ordering::Relaxed);
                                if group.invited && invited.insert(group.id.clone()) && hidden {
                                    notify_invitation(&handle, group);
                                }
                            }
                            if let NodeEvent::Message { message } = &ev {
                                // Android: Notifier checks itself whether the app is on screen
                                // (the WebView's visibility events are not reliable there).
                                let hidden = cfg!(target_os = "android") || !visible.0.load(Ordering::Relaxed);
                                if !message.outgoing && hidden {
                                    notify_incoming(&handle, &node2, message);
                                }
                            }
                            let _ = handle.emit("roachat", ev);
                        }
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    }
                }
            });
            app.manage(node);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            set_lang,
            open_link,
            set_visible,
            groups,
            create_group,
            rename_group,
            add_group_members,
            remove_group_member,
            set_group_muted,
            accept_group,
            leave_group,
            set_muted,
            peer_link,
            probe_peer,
            open_file,
            my_id,
            max_body,
            contacts,
            add_contact,
            rename_contact,
            set_group_avatar,
            delete_contact,
            clear_chat,
            block_contact,
            unblock,
            blocked,
            my_profile,
            set_profile,
            request_profile,
            change_id,
            send_file,
            resend_file,
            file_bytes,
            save_file,
            words_reminder_hidden,
            hide_words_reminder,
            history,
            send,
            transports,
            recovery_words,
            words_confirmed,
            confirm_words,
            export_backup,
            pick_backup_file,
            restore_backup,
            restore_words,
            take_link,
            anchors,
            preview_anchors,
            add_anchors,
            remove_anchor,
            set_anchor_enabled,
            anchor_link,
            anchor_settings,
            set_anchor_settings
        ])
        .build(tauri::generate_context!())
        .expect("error while building Roachat")
        .run(on_run_event);
}

#[cfg(not(target_os = "android"))]
fn on_run_event(_app: &AppHandle, _event: tauri::RunEvent) {}

/// Android: the node lives in the process, not in the activity. Closing the activity
/// (swiped from recents, Back) must not end the process, or the background service is
/// left with no node; reopening the app then needs a fresh window for the new activity.
#[cfg(target_os = "android")]
fn on_run_event(app: &AppHandle, event: tauri::RunEvent) {
    match event {
        tauri::RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
        tauri::RunEvent::ActivityRequested { activity_id, .. } => {
            // A new label for every new activity: destroying the old window only takes
            // effect after this handler returns, so reusing its label failed whenever the
            // activity was recreated while the old one was still around (e.g. Samsung
            // relaunches the app right after an update): the screen stayed blank.
            // The capability covers "main-*" (capabilities/default.json).
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2);
            for w in app.webview_windows().into_values() {
                let _ = w.destroy();
            }
            let label = format!("main-{}", NEXT.fetch_add(1, Ordering::Relaxed));
            if let Err(e) = tauri::WebviewWindowBuilder::new(app, &label, tauri::WebviewUrl::default())
                .activity_id(activity_id)
                .build()
            {
                eprintln!("[roachat] window for reopened activity: {e}");
            }
        }
        _ => {}
    }
}
