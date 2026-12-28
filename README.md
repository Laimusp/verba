<div align="center">

<img src="docs/readme/hero.svg" alt="Verba — держишь хоткей, говоришь, текст встаёт в поле" width="100%">

<br>

<img alt="Windows 10 и 11" src="https://img.shields.io/badge/Windows_10_·_11-2c2a26?style=flat-square">
<img alt="Rust" src="https://img.shields.io/badge/Rust-2c2a26?style=flat-square&labelColor=1b1917&logo=rust&logoColor=e5484d">
<img alt="GigaAM-Dev, OpenRouter или ChatGPT" src="https://img.shields.io/badge/GigaAM--Dev_·_OpenRouter_·_ChatGPT-2c2a26?style=flat-square">
<img alt="MIT" src="https://img.shields.io/badge/MIT-2c2a26?style=flat-square">

<br><br>

[Видео](#видео) · [Как работает](#как-работает) · [Установка](#установка) · [Вместо Handy](#вместо-handy) · [Справочник](#справочник)

</div>

<br>

## Видео

<a href="docs/readme/intro.mp4"><img src="docs/readme/intro.avif" alt="Verba за 20 секунд: держишь Ctrl+Space и говоришь, текст встаёт в поле; сеть зависла — запись всё равно дошла; 2 МБ в простое" width="100%"></a>

> *Verba volant, scripta manent* — слова улетают, написанное остаётся.

<br>

## Как работает

<img src="docs/readme/flow.svg" alt="Держишь Ctrl+Space и говоришь → запись 16 кГц без тишины → GigaAM-Dev на видеокарте, OpenRouter или ChatGPT → текст в поле, где был курсор" width="100%">

Три режима распознавания — в окне настроек («Распознавание») и в меню трея:
- **На компьютере** — локальная русская модель **GigaAM-Dev Q8_0** на видеокарте через `transcribe.cpp 0.6.0` (Vulkan). Работает без интернета после скачивания, звук не покидает компьютер, без скрытого отката на CPU или в сеть.
- **Онлайн** — OpenRouter (по ключу) или ChatGPT по входу Codex (по подписке).
- **Гибрид** — основная клавиша диктует локально, отдельная настраиваемая клавиша (по умолчанию не задана) — один раз через облако. При сбое можно явно повторить ту же запись другим движком; без явного выбора локальный звук наружу не уходит.

Поле запоминается при нажатии: ушёл в другое окно, пока говорил, — текст всё равно встанет туда. Прежний буфер обмена возвращается. Запись хранится, пока не распознана: <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>V</kbd> повторит её тем же путём.

<br>

## Если сеть зависла

<img src="docs/readme/net.svg" alt="Первая отправка повисла; через 4 с та же запись ушла по новому соединению и вернулась текстом" width="100%">

<br>

## Память

<img src="docs/readme/mem.svg" alt="В простое: Handy — 286 МБ в 8 процессах, Verba — 2 МБ в одном" width="100%">

<br>

## Хоткеи

<img src="docs/readme/keys.svg" alt="Ctrl+Space — диктовка, Esc — отмена, Ctrl+Alt+P — пауза, Ctrl+Alt+V — вставить последнее" width="100%">

Диктовка — держать, нажал-включил или клик/удержание (короткое нажатие фиксирует запись, долгое — держать). В режиме «Гибрид» можно дополнительно задать отдельную клавишу для разового онлайна.

<br>

## Установка

Нужны Windows 10 или 11 x64, стандартный [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe) и (для сборки из исходников) Rust stable. Для локального распознавания — видеокарта с актуальным драйвером Vulkan.

```powershell
git clone https://github.com/Laimusp/verba.git
cd verba
cargo build --release
.\target\release\verba.exe           # окно настроек: режим, модель, хоткеи; значок в трее
```

> [!TIP]
> **Без облака и подписок:** в окне Verba выбери «Распознавание» → **На компьютере** (или **Гибрид**) и нажми **Скачать**. Verba сама скачает и проверит по SHA-256 движок `transcribe.cpp 0.6.0` (Vulkan, ~17 МБ) и модель `GigaAM-Dev Q8_0` (~255 МБ) в `%LOCALAPPDATA%\Verba\local` — Python или сторонние приложения не нужны.
>
> **Онлайн без ключа OpenRouter:** по подписке ChatGPT — `codex login` в Codex CLI, затем в окне Verba «Распознавание» → **Онлайн** (или **Гибрид**) → **ChatGPT**.

<br>

## Вместо Handy

Verba и Handy ловят один и тот же <kbd>Ctrl</kbd>+<kbd>Space</kbd> — Handy убирается и из автозапуска.

1. Handy → «Настройки» → «Продвинутые» → выключить «Запускать при старте».
2. Выключить его задачу планировщика — в PowerShell от имени администратора:
   ```powershell
   schtasks /change /tn "Handy (admin)" /disable
   ```
3. Закрыть Handy: значок в трее → «Выход».
4. Запустить Verba: откроется окно настроек → «Общее» → включить «Запускать с Windows» → «Да» в окне UAC.

С правами Verba диктует и в окна, запущенные от администратора, — в игры тоже: процессу без прав Windows их клавиши не отдаёт. После входа в Windows Verba стартует сама, сразу в трей.

> [!TIP]
> Настройки — в окне Verba: открывается при запуске и из трея. Команды из справочника — для отладки и скриптов.

<details>
<summary><b>Вернуть Handy</b></summary>

<br>

1. Verba → окно настроек → «Общее» → выключить «Запускать с Windows» («Да» в окне UAC) → «Выйти».
2. В PowerShell от имени администратора: `schtasks /change /tn "Handy (admin)" /enable`
3. Handy → «Продвинутые» → включить «Запускать при старте» и запустить Handy.

</details>

<br>

## Справочник

<details>
<summary><b>Движок и режимы</b></summary>

<br>

- **На компьютере (GigaAM-Dev Q8_0)** — локальное распознавание на выбранной видеокарте Vulkan через `transcribe.cpp 0.6.0` (MIT). Скачивается по кнопке «Скачать» с проверкой контрольных сумм SHA-256 и ABI. Скрытого перехода на CPU или в сеть нет. По умолчанию модель держится в видеопамяти (~314 МиБ VRAM) ради быстрого отклика; доступны ручная выгрузка и выгрузка после простоя (5 / 15 / 30 мин). При отключении локального режима память освобождается сразу после текущей операции.
- **Онлайн: OpenRouter** — по ключу; модель — в окне Verba (список OpenRouter или по имени) или в трее «Распознавание», по умолчанию `openai/gpt-transcribe`.
- **Онлайн: ChatGPT по входу Codex** — по подписке. Verba читает `%USERPROFILE%\.codex\auth.json` (или `%CODEX_HOME%`) и никогда его не пишет: истекающий вход обновляет сам Codex через `codex app-server`. Codex не на PATH — путь в `codex.program`. Адрес распознавания у ChatGPT непубличный: может перестать работать с обновлением Codex.
- **Гибрид** — основная клавиша диктует локально на GigaAM-Dev, отдельная настраиваемая клавиша (по умолчанию не задана) — один раз через выбранный онлайн-движок. При локальном сбое запись остаётся на диске и не уходит наружу сама; её можно явно отправить онлайн из меню трея или окна настроек. При сбое онлайна запись можно повторить локально.
- Смена режима и движка из трея действует со следующей диктовки. При обновлении с прежней версии сохраняются прежний онлайн-движок, ключи и хоткеи.

</details>

<details>
<summary><b>Файлы и секреты</b></summary>

<br>

- Настройки — окно Verba (щелчок по значку в трее); всё сохраняется в `%APPDATA%\Verba\config.json` и действует сразу. Правки файла руками тоже подхватываются на лету.
- Локальный движок и веса — `%LOCALAPPDATA%\Verba\local` (`runtime\0.6.0-vulkan\` и `models\GigaAM-Dev-Q8_0.gguf`); `Verba.exe` остаётся одним переносимым файлом.
- Лог — `%LOCALAPPDATA%\Verba\logs\verba.log`: фазы каждой диктовки, без текста и ключей.
- Ключ OpenRouter и пароль прокси — Windows Credential Manager (`Verba/OpenRouter`, `Verba/Proxy`), не в JSON.
- Прокси — HTTP, HTTPS, SOCKS4 или SOCKS5 в любой записи: окно Verba → «Распознавание» → «Прокси» (вид определится сам, видна задержка) или `verba proxy set "<строка>"`.
- Вставка в запомненное поле — `paste.remember_field` (включена); в играх из `paste.games` текст встаёт, только если фокус на месте. Как это устроено — `docs/focus-restore.md`.

</details>

<details>
<summary><b>Команды</b></summary>

<br>

Обычно не нужны: всё настраивается в окне Verba. Команды — для отладки и скриптов.

| Команда | Что делает |
| :- | :- |
| `verba` | запустить: окно настроек и значок в трее; второй запуск показывает окно первого |
| `verba --tray` | запустить в трей без окна — так стартует автозапуск |
| `verba local install` | скачать и проверить (SHA-256) движок `transcribe.cpp 0.6.0` Vulkan и `GigaAM-Dev Q8_0` |
| `verba local status` · `verba local devices` | состояние локальной установки · список видеокарт Vulkan |
| `verba local check [ФАЙЛ.wav]` | проверить SHA-256, загрузить GigaAM-Dev на Vulkan, прогнать тест и выгрузить |
| `verba key set [КЛЮЧ]` | сохранить ключ OpenRouter; без аргумента — из буфера обмена |
| `verba key check` · `verba key clear` | проверить ключ · удалить |
| `verba proxy set [СТРОКА]` · `verba proxy clear` | сохранить прокси (без аргумента — из буфера обмена) · убрать |
| `verba codex check [ФАЙЛ.wav]` | проверить «ChatGPT по входу Codex»; с файлом — распознать его и показать задержку |

</details>

<details>
<summary><b>Разработка</b></summary>

<br>

```powershell
cargo clippy --all-targets -- -D warnings
cargo test                                    # сеть — на локальном фейковом сервере, не на живых сервисах
```

Обходы ограничений Windows (хук, вставка, буфер обмена, оверлей, автозапуск) — `docs/windows.md`.

**Окно настроек** — [Slint](https://slint.dev) (`ui/settings.slint`, лицензия Slint Royalty-free 2.0), стиль fluent, программная отрисовка: окно создаётся по требованию и освобождается при закрытии. Замер открытия и памяти — `cargo run --release --example slint_probe`. Снимки окна в тёмной и светлой теме без окна на экране — `cargo run --example ui_shots -- <папка>`.

**Знак** — три полосы голоса уходят в текстовый курсор. Он рисуется кодом в `src/icons.rs`: значок трея и иконка `assets/verba.ico`, которую `build.rs` вшивает в exe. Пересобрать иконку после правки знака:

```powershell
$env:VERBA_WRITE_ICON = 1; cargo test --test app_icon; Remove-Item env:VERBA_WRITE_ICON
```

**Картинки README** — Python с fontTools, Chrome и ffmpeg:

```powershell
python docs/readme/src/build-svg.py   # шапка, схемы, хоткеи, знак: текст — контурами Segoe UI Variable
node docs/readme/src/render.mjs       # видео: сцена intro.html кадр за кадром → MP4 и AVIF
```

</details>

<br>

Лицензия — MIT, файл `LICENSE`. Локальный движок [transcribe.cpp](https://github.com/handy-computer/transcribe.cpp) (MIT) и веса [GigaAM-Dev](https://huggingface.co/alesha-pro/GigaAM-Dev-GGUF) (MIT, на базе `ai-sage/GigaAM-v4` MIT) скачиваются пользователем по требованию и в репозиторий не входят.

<p align="center">
  <img src="docs/readme/mark.svg" alt="Verba" width="44">
  <br>
  <sub>verba volant, scripta manent</sub>
</p>
