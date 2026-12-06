const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const state = {
  me: "",
  maxBody: 955,
  contacts: [],
  groups: [],             // group chats (ids "grp-…")
  active: null,           // open chat: a contact's id or a group's id
  history: new Map(),     // contact id -> messages[]
  unread: new Map(),
  transports: new Map(),
  links: new Map(),       // contact id -> "direct" | "relay" | "none" | "checking"
  replyTo: null,          // the message being answered in the open chat
};
const MAX_FILE = 50 * 1024 * 1024;

// ---------- helpers ----------
const COLORS = ["#2f6fe4", "#1f9d75", "#c2571a", "#8e44ad", "#c0392b", "#16a085", "#b7950b", "#2c3e50"];
function hashId(id) {
  let h = 0;
  for (const ch of id) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
  return h;
}
const colorFor = (id) => COLORS[hashId(id) % COLORS.length];
// Names in group chats: a colour per member that reads well in both themes (--n0…--n6).
const nameColor = (id) => `var(--n${hashId(id) % 7})`;
const short = (id) => `${id.slice(0, 10)}…${id.slice(-6)}`;
const bytes = (s) => new TextEncoder().encode(s).length;
const time = (ts) => new Date(ts * 1000).toLocaleTimeString(loc(), { hour: "2-digit", minute: "2-digit" });
const day = (ts) => new Date(ts * 1000).toLocaleDateString(loc(), { day: "numeric", month: "long", year: "numeric" });
const SVG = (body, cls = "") => `<svg class="ico ${cls}" viewBox="0 0 24 24">${body}</svg>`;
const STATUS_ICON = {
  pending: SVG('<circle cx="12" cy="12" r="8"/><path d="M12 8v4l3 2"/>', "st"),
  sent: SVG('<path d="M5 12.5l4.5 4.5L19 7.5"/>', "st"),
  delivered: SVG('<path d="M2 12.5l4.5 4.5L16 7.5"/><path d="M11.5 16l1 1L22 7.5"/>', "st"),
  received: "",
  failed: SVG('<circle cx="12" cy="12" r="9"/><path d="M12 7.5v5.5"/><circle cx="12" cy="16.5" r=".6" class="fill"/>', "st"),
};
const FILE_ICON = SVG('<path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" class="doc"/><path d="M14 2v6h6M8 13h8M8 17h6"/>', "doc-ico");
// Time for the chat list: hh:mm today, a date otherwise.
function listTime(ts) {
  const d = new Date(ts * 1000), now = new Date();
  if (d.toDateString() === now.toDateString()) return time(ts);
  return d.toLocaleDateString(loc(), d.getFullYear() === now.getFullYear() ? { day: "numeric", month: "short" } : { day: "2-digit", month: "2-digit", year: "2-digit" });
}
const STATUS_TITLE = { pending: "отправляется", sent: "отправлено в сеть", delivered: "доставлено", received: "", failed: "не доставлено" };
const GROUP_STATUS_TITLE = { sent: "отправлено, получили ещё не все", delivered: "доставлено всем", failed: "доставлено не всем" };
const contactById = (id) => state.contacts.find((c) => c.id === id);
// Latest activity in a chat: its last message, else when the contact or group appeared.
function lastTs(c) {
  const h = state.history.get(c.id);
  return h?.length ? h[h.length - 1].local_ts : c.added_at || c.created_at || 0;
}
// All chats, the freshest first.
const sortedChats = () =>
  [...state.contacts, ...state.groups].sort((a, b) => lastTs(b) - lastTs(a) || a.name.localeCompare(b.name, lang, { sensitivity: "base" }));
const groupById = (id) => state.groups.find((g) => g.id === id);
const isGroup = (id) => typeof id === "string" && id.startsWith("grp-");
const chatById = (id) => (isGroup(id) ? groupById(id) : contactById(id));
// Group messages carry the group id (16 bytes) in the envelope, replies the quoted message's id.
const GROUP_OVERHEAD = 16;
const REPLY_OVERHEAD = 16;
const limitFor = (id) => state.maxBody - (isGroup(id) ? GROUP_OVERHEAD : 0) - (state.replyTo ? REPLY_OVERHEAD : 0);
function plural(n, one, few, many) {
  const m10 = n % 10, m100 = n % 100;
  if (m10 === 1 && m100 !== 11) return one;
  if (m10 >= 2 && m10 <= 4 && (m100 < 12 || m100 > 14)) return few;
  return many;
}
const membersText = (n) => (lang === "ru" ? `${n} ${plural(n, "участник", "участника", "участников")}` : `${n} ${n === 1 ? "member" : "members"}`);
const isAdmin = (g) => g.active && g.members[0]?.id === state.me;
// Name of a group member: t("Вы"), the contact's name, their profile name, or a short ID.
function memberName(g, id) {
  if (id === state.me) return t("Вы");
  const c = contactById(id);
  if (c) return c.name;
  const m = g?.members.find((x) => x.id === id);
  return m?.name || short(id);
}
const isImage = (name) => /\.(jpe?g|png|gif|webp|bmp|avif)$/i.test(name);

function fmtSize(n) {
  if (n < 1024) return `${n} ${t("Б")}`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(n < 10240 ? 1 : 0)} ${t("КБ")}`;
  return `${(n / 1024 / 1024).toFixed(1)} ${t("МБ")}`;
}

// Fills an avatar circle: the contact's photo, or the first letter on a colour.
function avatarFill(el, c) {
  el.replaceChildren();
  if (c.avatar) {
    el.style.background = "transparent";
    el.append(Object.assign(document.createElement("img"), { src: c.avatar, alt: "" }));
  } else {
    el.style.background = colorFor(c.id);
    el.textContent = ((c.name || "").trim()[0] || "?").toUpperCase();
  }
}

function preview(m) {
  if (m.file) return "📎 " + m.file.name;
  return m.body.split("\n")[0];
}

const ERRORS = [
  [/programs and scripts cannot be sent/, "Программы и скрипты пересылать нельзя."],
  [/programs and scripts cannot be opened from the chat/, "Программы и скрипты не открываются из чата."],
  [/file is too big.*/, "Файл слишком большой: можно до 50 МБ."],
  [/the file is no longer on this device/, "Файла больше нет на этом устройстве."],
  [/name is longer than (\d+) characters/, "Имя длиннее $1 символов."],
  [/about is longer than (\d+) characters/, "«О себе» длиннее $1 символов."],
  [/avatar is too big.*/, "Фото слишком большое."],
  [/avatar is not a .*/, "Это не картинка JPEG, PNG, WebP или GIF."],
  [/unknown contact/, "Контакт не найден."],
  [/name is too long/, "Имя слишком длинное."],
  [/name is empty/, "Введите имя."],
  [/add at least one member/, "Выберите хотя бы одного участника."],
  [/too many members \(max (\d+)\)/, "Слишком много участников: можно до $1."],
  [/only the group's admin can do this/, "Это может сделать только администратор группы."],
  [/you are not in this group/, "Вы больше не участник этой группы."],
  [/unknown group/, "Группа не найдена."],
  [/accept the invitation first/, "Сначала примите приглашение."],
  [/only encrypted relays \(wss:\/\/\) are allowed/, "Можно только защищённые relay (wss://)."],
  [/a Nostr relay address starts with wss:\/\//, "Адрес Nostr-relay начинается с wss://."],
  [/port 1883 is plain MQTT.*/, "Порт 1883 — MQTT без шифрования. Укажите TLS-порт брокера (обычно 8883)."],
  [/p2p server needs ID@host:port/, "Для узла p2p нужен ID и адрес: p2p:roa1…@адрес:порт."],
  [/unknown server type “([^”]*)”.*/, "Неизвестный тип сервера «$1»: бывает p2p, nostr или mqtt."],
  [/unknown server address: .*/, "Не похоже на адрес сервера. Пример: mqtt:mq.example.uz:8883."],
  [/(\S+) cannot be a server address/, "$1 не может быть адресом сервера."],
  [/bad host name (\S+)/, "Неверное имя хоста: $1."],
  [/bad port in .*/, "Неверный порт."],
  [/bad address .*/, "Неверный адрес: нужно адрес:порт."],
  [/bad relay path/, "Неверный путь в адресе relay."],
  [/server address is too long/, "Адрес слишком длинный."],
  [/too many servers at once \(at most (\d+)\)/, "За один раз можно добавить до $1 серверов."],
  [/too many servers \(at most (\d+)\)/, "Слишком много серверов: можно до $1."],
  [/no servers given/, "Введите адрес сервера или ссылку."],
  [/not a server link|bad link/, "Это не ссылка на серверы Roachat."],
  [/no servers to share/, "Нет включённых своих серверов."],
  [/this is your own ID, not a server's/, "Это ваш собственный ID, а не ID сервера."],
  [/invalid ID.*/, "Неверный ID."],
  [/message too long: (\d+) bytes, max (\d+)/, "Сообщение слишком длинное для этого чата: $1 байт, можно $2."],
  [/only http and https links open/, "Открываются только ссылки http и https."],
  [/no app can open this link/, "Нет приложения, которое открывает ссылки."],
  [/cannot add yourself as a contact/, "Это ваш собственный ID."],
  [/expected 24 words, got (\d+)/, "Нужно 24 слова, а введено $1."],
  [/invalid recovery phrase.*/, "Слова введены с ошибкой: проверьте каждое слово."],
  [/wrong password or damaged file/, "Неверный пароль или файл повреждён."],
  [/not a Roachat backup file/, "Это не файл резервной копии Roachat."],
];
// English: the core's messages as they are, as a sentence.
function enError(s) {
  s = s.replace(/^Error:\s*/, "").trim();
  if (!s) return s;
  s = s[0].toUpperCase() + s.slice(1);
  return /[.!?…]$/.test(s) ? s : s + ".";
}
const errText = (e) => (lang === "ru" ? ERRORS.reduce((s, [re, to]) => s.replace(re, to), String(e)) : enError(String(e)));

// ---------- context menu ----------
let menuOpenedAt = 0;
function showMenu(items, x, y) {
  const menu = $("ctxMenu");
  menu.replaceChildren();
  menu.style.minWidth = "";
  for (const it of items) {
    if (it === "-") {
      menu.append(document.createElement("hr"));
      continue;
    }
    const b = document.createElement("button");
    b.textContent = it.label;
    b.setAttribute("role", "menuitem");
    if (it.danger) b.className = "danger";
    b.onclick = () => {
      hideMenu();
      it.action();
    };
    menu.append(b);
  }
  menu.classList.remove("hidden");
  const r = menu.getBoundingClientRect();
  menu.style.left = Math.max(4, Math.min(x, innerWidth - r.width - 4)) + "px";
  menu.style.top = Math.max(4, Math.min(y, innerHeight - r.height - 4)) + "px";
  menuOpenedAt = Date.now();
  menu.querySelector("button")?.focus({ preventScroll: true });
}
function hideMenu() {
  $("ctxMenu").classList.add("hidden");
}
document.addEventListener("pointerdown", (e) => {
  if (!$("ctxMenu").contains(e.target)) hideMenu();
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") hideMenu();
});
addEventListener("resize", hideMenu);

// Right click on desktop, long press on touch screens.
function onMenu(el, open) {
  el.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    if (Date.now() - menuOpenedAt > 600) open(e.clientX, e.clientY);
  });
  let timer = null;
  let fired = false;
  el.addEventListener("touchstart", (e) => {
    fired = false;
    const t = e.touches[0];
    timer = setTimeout(() => {
      fired = true;
      if (Date.now() - menuOpenedAt > 600) open(t.clientX, t.clientY);
    }, 550);
  }, { passive: true });
  const cancel = () => clearTimeout(timer);
  el.addEventListener("touchmove", cancel, { passive: true });
  el.addEventListener("touchend", (e) => {
    cancel();
    // The long press opened the menu: don't also treat it as a tap.
    if (fired) e.preventDefault();
  });
}

function confirmBox(title, text, okLabel, danger = false) {
  return new Promise((resolve) => {
    const d = $("confirmDialog");
    $("confirmTitle").textContent = title;
    $("confirmText").textContent = text;
    const ok = $("confirmOk");
    ok.textContent = okLabel;
    ok.classList.toggle("danger-btn", danger);
    let result = false;
    ok.onclick = () => {
      result = true;
      d.close();
    };
    $("confirmCancel").onclick = () => d.close();
    d.onclose = () => resolve(result);
    d.showModal();
  });
}

// ---------- search ----------
// By the name shown, the name in the profile, or a piece of the ID (6+ characters).
// Case and е/ё don't matter.
const fold = (s) => (s || "").toLocaleLowerCase().replace(/ё/g, "е");
function chatMatches(c, query) {
  const q = fold(query).trim();
  if (!q) return true;
  return fold(c.name).includes(q) || fold(c.profile_name).includes(q) || (q.length >= 6 && c.id.toLowerCase().includes(q));
}
// A search field over a list of chats (li._chat): hides what doesn't match.
// Enter ticks the first match instead of submitting the dialog.
function listSearch(input, ul, none) {
  input.value = "";
  const apply = () => {
    let shown = 0;
    for (const li of ul.children) {
      li.hidden = !chatMatches(li._chat, input.value);
      if (!li.hidden) shown++;
    }
    none.classList.toggle("hidden", shown > 0 || ul.children.length === 0);
  };
  input.oninput = apply;
  input.onkeydown = (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      const box = [...ul.children].find((li) => !li.hidden)?.querySelector("input");
      if (box) {
        box.checked = !box.checked;
        ul.dispatchEvent(new Event("change"));
      }
    } else if (e.key === "Escape" && input.value) {
      e.preventDefault(); // clears the search, doesn't close the dialog
      input.value = "";
      apply();
    }
  };
  apply();
}

$("chatSearch").addEventListener("input", () => renderContacts());
$("chatSearch").addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    $("chatSearch").value = "";
    renderContacts();
    $("chatSearch").blur();
  } else if (e.key === "Enter") {
    const first = $("contacts").querySelector("li");
    if (first) first.click();
  }
});
// Ctrl+F / Ctrl+K: to the search (desktop).
document.addEventListener("keydown", (e) => {
  if ((e.ctrlKey || e.metaKey) && (e.key === "f" || e.key === "k" || e.code === "KeyF" || e.code === "KeyK") && !document.querySelector("dialog[open]")) {
    e.preventDefault();
    if (document.body.classList.contains("in-chat") && matchMedia("(max-width: 720px)").matches) history.back();
    $("chatSearch").focus();
    $("chatSearch").select();
  }
});

// ---------- rendering ----------
function renderContacts() {
  const ul = $("contacts");
  ul.replaceChildren();
  const any = state.contacts.length + state.groups.length > 0;
  $("emptyContacts").classList.toggle("hidden", any);
  $("chatSearchBox").classList.toggle("hidden", !any);
  const chats = sortedChats().filter((c) => chatMatches(c, $("chatSearch").value));
  $("noChatsFound").classList.toggle("hidden", !any || chats.length > 0);
  for (const c of chats) {
    const group = isGroup(c.id);
    const li = document.createElement("li");
    li.classList.toggle("active", c.id === state.active);
    li.onclick = () => openChat(c.id);
    onMenu(li, (x, y) => (group ? groupMenu(c.id, x, y) : contactMenu(c.id, x, y)));

    const av = document.createElement("div");
    av.className = "avatar" + (group ? " group" : "");
    avatarFill(av, c);

    const main = document.createElement("div");
    main.className = "c-main";
    const name = document.createElement("div");
    name.className = "c-name";
    name.textContent = c.name;
    if (c.muted) name.append(Object.assign(document.createElement("span"), { className: "c-muted", textContent: "🔕", title: t("Уведомления выключены") }));
    const last = document.createElement("div");
    last.className = "c-last";
    const msgs = state.history.get(c.id);
    const lm = msgs && msgs[msgs.length - 1];
    const who = (m) => (m.outgoing ? t("Вы: ") : m.sender ? memberName(c, m.sender) + ": " : "");
    if (group && !c.active) last.textContent = t("Вы не участник группы");
    else if (group && c.invited) last.textContent = t("Приглашает {0}", memberName(c, c.members[0]?.id));
    else if (lm) last.textContent = who(lm) + preview(lm);
    else last.textContent = group ? membersText(c.members.length) : short(c.id);
    const top = Object.assign(document.createElement("div"), { className: "c-row" });
    top.append(name);
    if (lm) {
      const when = Object.assign(document.createElement("span"), { className: "c-time" });
      if (lm.outgoing) when.innerHTML = STATUS_ICON[lm.status] || "";
      when.prepend(listTime(lm.local_ts));
      top.append(when);
    }
    const bottom = Object.assign(document.createElement("div"), { className: "c-row" });
    bottom.append(last);
    const n = state.unread.get(c.id) || 0;
    if (n) {
      const b = document.createElement("span");
      b.className = "badge";
      b.textContent = n;
      bottom.append(b);
    }
    main.append(top, bottom);
    li.append(av, main);
    ul.append(li);
  }
}

// Images are read from disk once per session and shown from blob: URLs.
const blobUrls = new Map();
async function fileUrl(m) {
  const key = `${m.contact}/${m.msg_id}/${m.outgoing}`;
  if (!blobUrls.has(key)) {
    const buf = await invoke("file_bytes", { contact: m.contact, msgId: m.msg_id, outgoing: m.outgoing });
    blobUrls.set(key, URL.createObjectURL(new Blob([buf])));
  }
  return blobUrls.get(key);
}

// Sizes of pictures already shown: a re-rendered picture keeps its place at once,
// so the list does not jump while it loads again.
const imgSizes = new Map();
function fileContent(m) {
  if (isImage(m.file.name)) {
    const img = document.createElement("img");
    img.className = "msg-img";
    img.alt = m.file.name;
    img.title = `${m.file.name} · ${fmtSize(m.file.size)}`;
    const key = `${m.contact}/${m.msg_id}/${m.outgoing}`;
    const size = imgSizes.get(key);
    if (size) [img.style.width, img.style.height] = size;
    img.onload = () => {
      if (!size) imgSizes.set(key, [img.offsetWidth + "px", img.offsetHeight + "px"]);
      if (stickToEnd) scrollToEnd();
    };
    fileUrl(m).then((u) => (img.src = u)).catch(() => {
      img.closest(".img-wrap")?.classList.add("plain");
      img.replaceWith(fileCard(m));
    });
    img.onclick = () => openViewer(m);
    return img;
  }
  return fileCard(m);
}

function fileCard(m) {
  const card = document.createElement("div");
  card.className = "file-card";
  card.title = t("Открыть");
  card.onclick = () => openFile(m);
  const icon = Object.assign(document.createElement("span"), { className: "file-icon", innerHTML: FILE_ICON });
  const info = document.createElement("div");
  info.append(
    Object.assign(document.createElement("div"), { className: "file-name", textContent: m.file.name }),
    Object.assign(document.createElement("div"), { className: "file-size", textContent: fmtSize(m.file.size) }),
  );
  card.append(icon, info);
  return card;
}

function renderMessages() {
  const box = $("messages");
  const msgs = state.history.get(state.active) || [];
  const group = isGroup(state.active) ? groupById(state.active) : null;
  if (group?.invited) return renderInvitation(box, group);
  if (box.dataset.contact !== state.active) stickToEnd = true;
  const keep = box.scrollTop;
  box.replaceChildren();
  let lastDay = "";
  const author = (m) => (m.outgoing ? state.me : m.sender || m.contact);
  // A run: messages in a row from one author on one day. Its first one carries the
  // name (groups), its last one the avatar (incoming group messages).
  const sameRun = (a, b) => a && b && author(a) === author(b) && a.outgoing === b.outgoing && day(a.local_ts) === day(b.local_ts);
  msgs.forEach((m, i) => {
    const d = day(m.local_ts);
    if (d !== lastDay) {
      const sep = document.createElement("div");
      sep.className = "day";
      sep.textContent = d;
      box.append(sep);
      lastDay = d;
    }
    const first = !sameRun(msgs[i - 1], m);
    const last = !sameRun(m, msgs[i + 1]);
    const image = m.file && isImage(m.file.name);
    const el = document.createElement("div");
    el.className = `msg ${m.outgoing ? "out" : "in"} ${m.status}${m.file ? (image ? " file image" : " file") : ""}`;
    el.dataset.id = m.msg_id;
    if (group && m.sender && first) {
      const who = document.createElement("span");
      who.className = "sender";
      who.style.color = nameColor(m.sender);
      who.textContent = memberName(group, m.sender);
      el.append(who);
    }
    if (m.reply_to) el.append(quoteEl(msgs.find((x) => x.msg_id === m.reply_to), group));
    const meta = document.createElement("span");
    meta.className = "meta";
    meta.innerHTML = m.outgoing ? STATUS_ICON[m.status] || "" : "";
    meta.prepend(time(m.local_ts));
    if (m.outgoing) meta.title = t((group && GROUP_STATUS_TITLE[m.status]) || STATUS_TITLE[m.status]);
    if (image) {
      // The time sits on the picture, as a dark pill in its corner.
      const wrap = Object.assign(document.createElement("div"), { className: "img-wrap" });
      wrap.append(fileContent(m), meta);
      el.append(wrap);
    } else {
      if (m.file) el.append(fileContent(m));
      else el.append(bodyEl(m.body));
    }
    if (m.outgoing && m.status === "failed") {
      const hint = document.createElement("span");
      hint.className = "fail-hint";
      hint.textContent = group
        ? t("Дошло не всем: с кем-то нет прямой связи. Отправится само, когда они появятся в сети (или повторите через меню).")
        : t("Не доставлено: нет прямой связи с собеседником. Отправится само, когда он появится в сети (или повторите через меню).");
      el.append(hint);
    }
    if (!image) el.append(meta);
    onMenu(el, (x, y) => messageMenu(m, x, y));
    if (group && !m.outgoing && m.sender) {
      // Incoming group messages: the member's picture to the left of the run's last bubble.
      const row = document.createElement("div");
      row.className = "msg-row" + (first ? "" : " cont");
      const av = document.createElement("div");
      av.className = "avatar msg-avatar" + (last ? "" : " gap");
      if (last) {
        avatarFill(av, contactById(m.sender) || { id: m.sender, name: memberName(group, m.sender) });
        if (contactById(m.sender)) {
          av.title = memberName(group, m.sender);
          av.onclick = () => openContactCard(m.sender);
        }
      }
      row.append(av, el);
      box.append(row);
    } else {
      if (!first) el.classList.add("cont");
      box.append(el);
    }
  });
  box.dataset.contact = state.active;
  if (stickToEnd) scrollToEnd();
  else box.scrollTop = keep;
  updateScrollUi();
}

// ---------- links in messages ----------
// http(s), www. and roachat://servers links become clickable. Nothing opens without
// the user seeing the real address first.
const LINK_RE = /\b(?:https?:\/\/|www\.)[^\s<>"'«»]+|\broachat:\/\/servers\?[^\s<>"'«»]+/gi;
// Punctuation after a link belongs to the sentence; a closing bracket only when unmatched.
function trimLink(s) {
  for (;;) {
    const ch = s.at(-1);
    const close = ")]}".indexOf(ch);
    if (/[.,;:!?…]/.test(ch)) s = s.slice(0, -1);
    else if (close >= 0 && s.split("([{"[close]).length < s.split(ch).length) s = s.slice(0, -1);
    else return s;
  }
}
function bodyEl(text) {
  const span = Object.assign(document.createElement("span"), { className: "body" });
  let at = 0;
  for (const m of text.matchAll(LINK_RE)) {
    if (m.index < at) continue;
    const link = trimLink(m[0]);
    if (!link) continue;
    span.append(text.slice(at, m.index));
    const a = Object.assign(document.createElement("a"), { className: "msg-link", textContent: link, title: link, tabIndex: 0 });
    a.onclick = (e) => {
      e.preventDefault();
      e.stopPropagation();
      openLink(link);
    };
    a.onkeydown = (e) => e.key === "Enter" && a.click();
    span.append(a);
    at = m.index + link.length;
  }
  span.append(text.slice(at));
  return span;
}
async function openLink(raw) {
  if (/^roachat:/i.test(raw)) {
    if ((await confirmAnchors(raw, true)) && $("anchorsDialog").open) renderAnchors();
    return;
  }
  let u;
  try {
    u = new URL(/^www\./i.test(raw) ? "https://" + raw : raw);
  } catch {
    return alert(t("Это не похоже на ссылку."));
  }
  if (u.protocol !== "http:" && u.protocol !== "https:") return;
  const warn = [];
  if (u.username || u.password) warn.push(t("⚠ Перед адресом сайта стоит имя пользователя: так часто маскируют поддельные сайты."));
  if (/(^|\.)xn--/.test(u.hostname)) warn.push(t("⚠ В адресе сайта есть нелатинские буквы: проверьте, что это нужный сайт, а не похожий на него."));
  if (u.protocol === "http:") warn.push(t("⚠ Соединение с сайтом не защищено (http)."));
  const text = [t("Сайт: {0}", u.hostname), u.href, ...warn].join("\n\n");
  if (!(await confirmBox(t("Открыть ссылку?"), text, t("Открыть")))) return;
  try {
    await invoke("open_link", { url: u.href });
  } catch (e) {
    alert(t("Не удалось открыть: ") + errText(e));
  }
}

// The quoted message inside a reply; a tap scrolls to it.
function quoteEl(q, group) {
  const el = document.createElement("div");
  el.className = "quote";
  if (!q) {
    el.classList.add("missing");
    el.textContent = t("Сообщение не найдено");
    return el;
  }
  const id = q.outgoing ? state.me : q.sender || q.contact;
  el.style.setProperty("--q", nameColor(id));
  el.append(
    Object.assign(document.createElement("div"), { className: "q-name", textContent: quoteAuthor(q, group) }),
    Object.assign(document.createElement("div"), { className: "q-text", textContent: preview(q) }),
  );
  el.onclick = (e) => {
    e.stopPropagation();
    jumpTo(q.msg_id);
  };
  return el;
}
function quoteAuthor(q, group) {
  if (q.outgoing) return t("Вы");
  if (group) return memberName(group, q.sender);
  return chatById(q.contact)?.name || short(q.contact);
}
function jumpTo(msgId) {
  const el = $("messages").querySelector(`.msg[data-id="${CSS.escape(msgId)}"]`);
  if (!el) return;
  stickToEnd = false;
  el.scrollIntoView({ block: "center", behavior: "smooth" });
  el.classList.remove("flash");
  void el.offsetWidth;
  el.classList.add("flash");
}

// ---------- reply in the composer ----------
function startReply(m) {
  state.replyTo = m;
  const group = isGroup(m.contact) ? groupById(m.contact) : null;
  const q = $("replyQuote");
  q.style.setProperty("--q", nameColor(m.outgoing ? state.me : m.sender || m.contact));
  $("replyName").textContent = t("Ответ: ") + quoteAuthor(m, group);
  $("replyText").textContent = preview(m);
  $("replyBar").classList.remove("hidden");
  updateCounter();
  $("input").focus();
}
function cancelReply() {
  state.replyTo = null;
  $("replyBar").classList.add("hidden");
  updateCounter();
}
$("replyClose").onclick = () => cancelReply();
$("replyQuote").onclick = () => state.replyTo && jumpTo(state.replyTo.msg_id);

// ---------- scrolling of the message list ----------
// While the list is at its end it stays there: new messages and pictures that finish
// loading keep the latest message in view. Scrolled up, it stays where the user left it.
let stickToEnd = true;
const fromEnd = (box) => box.scrollHeight - box.scrollTop - box.clientHeight;
function scrollToEnd(smooth = false) {
  const box = $("messages");
  stickToEnd = true;
  box.scrollTo({ top: box.scrollHeight, behavior: smooth ? "smooth" : "instant" });
  updateScrollUi();
}
function updateScrollUi() {
  const box = $("messages");
  $("toBottom").classList.toggle("show", fromEnd(box) > Math.max(240, box.clientHeight / 2));
}
$("messages").addEventListener("scroll", () => {
  const box = $("messages");
  stickToEnd = fromEnd(box) < 40;
  updateScrollUi();
}, { passive: true });
// The box changes height with the window and the composer: keep the end in view.
new ResizeObserver(() => (stickToEnd ? scrollToEnd() : updateScrollUi())).observe($("messages"));
$("toBottom").onclick = () => {
  scrollToEnd(true);
  if (!touch) $("input").focus();
};

// Thin scrollbars that show only while scrolling or when the pointer is at the edge.
for (const el of document.querySelectorAll(".autoscroll")) {
  let timer = 0;
  const show = () => {
    el.classList.add("scrolling");
    clearTimeout(timer);
    timer = setTimeout(() => el.classList.remove("scrolling"), 1000);
  };
  el.addEventListener("scroll", show, { passive: true });
  el.addEventListener("pointermove", (e) => {
    if (e.pointerType === "mouse" && e.clientX > el.getBoundingClientRect().right - 14) show();
  });
}

function renderHeader() {
  const c = chatById(state.active);
  if (!c) return;
  const group = isGroup(c.id);
  avatarFill($("chatAvatar"), c);
  $("chatAvatar").classList.toggle("group", group);
  $("chatName").textContent = c.name;
  $("chatId").textContent = c.id;
  $("chatAvatar").title = $("chatName").title = group ? t("Участники группы") : t("Профиль контакта");
  if (group) {
    $("chatLinkDot").className = "dot hidden";
    $("chatLinkText").textContent = !c.active
      ? t("Вы не участник группы")
      : (c.invited ? t("Приглашение · ") : "") + membersText(c.members.length);
    $("chatLink").title = t("Участники группы");
  } else renderLink();
  renderComposer();
}

// A group we were removed from: read only.
function renderComposer() {
  const g = isGroup(state.active) ? groupById(state.active) : null;
  const off = !!g && (!g.active || g.invited);
  $("input").disabled = off;
  $("attachBtn").disabled = off;
  $("input").placeholder = g?.invited
    ? t("Сначала примите приглашение")
    : off ? t("Вы больше не в группе") : touch ? t("Сообщение…") : t("Сообщение…  (Enter — отправить, Shift+Enter — новая строка)");
  updateCounter();
}

// ---------- P2P link to the open chat's contact ----------
// [dot, short label for the header, full explanation (tooltip / tap)]
const LINK_TEXT = {
  direct: ["ok", "P2P: прямая связь", "Прямая связь: файлы любого размера дойдут сразу."],
  relay: ["warn", "P2P: через ретранслятор", "Связь через ретранслятор: сообщения и небольшие файлы пройдут, большие (больше ~100 КБ) могут не пройти."],
  none: ["off", "P2P: нет связи", "Нет прямой связи: сообщения дойдут, а файлы уйдут сами, когда связь появится. Нажмите, чтобы проверить снова."],
  checking: ["off", "P2P: проверяю…", "Ищу собеседника в P2P-сети…"],
};
function renderLink() {
  if (!state.active || isGroup(state.active)) return;
  const [cls, text, full] = LINK_TEXT[state.links.get(state.active) || "none"];
  $("chatLinkDot").className = "dot " + cls;
  $("chatLinkText").textContent = t(text);
  $("chatLink").title = t(full);
}
// Look the contact up and dial them; the result arrives as a peer_link event.
async function probeLink(id) {
  if ((state.links.get(id) || "none") !== "none") return;
  state.links.set(id, "checking");
  renderLink();
  const ok = await invoke("probe_peer", { id }).catch(() => false);
  const now = await invoke("peer_link", { id }).catch(() => "none");
  state.links.set(id, ok && now === "none" ? "relay" : now);
  if (state.active === id) renderLink();
}
$("chatLink").onclick = () => {
  if (!state.active) return;
  if (isGroup(state.active)) return openGroupDialog(state.active);
  if (state.links.get(state.active) === "checking") return;
  state.links.delete(state.active);
  probeLink(state.active);
};

function renderNet() {
  const all = [...state.transports.values()];
  const up = all.filter((t) => t.up).length;
  const dot = $("netDot");
  dot.className = "dot " + (up === 0 ? "bad" : up < all.length / 2 ? "warn" : "ok");
  $("netText").textContent = all.length ? t("{0}/{1} каналов", up, all.length) : "…";
  const tb = $("netTable");
  tb.replaceChildren();
  const rank = (t) => (t.kind === "p2p" ? 0 : 1);
  for (const tp of all.sort((a, b) => rank(a) - rank(b) || a.name.localeCompare(b.name))) {
    const tr = document.createElement("tr");
    const c1 = document.createElement("td");
    const d = document.createElement("span");
    d.className = "dot " + (tp.up ? "ok" : "bad");
    c1.append(d);
    const c2 = document.createElement("td");
    c2.textContent = tp.kind === "p2p" ? t("P2P-сеть Roachat") : tp.name;
    const c3 = document.createElement("td");
    c3.className = "detail";
    c3.textContent = tp.kind === "p2p" ? p2pDetail(tp.detail) : tp.detail;
    tr.append(c1, c2, c3);
    tb.append(tr);
  }
}

function p2pDetail(d) {
  if (lang !== "ru") return d;
  return d
    .replace(/peers (\d+) \(roachat (\d+)\)/, "соединений $1 (Roachat: $2)")
    .replace(/known (\d+)/, "известных узлов $1")
    .replace("nat public", "NAT: открыт")
    .replace("nat private", "NAT: закрыт")
    .replace("nat unknown", "NAT: ?")
    .replace(/relay (\d+)/, "ретрансляторов $1")
    .replace(/mailbox (\d+)/, "хранит для других $1")
    .replace("mainline ok", "BitTorrent DHT ✓")
    .replace("mainline …", "BitTorrent DHT …")
    .replace("mainline off", "BitTorrent DHT выкл.");
}

function updateCounter() {
  const n = bytes($("input").value);
  const max = limitFor(state.active);
  const c = $("counter");
  c.textContent = n > max * 0.7 ? `${n}/${max}` : "";
  c.classList.toggle("over", n > max);
  $("sendBtn").disabled = n === 0 || n > max || $("input").disabled;
}

// ---------- actions ----------
async function loadHistory(id) {
  state.history.set(id, await invoke("history", { contact: id }));
}

// Phones: one pane at a time, Enter makes a new line (send with the button).
const touch = matchMedia("(pointer: coarse)").matches;

async function openChat(id) {
  // Narrow screens show the chat over the list; the system Back button returns.
  if (!document.body.classList.contains("in-chat")) history.pushState({ chat: true }, "");
  document.body.classList.add("in-chat");
  if (state.active !== id) {
    stickToEnd = true;
    if (state.replyTo) cancelReply();
  }
  state.active = id;
  state.unread.delete(id);
  if (!state.history.has(id)) await loadHistory(id);
  $("placeholder").classList.add("hidden");
  for (const el of ["chatHead", "messagesWrap", "composer"]) $(el).classList.remove("hidden");
  renderHeader();
  renderContacts();
  renderMessages();
  if (!isGroup(id)) probeLink(id);
  if (!touch && !$("input").disabled) $("input").focus();
}

function closeChat() {
  document.body.classList.remove("in-chat");
  state.active = null;
  $("placeholder").classList.remove("hidden");
  for (const el of ["chatHead", "messagesWrap", "composer"]) $(el).classList.add("hidden");
  renderContacts();
}

$("backBtn").onclick = () => history.back();
window.addEventListener("popstate", () => {
  if (document.body.classList.contains("in-chat")) closeChat();
});

async function send() {
  const input = $("input");
  const text = input.value.trim();
  if (!text || !state.active || bytes(text) > limitFor(state.active)) return;
  const reply = state.replyTo;
  input.value = "";
  if (reply) cancelReply();
  autoGrow();
  updateCounter();
  try {
    await invoke("send", { contact: state.active, text, replyTo: reply?.msg_id ?? null });
  } catch (e) {
    input.value = text;
    if (reply && state.active === reply.contact) startReply(reply);
    alert(t("Не удалось отправить: ") + errText(e));
  }
}

// ---------- contact actions ----------
function contactMenu(id, x, y) {
  const c = contactById(id);
  if (!c) return;
  showMenu(
    [
      { label: t("Профиль"), action: () => openContactCard(c.id) },
      { label: t("Переименовать…"), action: () => openAddDialog(c) },
      { label: t("Обновить профиль"), action: () => refreshProfile(c.id) },
      { label: c.muted ? t("Включить уведомления") : t("Выключить уведомления"), action: () => toggleMute(c.id) },
      "-",
      { label: t("Очистить чат…"), action: () => clearChat(c.id) },
      { label: t("Удалить контакт…"), danger: true, action: () => deleteContact(c.id) },
      { label: t("Заблокировать…"), danger: true, action: () => blockContact(c.id) },
    ],
    x,
    y,
  );
}

async function toggleMute(id) {
  const c = contactById(id);
  if (!c) return;
  try {
    const upd = await invoke("set_muted", { id, muted: !c.muted });
    state.contacts = state.contacts.map((x) => (x.id === id ? upd : x));
    renderContacts();
  } catch (e) {
    alert(errText(e));
  }
}

function dropContact(id) {
  state.contacts = state.contacts.filter((c) => c.id !== id);
  state.groups = state.groups.filter((g) => g.id !== id);
  state.history.delete(id);
  state.unread.delete(id);
  if (state.active === id) {
    if (document.body.classList.contains("in-chat") && history.state?.chat) history.back();
    closeChat();
  } else renderContacts();
}

async function clearChat(id) {
  const c = chatById(id);
  const text = isGroup(id)
    ? t("Вся переписка в группе «{0}» и полученные файлы будут удалены с этого устройства. Вы останетесь в группе.", c.name)
    : t("Вся переписка с «{0}» и полученные файлы будут удалены с этого устройства. Контакт останется.", c.name);
  const ok = await confirmBox(t("Очистить чат?"), text, t("Очистить"), true);
  if (!ok) return;
  try {
    await invoke("clear_chat", { id });
    state.history.set(id, []);
    renderContacts();
    if (state.active === id) renderMessages();
  } catch (e) {
    alert(errText(e));
  }
}

async function deleteContact(id) {
  const c = contactById(id);
  const ok = await confirmBox(t("Удалить контакт?"), t("«{0}» и вся переписка с ним будут удалены. Если он напишет снова, он появится как новый контакт.", c.name), t("Удалить"), true);
  if (!ok) return;
  try {
    await invoke("delete_contact", { id });
    dropContact(id);
  } catch (e) {
    alert(errText(e));
  }
}

async function blockContact(id) {
  const c = contactById(id);
  const ok = await confirmBox(t("Заблокировать?"), t("«{0}» будет удалён вместе с перепиской, а всё, что он пришлёт, будет игнорироваться. Разблокировать можно в настройках.", c.name), t("Заблокировать"), true);
  if (!ok) return;
  try {
    await invoke("block_contact", { id });
    dropContact(id);
  } catch (e) {
    alert(errText(e));
  }
}

async function refreshProfile(id) {
  try {
    const ok = await invoke("request_profile", { id });
    return ok;
  } catch (e) {
    alert(errText(e));
    return false;
  }
}

let cardId = null;
function fillContactCard() {
  const c = contactById(cardId);
  if (!c) return;
  avatarFill($("ccAvatar"), c);
  $("ccName").textContent = c.name;
  $("ccProfileName").textContent = c.named && c.profile_name && c.profile_name !== c.name ? t("в профиле: {0}", c.profile_name) : "";
  $("ccInfo").textContent = c.info;
  $("ccId").textContent = c.id;
  $("ccUpdated").textContent = c.profile_at
    ? t("Профиль получен ") + new Date(c.profile_at * 1000).toLocaleString(loc(), { dateStyle: "long", timeStyle: "short" })
    : t("Профиль ещё не получен. Он передаётся напрямую (P2P), когда вы оба в сети.");
}
function openContactCard(id) {
  cardId = id;
  $("ccError").textContent = "";
  fillContactCard();
  $("contactDialog").showModal();
}
$("contactDialog").onclose = () => (cardId = null);
$("ccRename").onclick = () => {
  const c = contactById(cardId);
  $("contactDialog").close();
  if (c) openAddDialog(c);
};
$("ccRefresh").onclick = async () => {
  $("ccError").textContent = t("Запрашиваю…");
  const ok = await refreshProfile(cardId);
  $("ccError").textContent = ok ? "" : t("Собеседник сейчас недоступен напрямую (P2P). Попробуйте позже.");
};

const openChatInfo = () => state.active && (isGroup(state.active) ? openGroupDialog(state.active) : openContactCard(state.active));
$("chatName").onclick = openChatInfo;
$("chatAvatar").onclick = openChatInfo;
$("chatMenuBtn").onclick = (e) => {
  const r = e.currentTarget.getBoundingClientRect();
  (isGroup(state.active) ? groupMenu : contactMenu)(state.active, r.right - 200, r.bottom + 4);
};

// ---------- groups ----------
function upsertGroup(g) {
  const i = state.groups.findIndex((x) => x.id === g.id);
  if (i >= 0) state.groups[i] = g;
  else {
    state.groups.push(g);
    if (!state.history.has(g.id)) state.history.set(g.id, []);
    if (g.invited && state.active !== g.id) state.unread.set(g.id, 1);
  }
  // Accepted: what the members wrote meanwhile arrives as ordinary messages.
  if (i >= 0 && !g.invited && state.active === g.id) $("messages").dataset.contact = "";
  renderContacts();
  if (state.active === g.id) {
    renderHeader();
    renderMessages();
  }
  if (gdId === g.id) fillGroupDialog();
}

// An invitation from someone who is not a contact: nothing from the group shows until
// the user accepts it.
function renderInvitation(box, g) {
  box.replaceChildren();
  box.dataset.contact = g.id;
  const card = document.createElement("div");
  card.className = "invite-card";
  const admin = g.members[0]?.id;
  const others = g.members.filter((m) => m.id !== state.me && m.id !== admin).map((m) => memberName(g, m.id));
  const p = (text, cls = "") => Object.assign(document.createElement("p"), { textContent: text, className: cls });
  card.append(
    Object.assign(document.createElement("h3"), { textContent: t("Приглашение в группу «{0}»", g.name) }),
    p(t("Вас приглашает {0}. Этого человека нет в ваших контактах.", memberName(g, admin))),
    p(others.length ? t("Ещё в группе: {0}.", others.join(", ")) : t("Других участников пока нет."), "muted small"),
    p(t("Пока вы не примете приглашение, сообщения и файлы группы не принимаются. Если примете, придут и сообщения за последние сутки."), "muted small"),
  );
  const row = document.createElement("div");
  row.className = "actions";
  const btn = (label, cls, fn) => {
    const b = Object.assign(document.createElement("button"), { textContent: label, className: cls });
    b.onclick = fn;
    row.append(b);
  };
  btn(t("Заблокировать"), "ghost danger-text", () => blockInviter(g.id));
  btn(t("Отклонить"), "ghost", () => declineGroup(g.id));
  btn(t("Принять"), "primary", () => acceptGroup(g.id));
  card.append(row);
  box.append(card);
}

async function acceptGroup(id) {
  try {
    upsertGroup(await invoke("accept_group", { id }));
  } catch (e) {
    alert(errText(e));
  }
}

async function declineGroup(id, quiet = false) {
  const g = groupById(id);
  if (!g) return false;
  if (!quiet && !(await confirmBox(t("Отклонить приглашение?"), t("Группа «{0}» исчезнет из списка. Пригласивший увидит, что вы отказались.", g.name), t("Отклонить"), true))) return false;
  try {
    await invoke("leave_group", { id });
    dropContact(id);
    return true;
  } catch (e) {
    alert(errText(e));
    return false;
  }
}

async function blockInviter(id) {
  const g = groupById(id);
  const admin = g?.members[0]?.id;
  if (!admin) return;
  const ok = await confirmBox(t("Заблокировать?"), t("Приглашение будет отклонено, а всё, что пришлёт {0}, — игнорироваться. Разблокировать можно в настройках.", memberName(g, admin)), t("Заблокировать"), true);
  if (!ok || !(await declineGroup(id, true))) return;
  try {
    await invoke("block_contact", { id: admin });
    dropContact(admin);
  } catch (e) {
    alert(errText(e));
  }
}

function groupMenu(id, x, y) {
  const g = groupById(id);
  if (!g) return;
  if (g.invited) {
    showMenu(
      [
        { label: t("Участники"), action: () => openGroupDialog(id) },
        { label: t("Принять приглашение"), action: () => acceptGroup(id) },
        "-",
        { label: t("Отклонить…"), danger: true, action: () => declineGroup(id) },
        { label: t("Заблокировать пригласившего…"), danger: true, action: () => blockInviter(id) },
      ],
      x,
      y,
    );
    return;
  }
  const items = [{ label: t("Участники"), action: () => openGroupDialog(id) }];
  if (isAdmin(g)) {
    items.push({ label: t("Переименовать…"), action: () => openPick("rename", id) });
    items.push({ label: t("Добавить участников…"), action: () => openPick("add", id) });
  }
  items.push(
    { label: g.muted ? t("Включить уведомления") : t("Выключить уведомления"), action: () => toggleGroupMute(id) },
    "-",
    { label: t("Очистить чат…"), action: () => clearChat(id) },
    { label: g.active ? t("Покинуть группу…") : t("Удалить группу…"), danger: true, action: () => leaveGroup(id) },
  );
  showMenu(items, x, y);
}

async function toggleGroupMute(id) {
  const g = groupById(id);
  if (!g) return;
  try {
    upsertGroup(await invoke("set_group_muted", { id, muted: !g.muted }));
  } catch (e) {
    alert(errText(e));
  }
}

async function leaveGroup(id) {
  const g = groupById(id);
  if (!g) return;
  const text = !g.active
    ? t("Группа «{0}» и вся переписка в ней будут удалены с этого устройства.", g.name)
    : isAdmin(g) && g.members.length > 1
      ? t("Вы администратор: группа перейдёт к «{0}». Переписка и файлы группы будут удалены с этого устройства.", memberName(g, g.members[1].id))
      : t("Вы перестанете получать сообщения группы «{0}». Переписка и файлы группы будут удалены с этого устройства.", g.name);
  const ok = await confirmBox(g.active ? t("Покинуть группу?") : t("Удалить группу?"), text, g.active ? t("Покинуть") : t("Удалить"), true);
  if (!ok) return;
  try {
    await invoke("leave_group", { id });
    if ($("groupDialog").open) $("groupDialog").close();
    dropContact(id);
  } catch (e) {
    alert(errText(e));
  }
}

let gdId = null;
function fillGroupDialog() {
  const g = groupById(gdId);
  if (!g) return;
  const admin = isAdmin(g);
  avatarFill($("gdAvatar"), g);
  $("gdName").textContent = g.name;
  $("gdCount").textContent = g.active ? membersText(g.members.length) : t("Вы больше не участник этой группы");
  $("gdNote").textContent = admin
    ? t("Вы администратор: можете переименовать группу, добавлять и удалять участников.")
    : t("Состав группы меняет администратор. Сообщения идут каждому участнику напрямую, без сервера.");
  $("gdRename").classList.toggle("hidden", !admin);
  $("gdAdd").classList.toggle("hidden", !admin);
  // The group's picture: chosen by the admin, fetched by the members from them.
  $("gdAvatarBtns").classList.toggle("hidden", !admin);
  $("gdAvatarDel").classList.toggle("hidden", !g.avatar);
  $("gdAvatarPick").textContent = g.avatar ? t("Сменить фото…") : t("Выбрать фото…");
  const ul = $("gdMembers");
  ul.replaceChildren();
  g.members.forEach((m, i) => {
    const li = document.createElement("li");
    const av = document.createElement("div");
    av.className = "avatar";
    const c = contactById(m.id);
    avatarFill(av, c || { id: m.id, name: memberName(g, m.id) });
    const main = document.createElement("div");
    main.className = "m-main";
    const tags = [i === 0 ? t("администратор") : "", !c && m.id !== state.me ? t("не в контактах") : ""].filter(Boolean).join(" · ");
    main.append(
      Object.assign(document.createElement("div"), { className: "m-name", textContent: memberName(g, m.id), title: m.id }),
      Object.assign(document.createElement("div"), { className: "m-tag", textContent: tags }),
    );
    li.append(av, main);
    if (admin && m.id !== state.me) {
      const b = Object.assign(document.createElement("button"), { className: "ghost", textContent: t("Удалить") });
      b.onclick = () => removeMember(g.id, m.id);
      li.append(b);
    }
    ul.append(li);
  });
}
function openGroupDialog(id) {
  gdId = id;
  $("gdError").textContent = "";
  fillGroupDialog();
  if (!$("groupDialog").open) $("groupDialog").showModal();
}
$("groupDialog").onclose = () => (gdId = null);
$("gdRename").onclick = () => openPick("rename", gdId);
async function setGroupAvatar(avatar) {
  try {
    $("gdError").textContent = "";
    upsertGroup(await invoke("set_group_avatar", { id: gdId, avatar }));
  } catch (e) {
    $("gdError").textContent = errText(e.message || e);
  }
}
$("gdAvatarPick").onclick = () => $("gdAvatarInput").click();
$("gdAvatarDel").onclick = () => setGroupAvatar("");
$("gdAvatarInput").onchange = async () => {
  const f = $("gdAvatarInput").files[0];
  $("gdAvatarInput").value = "";
  if (!f) return;
  try {
    await setGroupAvatar(await makeAvatar(f));
  } catch (e) {
    $("gdError").textContent = e.message || String(e);
  }
};
$("gdAdd").onclick = () => openPick("add", gdId);

async function removeMember(id, member) {
  const g = groupById(id);
  const ok = await confirmBox(t("Удалить из группы?"), t("«{0}» больше не будет получать сообщения группы «{1}».", memberName(g, member), g.name), t("Удалить"), true);
  if (!ok) return;
  try {
    upsertGroup(await invoke("remove_group_member", { id, member }));
  } catch (e) {
    $("gdError").textContent = errText(e);
  }
}

// One dialog: create a group, add members to it, or rename it.
const MAX_MEMBERS = 25;
let pick = { mode: "create", id: null };
function openPick(mode, id = null) {
  pick = { mode, id };
  const g = id ? groupById(id) : null;
  $("pickError").textContent = "";
  $("pickTitle").textContent = { create: t("Новая группа"), add: t("Добавить участников"), rename: t("Название группы") }[mode];
  $("pickSubmit").textContent = { create: t("Создать"), add: t("Добавить"), rename: t("Сохранить") }[mode];
  $("pickNameRow").classList.toggle("hidden", mode === "add");
  $("pickName").value = mode === "rename" ? g.name : "";
  const showList = mode !== "rename";
  const free = state.contacts.filter((c) => !g || !g.members.some((m) => m.id === c.id));
  const room = MAX_MEMBERS - (g ? g.members.length : 1);
  $("pickHint").textContent = showList ? t("Можно позвать ещё {0} из контактов. Каждый получит приглашение и сразу окажется в группе.", room) : "";
  $("pickHint").classList.toggle("hidden", !showList);
  $("pickEmpty").textContent = mode === "add" ? t("Все ваши контакты уже в группе.") : t("Сначала добавьте контакты: в группу можно позвать только их.");
  $("pickEmpty").classList.toggle("hidden", !showList || free.length > 0);
  const ul = $("pickList");
  ul.replaceChildren();
  ul.classList.toggle("hidden", !showList);
  if (showList) {
    for (const c of free) {
      const li = document.createElement("li");
      const label = document.createElement("label");
      const box = Object.assign(document.createElement("input"), { type: "checkbox", value: c.id });
      const av = document.createElement("div");
      av.className = "avatar";
      avatarFill(av, c);
      label.append(box, av, Object.assign(document.createElement("span"), { className: "p-name", textContent: c.name }));
      li.append(label);
      li._chat = c;
      ul.append(li);
    }
  }
  $("pickSearch").classList.toggle("hidden", !showList || free.length < 2);
  listSearch($("pickSearch"), ul, $("pickNone"));
  if (!$("pickDialog").open) $("pickDialog").showModal();
  if (mode !== "add" && !touch) $("pickName").focus();
}
$("pickForm").onsubmit = async (e) => {
  e.preventDefault();
  const members = [...$("pickList").querySelectorAll("input:checked")].map((b) => b.value);
  const name = $("pickName").value;
  $("pickSubmit").disabled = true;
  try {
    let g;
    if (pick.mode === "create") g = await invoke("create_group", { name, members });
    else if (pick.mode === "add") {
      if (!members.length) throw "add at least one member";
      g = await invoke("add_group_members", { id: pick.id, members });
    } else g = await invoke("rename_group", { id: pick.id, name });
    $("pickDialog").close();
    upsertGroup(g);
    if (pick.mode === "create") await openChat(g.id);
  } catch (err) {
    $("pickError").textContent = errText(err);
  } finally {
    $("pickSubmit").disabled = false;
  }
};

// ---------- messages & files ----------
function messageMenu(m, x, y) {
  const items = [];
  if (m.contact === state.active && !$("input").disabled) items.push({ label: t("Ответить"), action: () => startReply(m) });
  if (m.file) {
    items.push({ label: t("Открыть"), action: () => (isImage(m.file.name) ? openViewer(m) : openFile(m)) });
    items.push({ label: t("Сохранить как…"), action: () => saveFile(m) });
    if (m.outgoing && m.status === "failed") items.push({ label: t("Отправить снова"), action: () => resendFile(m) });
  } else {
    items.push({ label: t("Копировать текст"), action: () => navigator.clipboard.writeText(m.body) });
  }
  items.push({ label: t("Переслать…"), action: () => openForward(m) });
  showMenu(items, x, y);
}

// ---------- forwarding ----------
// A copy of the text or file goes to the chosen chats as a new message of ours.
let forwarding = null;
function openForward(m) {
  forwarding = m;
  $("forwardWhat").textContent = preview(m);
  $("forwardError").textContent = "";
  const ul = $("forwardList");
  ul.replaceChildren();
  const list = sortedChats().filter((c) => !isGroup(c.id) || (c.active && !c.invited));
  $("forwardEmpty").classList.toggle("hidden", list.length > 0);
  for (const c of list) {
    const li = document.createElement("li");
    const label = document.createElement("label");
    const box = Object.assign(document.createElement("input"), { type: "checkbox", value: c.id });
    const av = document.createElement("div");
    av.className = "avatar" + (isGroup(c.id) ? " group" : "");
    avatarFill(av, c);
    label.append(box, av, Object.assign(document.createElement("span"), { className: "p-name", textContent: c.name }));
    li.append(label);
    li._chat = c;
    ul.append(li);
  }
  ul.onchange = () => ($("forwardSubmit").disabled = !ul.querySelector("input:checked"));
  $("forwardSubmit").disabled = true;
  $("forwardSearch").classList.toggle("hidden", list.length < 2);
  listSearch($("forwardSearch"), ul, $("forwardNone"));
  $("forwardDialog").showModal();
  if (!touch && list.length > 1) $("forwardSearch").focus();
}
$("forwardDialog").onclose = () => (forwarding = null);
$("forwardForm").onsubmit = async (e) => {
  e.preventDefault();
  const m = forwarding;
  if (!m) return;
  const boxes = [...$("forwardList").querySelectorAll("input:checked")];
  $("forwardSubmit").disabled = true;
  $("forwardError").textContent = "";
  const failed = [];
  let bytes = null;
  for (const box of boxes) {
    const id = box.value;
    try {
      if (m.file) {
        bytes ??= new Uint8Array(await invoke("file_bytes", { contact: m.contact, msgId: m.msg_id, outgoing: m.outgoing }));
        await invoke("send_file", bytes, { headers: { "x-contact": id, "x-name": encodeURIComponent(m.file.name) } });
      } else {
        await invoke("send", { contact: id, text: m.body, replyTo: null });
      }
      box.checked = false; // sent: a second try won't send it again
    } catch (err) {
      failed.push(`${chatById(id)?.name || short(id)}: ${errText(err)}`);
    }
  }
  if (failed.length) {
    $("forwardError").textContent = failed.join("\n");
    $("forwardSubmit").disabled = false;
    return;
  }
  $("forwardDialog").close();
  if (boxes.length === 1) openChat(boxes[0].value);
};

async function saveFile(m) {
  try {
    await invoke("save_file", { contact: m.contact, msgId: m.msg_id, outgoing: m.outgoing, name: m.file.name });
  } catch (e) {
    alert(t("Не удалось сохранить: ") + errText(e));
  }
}

// Opens the file in the system's app for it (viewer, player, office...).
async function openFile(m) {
  try {
    await invoke("open_file", { contact: m.contact, msgId: m.msg_id, outgoing: m.outgoing, name: m.file.name });
  } catch (e) {
    const s = String(e);
    alert(s.includes("no app") ? t("Нет приложения, которое умеет открывать такие файлы. Сохраните файл через меню.") : t("Не удалось открыть: ") + errText(e));
  }
}

// Pictures open full screen inside the app.
let viewing = null;
async function openViewer(m) {
  viewing = m;
  $("viewerName").textContent = m.file.name;
  $("viewerImg").src = await fileUrl(m).catch(() => "");
  $("viewer").showModal();
}
$("viewerClose").onclick = () => $("viewer").close();
$("viewerImg").onclick = () => $("viewer").close();
$("viewerOpen").onclick = () => viewing && openFile(viewing);
$("viewerSave").onclick = () => viewing && saveFile(viewing);
$("viewer").onclose = () => (viewing = null);

async function resendFile(m) {
  try {
    await invoke("resend_file", { contact: m.contact, msgId: m.msg_id });
  } catch (e) {
    alert(errText(e));
  }
}

async function sendFiles(files) {
  if (!state.active) return;
  for (const f of files) {
    if (f.size > MAX_FILE) {
      alert(t("«{0}» больше 50 МБ — такие файлы пока не передаются.", f.name));
      continue;
    }
    try {
      const buf = new Uint8Array(await f.arrayBuffer());
      await invoke("send_file", buf, {
        headers: { "x-contact": state.active, "x-name": encodeURIComponent(f.name || "file") },
      });
    } catch (e) {
      alert(`«${f.name}»: ${errText(e)}`);
    }
  }
}

$("attachBtn").onclick = () => $("fileInput").click();
$("fileInput").onchange = async () => {
  const files = [...$("fileInput").files];
  $("fileInput").value = "";
  await sendFiles(files);
};
$("input").addEventListener("paste", (e) => {
  const files = [...(e.clipboardData?.files || [])];
  if (files.length) {
    e.preventDefault();
    sendFiles(files);
  }
});
let dragDepth = 0;
const hasFiles = (e) => [...(e.dataTransfer?.types || [])].includes("Files");
$("chat").addEventListener("dragenter", (e) => {
  if (!state.active || !hasFiles(e)) return;
  dragDepth++;
  $("dropHint").classList.remove("hidden");
});
$("chat").addEventListener("dragleave", () => {
  if (--dragDepth <= 0) {
    dragDepth = 0;
    $("dropHint").classList.add("hidden");
  }
});
$("chat").addEventListener("dragover", (e) => {
  if (state.active && hasFiles(e)) e.preventDefault();
});
$("chat").addEventListener("drop", (e) => {
  dragDepth = 0;
  $("dropHint").classList.add("hidden");
  if (!state.active || !hasFiles(e)) return;
  e.preventDefault();
  sendFiles([...e.dataTransfer.files]);
});

// ---------- events ----------
function onEvent(ev) {
  if (ev.type === "anchors") {
    if ($("anchorsDialog").open) renderAnchors();
    return;
  }
  if (ev.type === "message") {
    const m = ev.message;
    const list = state.history.get(m.contact);
    if (list && !list.some((x) => x.msg_id === m.msg_id && x.outgoing === m.outgoing)) list.push(m);
    if (!m.outgoing && m.contact !== state.active) {
      state.unread.set(m.contact, (state.unread.get(m.contact) || 0) + 1);
    }
    if (!list && m.contact === state.active) loadHistory(m.contact).then(renderMessages);
    renderContacts();
    if (m.contact === state.active) renderMessages();
  } else if (ev.type === "status") {
    const m = (state.history.get(ev.contact) || []).find((x) => x.outgoing && x.msg_id === ev.msg_id);
    if (m && m.status !== "delivered") m.status = ev.status;
    if (ev.contact === state.active) renderMessages();
  } else if (ev.type === "contact" || ev.type === "contact_updated") {
    // "contact": a stranger wrote first (shown under their short ID until their profile arrives).
    const i = state.contacts.findIndex((c) => c.id === ev.contact.id);
    if (i >= 0) state.contacts[i] = ev.contact;
    else if (ev.type === "contact") {
      state.contacts.push(ev.contact);
      state.history.set(ev.contact.id, []);
    }
    state.contacts.sort((a, b) => a.name.localeCompare(b.name, lang, { sensitivity: "base" }));
    renderContacts();
    if (ev.contact.id === state.active) renderHeader();
    // Group chats show contact names for their members.
    if (isGroup(state.active)) renderMessages();
    if (ev.contact.id === cardId) {
      fillContactCard();
      $("ccError").textContent = "";
    }
  } else if (ev.type === "group") {
    upsertGroup(ev.group);
  } else if (ev.type === "peer_link") {
    state.links.set(ev.contact, ev.link);
    if (state.active === ev.contact) renderLink();
  } else if (ev.type === "transport") {
    state.transports.set(ev.status.name, ev.status);
    renderNet();
  }
}

function autoGrow() {
  const t = $("input");
  t.style.height = "auto";
  t.style.height = Math.min(t.scrollHeight, 160) + "px";
}

// ---------- wiring ----------
// Tell the app whether the user is looking: if not, new messages raise a notification.
function reportVisible() {
  const v = document.visibilityState === "visible" && document.hasFocus();
  invoke("set_visible", { value: v }).catch(() => {});
}

async function init() {
  for (const e of ["visibilitychange", "focus", "blur", "pagehide"]) {
    (e === "visibilitychange" ? document : window).addEventListener(e, reportVisible);
  }
  reportVisible();
  invoke("set_lang", { lang }).catch(() => {});
  await listen("roachat", (e) => onEvent(e.payload));
  state.me = await invoke("my_id");
  state.maxBody = await invoke("max_body");
  $("myIdBtn").title = t("Мой ID: ") + state.me;
  renderMe(await invoke("my_profile").catch(() => null));
  state.contacts = await invoke("contacts");
  state.groups = await invoke("groups");
  for (const c of [...state.contacts, ...state.groups]) await loadHistory(c.id);
  for (const t of await invoke("transports")) state.transports.set(t.name, t);
  renderContacts();
  renderNet();
  await refreshReminder();
  await listen("roachat-link", () => takeLink());
  takeLink();
}

// The sidebar's "me" card: my profile name over a short ID, or just the ID.
function renderMe(p) {
  const name = (p?.name || "").trim();
  const av = $("myAvatar");
  avatarFill(av, { id: state.me, name, avatar: p?.avatar || "" });
  av.classList.toggle("anon", !name && !p?.avatar);
  if (!name && !p?.avatar) {
    av.style.background = "";
    av.innerHTML = SVG('<circle cx="12" cy="8" r="4"/><path d="M4 21c0-4.4 3.6-7 8-7s8 2.6 8 7"/>');
  }
  $("myName").textContent = name;
  $("myName").classList.toggle("hidden", !name);
  $("myId").textContent = short(state.me);
}
async function copyMyId() {
  await navigator.clipboard.writeText(state.me);
  const el = $("myId");
  el.textContent = t("ID скопирован ✓");
  setTimeout(() => (el.textContent = short(state.me)), 1500);
}
$("myIdBtn").onclick = (e) => {
  e.stopPropagation();
  const r = $("myIdBtn").getBoundingClientRect();
  showMenu([
    { label: t("Скопировать мой ID"), action: copyMyId },
    { label: t("Мой профиль…"), action: () => $("profileBtn").click() },
    { label: t("Ключ восстановления…"), action: () => openWords() },
  ], r.left, r.bottom + 6);
  $("ctxMenu").style.minWidth = r.width + "px";
};

// The same dialog adds a contact or, given one, renames it.
let renaming = null;
function openAddDialog(c) {
  renaming = c ? c.id : null;
  $("addError").textContent = "";
  $("addForm").reset();
  $("addTitle").textContent = c ? t("Имя контакта") : t("Новый контакт");
  $("addSubmit").textContent = c ? t("Сохранить") : t("Добавить");
  $("addId").readOnly = !!c;
  // Renaming: an empty name gives the name back to the contact's profile.
  $("addName").required = !c;
  $("addNameHint").classList.toggle("hidden", !c);
  $("addName").placeholder = c ? c.profile_name || t("Имя из профиля контакта") : t("Например, Алексей");
  if (c) {
    $("addId").value = c.id;
    $("addName").value = c.named ? c.name : "";
  }
  $("addDialog").showModal();
  (c ? $("addName") : $("addId")).focus();
}
$("addBtn").onclick = (e) => {
  const r = e.currentTarget.getBoundingClientRect();
  showMenu(
    [
      { label: t("Новый контакт"), action: () => openAddDialog() },
      { label: t("Новая группа"), action: () => openPick("create") },
    ],
    r.left,
    r.bottom + 4,
  );
};
$("addCancel").onclick = () => $("addDialog").close();
$("addForm").onsubmit = async (e) => {
  e.preventDefault();
  try {
    const c = renaming
      ? await invoke("rename_contact", { id: renaming, name: $("addName").value })
      : await invoke("add_contact", { id: $("addId").value, name: $("addName").value });
    state.contacts = await invoke("contacts");
    $("addDialog").close();
    if (renaming) {
      renderContacts();
      if (state.active === c.id) renderHeader();
    } else await openChat(c.id);
  } catch (err) {
    $("addError").textContent = errText(err);
  }
};

// ---------- backup & restore ----------
for (const b of document.querySelectorAll("[data-close]")) {
  b.onclick = () => b.closest("dialog").close();
}
const showError = (id, e) => ($(id).textContent = String(e));

async function refreshReminder() {
  const hide = (await invoke("words_confirmed")) || (await invoke("words_reminder_hidden"));
  $("reminder").classList.toggle("hidden", hide);
}

$("reminderBtn").onclick = () => openWords();
$("reminderHide").onclick = async () => {
  await invoke("hide_words_reminder");
  $("reminder").classList.add("hidden");
};
$("showWordsBtn").onclick = () => {
  $("backupDialog").close();
  openWords();
};

let verifyIdx = [];
async function openWords() {
  $("wordsList").classList.add("hidden");
  $("verifyBox").classList.add("hidden");
  $("verifyBtn").classList.add("hidden");
  $("revealBtn").classList.remove("hidden");
  $("verifyError").textContent = "";
  $("v1").value = $("v2").value = "";
  $("wordsDialog").showModal();
}
$("revealBtn").onclick = async () => {
  const words = (await invoke("recovery_words")).split(" ");
  const ol = $("wordsList");
  ol.replaceChildren(...words.map((w) => Object.assign(document.createElement("li"), { textContent: w })));
  ol.classList.remove("hidden");
  $("revealBtn").classList.add("hidden");
  if (!(await invoke("words_confirmed"))) {
    const a = Math.floor(Math.random() * 12);
    const b = 12 + Math.floor(Math.random() * 12);
    verifyIdx = [a, b];
    $("v1Label").textContent = t("Слово №{0}", a + 1);
    $("v2Label").textContent = t("Слово №{0}", b + 1);
    $("verifyBox").classList.remove("hidden");
    $("verifyBtn").classList.remove("hidden");
  }
};
$("verifyBtn").onclick = async () => {
  // Hide the words while checking, so the user has to use what they wrote down.
  $("wordsList").classList.add("hidden");
  const words = (await invoke("recovery_words")).split(" ");
  const ok = [$("v1").value, $("v2").value].every((v, i) => v.trim().toLowerCase() === words[verifyIdx[i]]);
  if (!ok) {
    showError("verifyError", t("Не совпадает. Сверьтесь с записью и попробуйте ещё раз."));
    return;
  }
  await invoke("confirm_words");
  await refreshReminder();
  $("wordsDialog").close();
};

$("exportBtn").onclick = () => {
  $("backupDialog").close();
  $("exportForm").reset();
  $("expHistory").checked = true;
  $("expError").textContent = "";
  $("exportDialog").showModal();
};
$("exportForm").onsubmit = async (e) => {
  e.preventDefault();
  const p = $("expPass").value;
  if (p.length < 8) return showError("expError", t("Пароль слишком короткий."));
  if (p !== $("expPass2").value) return showError("expError", t("Пароли не совпадают."));
  $("expSubmit").disabled = true;
  $("expError").textContent = "";
  try {
    const path = await invoke("export_backup", { password: p, includeHistory: $("expHistory").checked });
    if (path) {
      $("exportDialog").close();
      alert("Резервная копия сохранена:\n" + path);
    }
  } catch (err) {
    showError("expError", errText(err));
  } finally {
    $("expSubmit").disabled = false;
  }
};

let restoreTab = "words";
let pickedPath = null;
$("restoreBtn").onclick = () => {
  $("backupDialog").close();
  $("curId").textContent = short(state.me);
  $("restoreWords").value = "";
  $("restorePass").value = "";
  $("restoreError").textContent = "";
  pickedPath = null;
  $("pickedFile").textContent = t("файл не выбран");
  $("restoreDialog").showModal();
};
for (const t of document.querySelectorAll(".tab")) {
  t.onclick = () => {
    restoreTab = t.dataset.tab;
    for (const x of document.querySelectorAll(".tab")) x.classList.toggle("active", x === t);
    $("tabWords").classList.toggle("hidden", restoreTab !== "words");
    $("tabFile").classList.toggle("hidden", restoreTab !== "file");
  };
}
$("pickFileBtn").onclick = async () => {
  const p = await invoke("pick_backup_file");
  if (p) {
    pickedPath = p;
    $("pickedFile").textContent = p;
  }
};
$("restoreSubmit").onclick = async () => {
  $("restoreError").textContent = "";
  $("restoreSubmit").disabled = true;
  try {
    if (restoreTab === "words") {
      await invoke("restore_words", { words: $("restoreWords").value });
    } else {
      if (!pickedPath) throw t("Выберите файл резервной копии.");
      await invoke("restore_backup", { path: pickedPath, password: $("restorePass").value });
    }
  } catch (err) {
    showError("restoreError", errText(err));
  } finally {
    $("restoreSubmit").disabled = false;
  }
};


// ---------- settings: profile, blocked, change ID ----------
$("settingsBtn").onclick = async () => {
  const n = (await invoke("blocked")).length;
  $("blockedCount").textContent = n ? `(${n})` : "";
  const a = (await invoke("anchors").catch(() => [])).filter((x) => x.active).length;
  $("anchorsCount").textContent = a ? `(${a})` : "";
  $("langSelect").value = langSetting();
  $("backupDialog").showModal();
};

// Language: "auto" follows the system. Switching redraws everything on screen.
$("langSelect").onchange = () => {
  setLang($("langSelect").value);
  invoke("set_lang", { lang }).catch(() => {});
  if (state.me) {
    $("myIdBtn").title = t("Мой ID: ") + state.me;
    renderContacts();
    renderNet();
    if (state.active) {
      renderHeader();
      renderMessages();
    }
  }
};

// ---------- anchor servers ----------
const KIND_LABEL = { p2p: "узел", nostr: "nostr", mqtt: "mqtt" };
function anchorRow(a) {
  const li = document.createElement("li");
  const main = document.createElement("div");
  main.className = "b-main";
  const title = document.createElement("div");
  title.append(
    Object.assign(document.createElement("span"), { className: "anchor-kind", textContent: t(KIND_LABEL[a.kind] || a.kind) }),
    document.createTextNode(a.name || a.address),
  );
  main.append(title);
  if (a.name) main.append(Object.assign(document.createElement("code"), { textContent: a.address, title: a.line }));
  if (a.peer) main.append(Object.assign(document.createElement("code"), { textContent: a.peer, title: a.peer }));
  li.append(main);
  return li;
}

async function renderAnchors() {
  const list = await invoke("anchors");
  const ul = $("anchorsList");
  ul.replaceChildren();
  $("anchorsEmpty").classList.toggle("hidden", list.length > 0);
  for (const a of list) {
    const li = anchorRow(a);
    li.classList.toggle("anchor-off", !a.active);
    const from = a.source ? t("от контакта {0}", contactById(a.source)?.name || short(a.source)) : t("ваш");
    const st = a.active ? t("используется") : a.enabled ? t("не используется: лимит или приём выключен") : t("выключен");
    li.querySelector(".b-main").append(Object.assign(document.createElement("div"), { className: "anchor-sub", textContent: `${from} · ${st}` }));
    const more = Object.assign(document.createElement("button"), { className: "ghost", textContent: "⋯", title: t("Действия") });
    more.onclick = (e) => {
      e.stopPropagation();
      const r = more.getBoundingClientRect();
      const items = [
        {
          label: a.enabled ? t("Выключить") : t("Включить"),
          action: async () => {
            await invoke("set_anchor_enabled", { line: a.line, source: a.source, enabled: !a.enabled });
            renderAnchors();
          },
        },
      ];
      if (!a.source) {
        items.push({
          label: t("Скопировать ссылку"),
          action: async () => navigator.clipboard.writeText(await invoke("anchor_link", { lines: [a.line] })),
        });
      }
      items.push({ label: t("Скопировать адрес"), action: () => navigator.clipboard.writeText(a.line) });
      items.push({
        label: t("Удалить"),
        action: async () => {
          await invoke("remove_anchor", { line: a.line, source: a.source });
          renderAnchors();
        },
      });
      showMenu(items, r.left, r.bottom + 4);
    };
    li.append(more);
    ul.append(li);
  }
}

$("anchorsBtn").onclick = async () => {
  $("backupDialog").close();
  $("anchorsError").textContent = "";
  $("anchorsInput").value = "";
  const st = await invoke("anchor_settings");
  $("anchorsShare").checked = st.share;
  $("anchorsAccept").checked = st.accept;
  await renderAnchors();
  $("anchorsDialog").showModal();
};
for (const id of ["anchorsShare", "anchorsAccept"]) {
  $(id).onchange = async () => {
    await invoke("set_anchor_settings", { share: $("anchorsShare").checked, accept: $("anchorsAccept").checked });
    renderAnchors();
  };
}
$("anchorsCopyAll").onclick = async () => {
  try {
    await navigator.clipboard.writeText(await invoke("anchor_link", { lines: [] }));
    $("anchorsError").textContent = "";
    $("anchorsCopyAll").textContent = t("Ссылка скопирована ✓");
    setTimeout(() => ($("anchorsCopyAll").textContent = t("Ссылка на мои серверы")), 1500);
  } catch (e) {
    $("anchorsError").textContent = errText(e);
  }
};

// Shows what a pasted text or a roachat:// link holds and adds it only if the user agrees.
async function confirmAnchors(text, fromLink) {
  let batch;
  try {
    batch = await invoke("preview_anchors", { text });
  } catch (e) {
    if (fromLink) {
      await confirmBox(t("Ссылка не распознана"), errText(e), t("Понятно"));
      return false;
    }
    throw e;
  }
  const d = $("anchorConfirmDialog");
  $("anchorConfirmTitle").textContent = fromLink ? t("Ссылка добавляет серверы") : t("Добавить серверы?");
  $("anchorConfirmLabel").textContent = batch.label ? t("Подпись в ссылке: «{0}» (её мог написать кто угодно).", batch.label) : "";
  $("anchorConfirmError").textContent = "";
  const ul = $("anchorConfirmList");
  ul.replaceChildren();
  for (const a of batch.servers) {
    const kind = a.kind;
    const address = kind === "nostr" ? (a.port === 443 ? `wss://${a.host}${a.path}` : `wss://${a.host}:${a.port}${a.path}`) : `${a.host.includes(":") ? `[${a.host}]` : a.host}:${a.port}`;
    ul.append(anchorRow({ kind, name: "", address, peer: a.peer, line: "" }));
  }
  return new Promise((resolve) => {
    let added = false;
    $("anchorConfirmOk").onclick = async () => {
      try {
        await invoke("add_anchors", { text });
        added = true;
        d.close();
      } catch (e) {
        $("anchorConfirmError").textContent = errText(e);
      }
    };
    $("anchorConfirmCancel").onclick = () => d.close();
    d.onclose = () => resolve(added);
    d.showModal();
  });
}

$("anchorsAdd").onclick = async () => {
  const text = $("anchorsInput").value.trim();
  $("anchorsError").textContent = "";
  try {
    if (await confirmAnchors(text, false)) {
      $("anchorsInput").value = "";
      renderAnchors();
    }
  } catch (e) {
    $("anchorsError").textContent = errText(e);
  }
};

// A roachat:// link opened the app (or reached it while running).
let linkBusy = false;
async function takeLink() {
  if (linkBusy) return;
  linkBusy = true;
  try {
    let url;
    while ((url = await invoke("take_link"))) {
      if ((await confirmAnchors(url, true)) && $("anchorsDialog").open) renderAnchors();
    }
  } finally {
    linkBusy = false;
  }
}

let profAvatar = "";
function showProfAvatar() {
  const el = $("profAvatar");
  avatarFill(el, { id: state.me, name: $("profName").value || "?", avatar: profAvatar });
  $("profAvatarDel").classList.toggle("hidden", !profAvatar);
}
function profCounts() {
  $("profNameCount").textContent = `${[...$("profName").value].length}/32`;
  $("profInfoCount").textContent = `${[...$("profInfo").value].length}/160`;
}
$("profileBtn").onclick = async () => {
  $("backupDialog").close();
  const p = await invoke("my_profile");
  $("profName").value = p.name;
  $("profInfo").value = p.info;
  profAvatar = p.avatar;
  $("profError").textContent = "";
  profCounts();
  showProfAvatar();
  $("profileDialog").showModal();
};
$("profName").addEventListener("input", () => {
  profCounts();
  if (!profAvatar) showProfAvatar();
});
$("profInfo").addEventListener("input", profCounts);
$("profAvatarPick").onclick = () => $("avatarInput").click();
$("profAvatarDel").onclick = () => {
  profAvatar = "";
  showProfAvatar();
};

// Crops the picture to a square and shrinks it until it fits the size limit.
async function makeAvatar(file) {
  const url = URL.createObjectURL(file);
  try {
    const img = await new Promise((ok, fail) => {
      const i = new Image();
      i.onload = () => ok(i);
      i.onerror = () => fail(new Error(t("Не удалось открыть картинку.")));
      i.src = url;
    });
    const side = Math.min(img.naturalWidth, img.naturalHeight);
    for (const [size, q] of [[256, 0.85], [192, 0.8], [160, 0.7], [128, 0.6]]) {
      const cv = document.createElement("canvas");
      cv.width = cv.height = size;
      cv.getContext("2d").drawImage(
        img,
        (img.naturalWidth - side) / 2,
        (img.naturalHeight - side) / 2,
        side,
        side,
        0,
        0,
        size,
        size,
      );
      const data = cv.toDataURL("image/jpeg", q);
      if (data.length < 60000) return data;
    }
    throw new Error(t("Картинка слишком сложная, выберите другую."));
  } finally {
    URL.revokeObjectURL(url);
  }
}
$("avatarInput").onchange = async () => {
  const f = $("avatarInput").files[0];
  $("avatarInput").value = "";
  if (!f) return;
  try {
    profAvatar = await makeAvatar(f);
    $("profError").textContent = "";
    showProfAvatar();
  } catch (e) {
    $("profError").textContent = e.message || String(e);
  }
};
$("profileForm").onsubmit = async (e) => {
  e.preventDefault();
  try {
    await invoke("set_profile", { name: $("profName").value, info: $("profInfo").value, avatar: profAvatar });
    $("profileDialog").close();
    renderMe({ name: $("profName").value, avatar: profAvatar });
  } catch (err) {
    $("profError").textContent = errText(err);
  }
};

async function renderBlocked() {
  const list = await invoke("blocked");
  const ul = $("blockedList");
  ul.replaceChildren();
  $("blockedEmpty").classList.toggle("hidden", list.length > 0);
  for (const b of list) {
    const li = document.createElement("li");
    const main = document.createElement("div");
    main.className = "b-main";
    main.append(
      Object.assign(document.createElement("div"), { textContent: b.name }),
      Object.assign(document.createElement("code"), { textContent: b.id, title: b.id }),
    );
    const btn = Object.assign(document.createElement("button"), { className: "ghost", textContent: t("Разблокировать") });
    btn.onclick = async () => {
      await invoke("unblock", { id: b.id });
      renderBlocked();
    };
    li.append(main, btn);
    ul.append(li);
  }
}
$("blockedBtn").onclick = async () => {
  $("backupDialog").close();
  await renderBlocked();
  $("blockedDialog").showModal();
};

$("changeIdBtn").onclick = () => {
  $("backupDialog").close();
  $("changeIdError").textContent = "";
  $("changeIdDialog").showModal();
};
$("changeIdSubmit").onclick = async () => {
  $("changeIdSubmit").disabled = true;
  try {
    await invoke("change_id");
  } catch (e) {
    $("changeIdError").textContent = errText(e);
  } finally {
    $("changeIdSubmit").disabled = false;
  }
};

$("netBtn").onclick = () => $("netDialog").showModal();
$("netClose").onclick = () => $("netDialog").close();

$("composer").onsubmit = (e) => {
  e.preventDefault();
  send();
};
$("input").addEventListener("keydown", (e) => {
  if (e.key === "Escape" && state.replyTo) {
    e.preventDefault();
    cancelReply();
    return;
  }
  if (e.key === "Enter" && !e.shiftKey && !touch) {
    e.preventDefault();
    send();
  }
});
$("input").addEventListener("input", () => {
  autoGrow();
  updateCounter();
});

init().catch((e) => alert(t("Ошибка запуска: ") + e));
