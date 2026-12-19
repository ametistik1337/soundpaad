# soundpaad

Саундпад на чистом Rust для Linux с интерфейсом на Slint, виртуальным микрофоном PipeWire/PulseAudio, глобальными хоткеями (`evdev`) и встроенным каталогом звуков из нескольких источников.

![Rust](https://img.shields.io/badge/Rust-2024-FD971F?logo=rust)
![UI](https://img.shields.io/badge/UI-Slint-A6E22E)
![Platform](https://img.shields.io/badge/Linux-Wayland%20%7C%20X11-66D9EF)
![License](https://img.shields.io/badge/License-MIT-E6DB74)

---

## Скриншоты

### Библиотека звуков и волновой триммер с прогрессбаром
![Библиотека звуков](assets/tracks.png)

### Онлайн-каталог с фильтрами и источниками
![Онлайн-каталог](assets/catalog.png)

### Настройки аудио и выбор языка (RU / EN / 中文)
![Настройки](assets/settings.png)

---

## Возможности

- **Нативный UI на Slint (Monokai)**: двухколоночная консоль с левым рейлом навигации, адаптивным мини-хедером, 18-сегментным мастер-регулятором громкости и анимированным 5-полосным эквалайзером.
- **Типографика и иконки**: шрифты `Geist` и `Geist Mono`, все иконки строго из одного публичного пака `Material Symbols Rounded`.
- **Локализация RU / EN / 中文**: мгновенное переключение языка без перезапуска, автоопределение по системной локали (`LC_ALL`, `LC_MESSAGES`, `LANG`) и сохранение выбора в `~/.config/soundpaad/lang`.
- **Уведомления (toasts)**: стек плашек в правом нижнем углу с иконкой типа (`info` / `success` / `error`), переносом длинных сообщений, кнопкой закрытия и убывающим нижним прогрессбаром.
- **Виртуальный микрофон PipeWire / PulseAudio**: автоматическое создание `SoundPad_Sink` и `SoundPad_Mic` через `pactl`, кнопка пересоздания и очистка модулей при выходе.
- **Сквозной микрофон (Mic Passthrough)**: подмешивание реального микрофона в `SoundPad_Mic` с выбором входного устройства (`DarkComboBox`) и плавным переключателем.
- **Глобальные хоткеи (`evdev`)**: перехват клавиш на уровне ядра Linux (`/dev/input/event*`) — работает поверх игр и полноэкранных приложений в Wayland и X11. `Del` / `Esc` очищают бинд.
- **Локальная библиотека (`треки`)**:
  - Встроенный **волновой триммер с прогрессбаром** (`WaveformTrimmer`): реальная PCM-волна (RMS + peak через `rodio`), две перетаскиваемые ручки обрезки, живой `playhead` во время воспроизведения и сохранение границ в `~/.config/soundpaad/trims.json` (не изменяет исходный файл). Точный посемпловый срез через `SamplesBuffer` работает на MP3/WAV/OGG/FLAC. Автоматически скрывается на узких окнах (`< 900px`).
  - Поиск с кнопкой очистки, фильтры по источнику (`все`, `локальные`, `из магазина`), фильтр `с биндом`, сортировка (`база`, `а–я`, `я–а`) и живой счетчик.
- **Каталог звуков (`магазин`)**:
  - Источники: `myinstants`, `myinstants ru` и `voicemod` (`tuna-api.voicemod.net` JSON API с прямыми MP3) с автоматической дедупликацией по имени и URL.
  - Автозагрузка трендов при первом открытии, предпрослушивание в один клик и прямое скачивание в библиотеку.
  - Быстрый локальный фильтр, сортировка, фильтр `скрыть скачанные`, кнопка обновления и статус `в библиотеке` для уже скачанных треков.

---

## Стек

- **Язык**: Rust (Edition 2024)
- **GUI**: `slint` (1.9+) + `slint-build`
- **Аудио**: `rodio` (0.23) + `cpal` (0.18, PulseAudio / PipeWire)
- **Хоткеи**: `evdev` (0.13)
- **БД**: `rusqlite` (bundled SQLite 3)
- **Каталог**: `reqwest` + `scraper` + `serde_json`

---

## Установка

### AUR (Arch / CachyOS)

```bash
yay -S soundpaaad-bin
# или
yay -S soundpad-bin
```

### Зависимости для сборки

```bash
sudo pacman -S pipewire-pulse libpulse openssl ttf-material-symbols-variable
```

Рекомендуемые шрифты: `Geist`, `Geist Mono`.

### Сборка из исходников

```bash
git clone https://github.com/ametistik1337/soundpaad.git
cd soundpaad
cargo build --release
sudo install -Dm755 target/release/soundpaad /usr/bin/soundpaad
sudo install -Dm644 com.soundpaad.app.desktop /usr/share/applications/com.soundpaad.app.desktop
sudo install -Dm644 com.soundpaad.app.svg /usr/share/icons/hicolor/scalable/apps/com.soundpaad.app.svg
sudo gtk-update-icon-cache -f -t /usr/share/icons/hicolor
```

---

## Использование

1. Запустите `soundpaad` (или `SoundPad` из меню приложений).
2. В разделе **Настройки** убедитесь, что виртуальный микрофон `SoundPad_Mic` активен.
3. При необходимости выберите реальный микрофон, включите **сквозной микрофон** и **вывод звуков в наушники**.
4. В Discord, OBS, TeamSpeak или игре выберите **SoundPad_Mic** в качестве устройства ввода.
5. Во вкладке **Магазин** выберите источник (`все сайты`, `myinstants`, `myinstants ru`, `voicemod`), прослушайте и скачайте нужные звуки.
6. Назначайте горячие клавиши прямо на карточках треков (управляйте ими во вкладке **Бинды**).

---

## Лицензия

MIT License
