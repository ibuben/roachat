<p align="center"><img src="docs/banner.png" alt="Roachat — tenacious like a parasite" width="100%"></p>

# Roachat

Мессенджер без серверов. Подробное ТЗ — в [SPEC.md](SPEC.md).
Текущее состояние: **этап 0 (прототип)**, Windows и Android.

## Структура

```
crates/roachat-core   ядро (Rust): ключи, шифрование, тайники, транспорты, хранилище
crates/roachat-cli    консольный клиент для разработки и тестов (roachat.exe)
apps/desktop          клиент на Tauri 2 (Windows, Android): src-tauri (Rust) + ui (HTML/CSS/JS)
```

## Что уже работает

- ID = открытый ключ Ed25519 в формате `roa1…`.
- Шифрование: статический X25519 → HKDF → XChaCha20-Poly1305, конверты фиксированного размера 1 КиБ.
- Тайники: `HMAC(ключ_пары, эпоха)`, эпоха 10 минут.
- **P2P-сеть Roachat (основной канал, libp2p):** прямые соединения QUIC/TCP, PeerId = ID пользователя; адрес собеседника ищется в BitTorrent mainline DHT (подписанная запись BEP44), в Kademlia сети Roachat и в локальной сети (mDNS); проход через NAT (UPnP, AutoNAT, DCUtR, relay); старт сети через `announce_peer` в mainline DHT; кэш узлов `peers.txt`.
- **«Почтовые» узлы:** если получатель недоступен, конверт оставляется на до 8 соседних узлах Roachat (Kademlia) и хранится до 7 дней; получатель забирает его, когда появляется в сети. Каждый настольный клиент сам служит ящиком для других (`mailbox.db`, до ~50 МБ).
- Запасные каналы: 4 Nostr-relay (хранение до 7 дней, доставка после офлайна) + 3 публичных MQTT-брокера. Конверт уходит во все каналы сразу, получатель отбрасывает дубли.
- Подтверждения доставки, повторная отправка до 24 ч, дедупликация.

**Ограничения прототипа** (закрываются на этапе 1): нет прямой секретности (храповика), хранилище не зашифровано, поиска по ID через визитки ещё нет — контакты добавляются обменом ID вручную.

## Перенос ID на другой компьютер

Кнопка ⚙ в приложении → «Резервная копия и восстановление»:

- **24 слова** — ключ ID в виде слов BIP39. Возвращают ID на любом компьютере, но без контактов и переписки. При первом запуске приложение напоминает их записать и проверяет два случайных слова.
- **Файл резервной копии** (`.rcb`) — ID, контакты и (по желанию) переписка, зашифрованные паролем (Argon2id + XChaCha20-Poly1305).
- **Восстановить профиль** — по словам или из файла; текущий профиль заменяется, приложение перезапускается.

Не запускайте один ID на двух компьютерах одновременно: поддержки нескольких устройств пока нет.

CLI: `roachat words`, `roachat export <файл> [--history]`, `roachat import <файл>`, `roachat restore-words <24 слова>`.

## Сборка и запуск

Нужны Rust (stable) и Visual Studio Build Tools (C++).

```powershell
cargo build --release
.\target\release\roachat-desktop.exe
```

Тесты ядра: `cargo test -p roachat-core`.

### Второй профиль на том же компьютере

```powershell
$env:ROACHAT_DATA="$env:TEMP\roachat-second"; .\target\release\roachat-desktop.exe
```

### Отладка каналов

| Переменная | Действие |
|---|---|
| `ROACHAT_TRANSPORTS=p2p` | включить только перечисленные виды каналов (`p2p`, `nostr`, `mqtt`) |
| `ROACHAT_NO_MDNS=1` | отключить поиск в локальной сети |
| `ROACHAT_NO_MAINLINE=1` | отключить BitTorrent mainline DHT |

При первом запуске Windows спросит разрешение на входящие соединения — его нужно дать, иначе узел не сможет принимать прямые соединения из сети.

### CLI

```powershell
.\target\release\roachat.exe id
.\target\release\roachat.exe add <ID> Алиса
.\target\release\roachat.exe chat Алиса
```

Профиль CLI хранится в `%APPDATA%\Roachat-cli` (можно задать `--data <папка>`), десктопа — в `%APPDATA%\org.roachat.desktop`.

### Установщик

```powershell
cargo install tauri-cli --version "^2" --locked
cd apps\desktop\src-tauri; cargo tauri build
```

## Android

Тот же код (ядро, `src-tauri`, `ui`); на узком экране интерфейс показывает либо список, либо чат.

Нужно: Android SDK с NDK (Android Studio → SDK Manager → NDK), JDK из Android Studio, Node.js и Rust-цели:

```powershell
rustup target add aarch64-linux-android x86_64-linux-android
cd apps\desktop; npm install
. .\scripts\android-env.ps1
```

Сборка:

```powershell
npx tauri android build --apk --target aarch64   # телефон (ARM64)
npx tauri android build --apk --target x86_64    # эмулятор
npx tauri android dev                            # запуск на подключённом устройстве
```

APK: `apps\desktop\src-tauri\gen\android\app\build\outputs\apk\universal\release\`.
Release-сборка пока подписывается отладочным ключом: годится для установки вручную, не для публикации.

Ограничения прототипа на Android:
- приложение работает, пока открыто: фоновой службы и уведомлений ещё нет (пропущенное догоняется через ящики при следующем запуске);
- после восстановления профиля приложение закрывается — откройте его снова.

## Лицензия

[GNU AGPL v3.0](LICENSE) или любая более поздняя версия.
