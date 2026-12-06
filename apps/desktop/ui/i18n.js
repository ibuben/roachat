// Interface language. Russian strings are the keys; EN holds their English versions.
// The choice is kept in localStorage: "ru", "en", or nothing (follow the system).

const EN = {
  // ---- chat list, chat, composer ----
  "Вы": "You",
  "Вы:": "You:",
  "Б": "B",
  "КБ": "KB",
  "МБ": "MB",
  "Уведомления выключены": "Notifications off",
  "Вы не участник группы": "You are not in this group",
  "Приглашает {0}": "Invitation from {0}",
  "Открыть": "Open",
  "Дошло не всем: с кем-то нет прямой связи. Отправится само, когда они появятся в сети (или повторите через меню).":
    "Not everyone got it: there is no direct connection to some members. It will be sent automatically when they come online (or retry from the menu).",
  "Не доставлено: нет прямой связи с собеседником. Отправится само, когда он появится в сети (или повторите через меню).":
    "Not delivered: no direct connection to the contact. It will be sent automatically when they come online (or retry from the menu).",
  "Сообщение не найдено": "Message not found",
  "Ответ:": "Reply to:",
  "Участники группы": "Group members",
  "Профиль контакта": "Contact profile",
  "Приглашение ·": "Invitation ·",
  "Сначала примите приглашение": "Accept the invitation first",
  "Вы больше не в группе": "You are no longer in the group",
  "Сообщение…": "Message…",
  "Сообщение… (Enter — отправить, Shift+Enter — новая строка)": "Message…  (Enter to send, Shift+Enter for a new line)",
  "{0}/{1} каналов": "{0}/{1} channels",
  "P2P-сеть Roachat": "Roachat P2P network",
  "Не удалось отправить:": "Could not send:",
  "Отправить": "Send",
  "Ответить": "Reply",
  "Сохранить как…": "Save as…",
  "Отправить снова": "Send again",
  "Копировать текст": "Copy text",
  "Переслать…": "Forward…",
  "Переслать": "Forward",
  "Пересылать некуда: нет ни контактов, ни групп.": "Nowhere to forward to: no contacts or groups.",
  "Это не похоже на ссылку.": "This doesn't look like a link.",
  "⚠ Перед адресом сайта стоит имя пользователя: так часто маскируют поддельные сайты.":
    "⚠ There is a user name in front of the site's address: a common trick to disguise fake sites.",
  "⚠ В адресе сайта есть нелатинские буквы: проверьте, что это нужный сайт, а не похожий на него.":
    "⚠ The site's address has non-Latin letters: make sure it is the site you expect and not a lookalike.",
  "⚠ Соединение с сайтом не защищено (http).": "⚠ The connection to the site is not secure (http).",
  "Сайт: {0}": "Site: {0}",
  "Открыть ссылку?": "Open the link?",
  "Не удалось сохранить:": "Could not save:",
  "Нет приложения, которое умеет открывать такие файлы. Сохраните файл через меню.": "No app can open this kind of file. Save the file from the menu.",
  "Не удалось открыть:": "Could not open:",
  "«{0}» больше 50 МБ — такие файлы пока не передаются.": "“{0}” is larger than 50 MB: such files can't be sent yet.",

  // ---- message status ----
  "отправляется": "sending",
  "отправлено в сеть": "sent to the network",
  "доставлено": "delivered",
  "не доставлено": "not delivered",
  "отправлено, получили ещё не все": "sent, not everyone has it yet",
  "доставлено всем": "delivered to everyone",
  "доставлено не всем": "not delivered to everyone",

  // ---- P2P link ----
  "P2P: прямая связь": "P2P: direct",
  "Прямая связь: файлы любого размера дойдут сразу.": "Direct connection: files of any size go through right away.",
  "P2P: через ретранслятор": "P2P: via relay",
  "Связь через ретранслятор: сообщения и небольшие файлы пройдут, большие (больше ~100 КБ) могут не пройти.":
    "Connected via a relay: messages and small files get through, large ones (over ~100 KB) may not.",
  "P2P: нет связи": "P2P: no connection",
  "Нет прямой связи: сообщения дойдут, а файлы уйдут сами, когда связь появится. Нажмите, чтобы проверить снова.":
    "No direct connection: messages will get through, and files will go out by themselves once connected. Tap to check again.",
  "P2P: проверяю…": "P2P: checking…",
  "Ищу собеседника в P2P-сети…": "Looking for the contact in the P2P network…",

  // ---- contacts ----
  "Профиль": "Profile",
  "Переименовать…": "Rename…",
  "Переименовать": "Rename",
  "Обновить профиль": "Refresh profile",
  "Включить уведомления": "Turn on notifications",
  "Выключить уведомления": "Mute notifications",
  "Очистить чат…": "Clear chat…",
  "Удалить контакт…": "Delete contact…",
  "Заблокировать…": "Block…",
  "Вся переписка в группе «{0}» и полученные файлы будут удалены с этого устройства. Вы останетесь в группе.":
    "All messages in the group “{0}” and received files will be deleted from this device. You will stay in the group.",
  "Вся переписка с «{0}» и полученные файлы будут удалены с этого устройства. Контакт останется.":
    "All messages with “{0}” and received files will be deleted from this device. The contact will stay.",
  "Очистить чат?": "Clear chat?",
  "Очистить": "Clear",
  "Удалить контакт?": "Delete contact?",
  "«{0}» и вся переписка с ним будут удалены. Если он напишет снова, он появится как новый контакт.":
    "“{0}” and all messages with them will be deleted. If they write again, they will appear as a new contact.",
  "Удалить": "Delete",
  "Заблокировать?": "Block?",
  "«{0}» будет удалён вместе с перепиской, а всё, что он пришлёт, будет игнорироваться. Разблокировать можно в настройках.":
    "“{0}” will be deleted together with your messages, and anything they send will be ignored. You can unblock them in Settings.",
  "Заблокировать": "Block",
  "в профиле: {0}": "in their profile: {0}",
  "Профиль получен": "Profile received",
  "Профиль ещё не получен. Он передаётся напрямую (P2P), когда вы оба в сети.": "No profile yet. It is sent directly (P2P) when you are both online.",
  "Запрашиваю…": "Requesting…",
  "Собеседник сейчас недоступен напрямую (P2P). Попробуйте позже.": "The contact can't be reached directly (P2P) right now. Try again later.",
  "Имя контакта": "Contact name",
  "Новый контакт": "New contact",
  "Имя из профиля контакта": "Name from the contact's profile",
  "Например, Алексей": "For example, Alex",
  "ID собеседника": "Contact's ID",
  "Имя (видно только вам)": "Name (only you see it)",
  "Оставьте поле пустым, чтобы имя бралось из профиля контакта и обновлялось само.":
    "Leave it empty to use the name from the contact's profile and keep it up to date.",

  // ---- groups ----
  "Приглашение в группу «{0}»": "Invitation to the group “{0}”",
  "Вас приглашает {0}. Этого человека нет в ваших контактах.": "{0} is inviting you. This person is not in your contacts.",
  "Ещё в группе: {0}.": "Also in the group: {0}.",
  "Других участников пока нет.": "No other members yet.",
  "Пока вы не примете приглашение, сообщения и файлы группы не принимаются. Если примете, придут и сообщения за последние сутки.":
    "Until you accept the invitation, the group's messages and files are not accepted. If you accept, messages from the last 24 hours will arrive too.",
  "Отклонить": "Decline",
  "Принять": "Accept",
  "Отклонить приглашение?": "Decline the invitation?",
  "Группа «{0}» исчезнет из списка. Пригласивший увидит, что вы отказались.":
    "The group “{0}” will disappear from the list. The person who invited you will see that you declined.",
  "Приглашение будет отклонено, а всё, что пришлёт {0}, — игнорироваться. Разблокировать можно в настройках.":
    "The invitation will be declined, and anything {0} sends will be ignored. You can unblock them in Settings.",
  "Участники": "Members",
  "Принять приглашение": "Accept invitation",
  "Отклонить…": "Decline…",
  "Заблокировать пригласившего…": "Block the inviter…",
  "Добавить участников…": "Add members…",
  "Добавить участников": "Add members",
  "Покинуть группу…": "Leave group…",
  "Удалить группу…": "Delete group…",
  "Группа «{0}» и вся переписка в ней будут удалены с этого устройства.": "The group “{0}” and all its messages will be deleted from this device.",
  "Вы администратор: группа перейдёт к «{0}». Переписка и файлы группы будут удалены с этого устройства.":
    "You are the admin: the group will pass to “{0}”. The group's messages and files will be deleted from this device.",
  "Вы перестанете получать сообщения группы «{0}». Переписка и файлы группы будут удалены с этого устройства.":
    "You will stop receiving messages from the group “{0}”. The group's messages and files will be deleted from this device.",
  "Покинуть группу?": "Leave the group?",
  "Удалить группу?": "Delete the group?",
  "Покинуть": "Leave",
  "Вы больше не участник этой группы": "You are no longer a member of this group",
  "Вы администратор: можете переименовать группу, добавлять и удалять участников.": "You are the admin: you can rename the group and add or remove members.",
  "Состав группы меняет администратор. Сообщения идут каждому участнику напрямую, без сервера.":
    "Only the admin changes who is in the group. Messages go to each member directly, without a server.",
  "Сменить фото…": "Change photo…",
  "Выбрать фото…": "Choose photo…",
  "администратор": "admin",
  "не в контактах": "not in contacts",
  "Удалить из группы?": "Remove from the group?",
  "«{0}» больше не будет получать сообщения группы «{1}».": "“{0}” will no longer receive messages from the group “{1}”.",
  "Новая группа": "New group",
  "Название группы": "Group name",
  "Например, Семья": "For example, Family",
  "Создать": "Create",
  "Добавить": "Add",
  "Сохранить": "Save",
  "Можно позвать ещё {0} из контактов. Каждый получит приглашение и сразу окажется в группе.":
    "You can invite {0} more of your contacts. Each of them gets an invitation and joins the group right away.",
  "Все ваши контакты уже в группе.": "All your contacts are already in the group.",
  "Сначала добавьте контакты: в группу можно позвать только их.": "Add contacts first: only they can be invited to a group.",

  // ---- my ID, recovery words ----
  "Мой ID": "My ID",
  "Мой ID:": "My ID:",
  "ID скопирован ✓": "ID copied ✓",
  "Скопировать мой ID": "Copy my ID",
  "Мой профиль…": "My profile…",
  "Мой профиль": "My profile",
  "Ключ восстановления…": "Recovery key…",
  "Ключ восстановления": "Recovery key",
  "Слово №{0}": "Word #{0}",
  "Не совпадает. Сверьтесь с записью и попробуйте ещё раз.": "That doesn't match. Check your notes and try again.",
  "Сохраните ключ восстановления.": "Save your recovery key.",
  "Без него ваш ID нельзя вернуть при переустановке или на другом устройстве.": "Without it, your ID can't be restored after a reinstall or on another device.",
  "Записать 24 слова": "Write down 24 words",
  "Напоминание можно вернуть из настроек: «Ключ восстановления»": "You can bring the reminder back in Settings: “Recovery key”",
  "Скрыть": "Hide",
  "Запишите слова на бумаге и храните в надёжном месте. Кто знает эти слова, может писать от вашего имени. Не фотографируйте и не отправляйте их в мессенджерах.":
    "Write the words down on paper and keep them somewhere safe. Anyone who knows these words can write as you. Don't photograph them or send them in messengers.",
  "Показать слова": "Show words",
  "Проверьте, что всё записано: введите слова с указанными номерами.": "Check that you wrote everything down: enter the words with these numbers.",
  "Проверить": "Check",

  // ---- backup and restore ----
  "Пароль слишком короткий.": "The password is too short.",
  "Пароли не совпадают.": "The passwords don't match.",
  "файл не выбран": "no file chosen",
  "Выберите файл резервной копии.": "Choose a backup file.",
  "Файл резервной копии": "Backup file",
  "Пароль (не меньше 8 символов)": "Password (at least 8 characters)",
  "Пароль ещё раз": "Password again",
  "Включить переписку": "Include messages",
  "Пароль восстановить нельзя. Без него файл бесполезен.": "The password can't be recovered. Without it, the file is useless.",
  "Сохранить…": "Save…",
  "Восстановить профиль": "Restore profile",
  "Текущий профиль на этом устройстве (": "The current profile on this device (",
  ") будет заменён. Если у него нет резервной копии, он будет потерян. После восстановления приложение перезапустится (на телефоне — закроется, откройте его снова).":
    ") will be replaced. If it has no backup, it will be lost. After restoring, the app will restart (on a phone it will close; open it again).",
  "Не запускайте один и тот же ID на двух устройствах одновременно — сообщения разойдутся между ними.":
    "Don't run the same ID on two devices at once: messages will be split between them.",
  "По 24 словам": "From 24 words",
  "Из файла": "From a file",
  "слово1 слово2 … слово24": "word1 word2 … word24",
  "Выбрать файл…": "Choose file…",
  "Пароль от резервной копии": "Backup password",
  "Восстановить": "Restore",

  // ---- anchor servers ----
  "узел": "node",
  "от контакта {0}": "from contact {0}",
  "ваш": "yours",
  "используется": "in use",
  "не используется: лимит или приём выключен": "not in use: over the limit or accepting is off",
  "выключен": "off",
  "Действия": "Actions",
  "Выключить": "Turn off",
  "Включить": "Turn on",
  "Скопировать ссылку": "Copy link",
  "Скопировать адрес": "Copy address",
  "Ссылка скопирована ✓": "Link copied ✓",
  "Ссылка на мои серверы": "Link to my servers",
  "Ссылка не распознана": "Link not recognized",
  "Понятно": "OK",
  "Ссылка добавляет серверы": "This link adds servers",
  "Добавить серверы?": "Add servers?",
  "Подпись в ссылке: «{0}» (её мог написать кто угодно).": "Label in the link: “{0}” (anyone could have written it).",
  "Опорные серверы": "Anchor servers",
  "Используются вместе с общедоступными. Узел Roachat (p2p) соединяет, пересылает и хранит сообщения для тех, кто не в сети; Nostr-relay и MQTT-брокер — только по TLS. Серверы не могут прочитать переписку, но видят ваш IP-адрес.":
    "Used together with the public ones. A Roachat node (p2p) connects people, relays and keeps messages for those who are offline; Nostr relays and MQTT brokers work over TLS only. Servers can't read your messages, but they see your IP address.",
  "Серверов нет.": "No servers.",
  "Добавить: адрес или ссылка roachat://": "Add: an address or a roachat:// link",
  "Сообщать мои серверы контактам": "Share my servers with contacts",
  "Использовать серверы, о которых сообщают контакты": "Use servers shared by contacts",
  "Добавляйте серверы только из источников, которым доверяете. Владелец сервера не прочитает переписку, но увидит ваш IP-адрес и то, что вы пользуетесь Roachat. Общедоступные серверы останутся включены.":
    "Only add servers from sources you trust. The server's owner can't read your messages, but will see your IP address and that you use Roachat. Public servers stay on.",

  // ---- profile, avatar ----
  "Не удалось открыть картинку.": "Could not open the picture.",
  "Картинка слишком сложная, выберите другую.": "The picture is too detailed, choose another one.",
  "Видят только ваши контакты: профиль передаётся напрямую (P2P), когда контакт его запросит.":
    "Only your contacts see it: the profile is sent directly (P2P) when a contact asks for it.",
  "Убрать": "Remove",
  "Имя": "Name",
  "Как вас называть": "What to call you",
  "О себе": "About",
  "Пара слов о себе": "A few words about yourself",

  // ---- blocked, change ID ----
  "Разблокировать": "Unblock",
  "Заблокированные": "Blocked",
  "Их сообщения, файлы и запросы профиля игнорируются.": "Their messages, files and profile requests are ignored.",
  "Список пуст.": "The list is empty.",
  "Сменить ID": "Change ID",
  "Сменить ID…": "Change ID…",
  "Будет создан новый ID. Старый перестанет работать на этом устройстве, и вернуть его можно только по его 24 словам или резервной копии.":
    "A new ID will be created. The old one will stop working on this device and can only be brought back with its 24 words or a backup.",
  "Контакты и переписка останутся.": "Contacts and messages stay.",
  "Собеседники увидят ваши сообщения как от нового человека: им нужно будет добавить новый ID (или он появится у них сам, когда вы напишете).":
    "Your contacts will see your messages as coming from a new person: they will need to add the new ID (or it will appear for them by itself when you write).",
  "Для нового ID нужно заново записать 24 слова.": "You will need to write down 24 new words for the new ID.",
  "Приложение перезапустится (на телефоне — закроется, откройте его снова).": "The app will restart (on a phone it will close; open it again).",

  // ---- main screen, settings ----
  "Ошибка запуска:": "Startup error:",
  "Состояние сети": "Network status",
  "Настройки": "Settings",
  "Поиск": "Search",
  "Поиск чатов": "Search chats",
  "Поиск контактов": "Search contacts",
  "Ничего не найдено.": "Nothing found.",
  "Новый контакт или группа": "New contact or group",
  "Пока никого нет. Отправьте свой ID собеседнику и добавьте его ID через «+». Там же создаётся группа.":
    "No one here yet. Send your ID to someone and add their ID with “+”. Groups are created there too.",
  "Мессенджер без серверов": "A messenger without servers",
  "Сообщения шифруются на устройстве и идут сразу через несколько независимых сетей. Выберите контакт слева или добавьте новый.":
    "Messages are encrypted on your device and travel through several independent networks at once. Pick a contact on the left or add a new one.",
  "К контактам": "Back to contacts",
  "Прямая связь (P2P) с собеседником: нужна для файлов": "Direct (P2P) connection to the contact: needed for files",
  "К последним сообщениям": "To the latest messages",
  "Показать сообщение": "Show message",
  "Не отвечать": "Don't reply",
  "Отменить ответ": "Cancel reply",
  "Отправить файл или картинку (только напрямую, P2P)": "Send a file or picture (direct only, P2P)",
  "Прикрепить файл": "Attach file",
  "Закрыть": "Close",
  "Отмена": "Cancel",
  "Отпустите, чтобы отправить файл": "Drop to send the file",
  "Каналы доставки": "Delivery channels",
  "Сообщение уходит одновременно во все доступные каналы. Достаточно, чтобы работал хотя бы один.":
    "A message goes out through all available channels at once. One working channel is enough.",
  "Имя, пара слов о себе и фото. Видят только ваши контакты.": "Name, a few words about yourself and a photo. Only your contacts see it.",
  "Ключ восстановления — 24 слова": "Recovery key: 24 words",
  "Возвращает ваш ID на любом устройстве. Контакты и переписку не содержит.": "Brings your ID back on any device. It doesn't hold contacts or messages.",
  "Сохранить файл резервной копии…": "Save a backup file…",
  "ID, контакты и, по желанию, переписка — в файле, зашифрованном паролем.": "Your ID, contacts and, if you like, messages in a password-protected file.",
  "Восстановить профиль…": "Restore profile…",
  "По 24 словам или из файла. Текущий профиль на этом устройстве будет заменён.": "From 24 words or a file. The current profile on this device will be replaced.",
  "Свои узлы и серверы — для локальной сети или национального сегмента, когда общедоступные недоступны.":
    "Your own nodes and servers, for a local network or a national segment when the public ones can't be reached.",
  "Кого вы заблокировали; здесь же можно разблокировать.": "People you blocked; you can unblock them here.",
  "Новый ID вместо текущего. Контакты и переписка останутся.": "A new ID instead of the current one. Contacts and messages stay.",
  "Язык": "Language",
  "Как в системе": "System default",
};

// "ru" or "en": the first of the system's languages we have, English otherwise.
function systemLang() {
  for (const l of navigator.languages?.length ? navigator.languages : [navigator.language || ""]) {
    const code = l.toLowerCase().slice(0, 2);
    if (code === "ru" || code === "en") return code;
  }
  return "en";
}
function langSetting() {
  const v = localStorage.getItem("lang");
  return v === "ru" || v === "en" ? v : "auto";
}
let lang = langSetting() === "auto" ? systemLang() : langSetting();

// Locale for dates and times: the system's own variant of the language if it has one.
const loc = () => (navigator.languages || []).find((l) => l.toLowerCase().startsWith(lang)) || (lang === "ru" ? "ru-RU" : "en-US");

const norm = (s) => s.replace(/\s+/g, " ").trim();

// t("Привет, {0}", name): the string in the current language, {n} filled in.
// Spaces around the key are kept, so t("Мой ID: ") + id still reads right.
function t(key, ...args) {
  const [, lead, body, trail] = /^(\s*)([\s\S]*?)(\s*)$/.exec(key);
  let s = body;
  if (lang === "en") s = EN[norm(body)] ?? body;
  s = s.replace(/\{(\d+)\}/g, (_, i) => args[i]);
  return lead + s + trail;
}

// The page's own texts (HTML), remembered in Russian on the first pass.
let staticTexts = null;
function applyStatic() {
  const cyr = /[А-Яа-яЁё]/;
  if (!staticTexts) {
    staticTexts = [];
    const walk = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    for (let n; (n = walk.nextNode()); ) {
      if (cyr.test(n.data) && !n.parentElement.closest("script, option[value='ru']")) staticTexts.push([n, null, n.data]);
    }
    for (const el of document.body.querySelectorAll("[title], [placeholder], [aria-label]")) {
      for (const a of ["title", "placeholder", "aria-label"]) {
        const v = el.getAttribute(a);
        if (v && cyr.test(v)) staticTexts.push([el, a, v]);
      }
    }
  }
  for (const [node, attr, ru] of staticTexts) {
    if (attr) node.setAttribute(attr, t(ru));
    else node.data = t(ru);
  }
  document.documentElement.lang = lang;
}

function setLang(v) {
  if (v === "ru" || v === "en") localStorage.setItem("lang", v);
  else localStorage.removeItem("lang");
  lang = v === "ru" || v === "en" ? v : systemLang();
  applyStatic();
}

applyStatic();
