use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::db::models::{Bind, ShopSound, Track};
use crate::ui::{BindItem, I18n, MainWindow, ShopItem, ToastItem, TrackItem};
use crate::AppState;

enum AsyncUiMessage {
    ShopSounds(Vec<ShopSound>),
    ShopError(String),
    TrackDownloaded(String),
    WaveformReady(i64, Vec<f32>),
    Toast(String, i32), // 0 = info, 1 = success, 2 = error
}

struct ToastEntry {
    id: i32,
    message: String,
    kind: i32,
    created_at: Instant,
    duration: Duration,
}

struct Controller {
    state: Arc<Mutex<AppState>>,
    tracks: Vec<Track>,
    binds: Vec<Bind>,
    shop_sounds: Vec<ShopSound>,
    shop_source: i32,
    shop_filter: String,
    shop_sort: i32,
    shop_hide_downloaded: bool,
    shop_initialized: bool,
    active_preview_url: Option<String>,
    tracks_search: String,
    tracks_source_filter: i32,
    tracks_sort: i32,
    tracks_only_bound: bool,
    master_volume: f32,
    input_sources: Vec<String>,
    selected_source: String,
    capturing_track_id: Option<i64>,
    trims: HashMap<i64, (f32, f32)>,
    wave_cache: HashMap<i64, Vec<f32>>,
    wave_pending: std::collections::HashSet<i64>,
    tracks_model: Rc<VecModel<TrackItem>>,
    dragging_trim_track_id: Option<i64>,
    toasts: Vec<ToastEntry>,
    next_toast_id: i32,
    audio_phase: f32,
    last_refresh: Instant,
    async_tx: Sender<AsyncUiMessage>,
    async_rx: Receiver<AsyncUiMessage>,
}

impl Controller {
    fn new(state: Arc<Mutex<AppState>>) -> Self {
        let (async_tx, async_rx) = crossbeam_channel::unbounded();
        Self {
            state,
            tracks: Vec::new(),
            binds: Vec::new(),
            shop_sounds: Vec::new(),
            shop_source: 0,
            shop_filter: String::new(),
            shop_sort: 0,
            shop_hide_downloaded: false,
            shop_initialized: false,
            active_preview_url: None,
            tracks_search: String::new(),
            tracks_source_filter: 0,
            tracks_sort: 0,
            tracks_only_bound: false,
            master_volume: 1.0,
            input_sources: Vec::new(),
            selected_source: String::new(),
            capturing_track_id: None,
            trims: load_trims(),
            wave_cache: HashMap::new(),
            wave_pending: std::collections::HashSet::new(),
            tracks_model: Rc::new(VecModel::default()),
            dragging_trim_track_id: None,
            toasts: Vec::new(),
            next_toast_id: 1,
            audio_phase: 0.0,
            last_refresh: Instant::now(),
            async_tx,
            async_rx,
        }
    }

    fn push_toast(&mut self, msg: impl Into<String>, kind: i32) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        let duration = if kind == 2 {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(3500)
        };
        self.toasts.push(ToastEntry {
            id,
            message: msg.into(),
            kind,
            created_at: Instant::now(),
            duration,
        });
        if self.toasts.len() > 3 {
            self.toasts.remove(0);
        }
    }

    fn refresh_data(&mut self, ui: &MainWindow) {
        let (virtual_mic_active, play_to_speakers, mic_passthrough, server_name, sources) =
            if let Ok(state) = self.state.lock() {
                if let Ok(tracks) = state.db.get_tracks() {
                    self.tracks = tracks;
                }
                if let Ok(binds) = state.db.get_binds() {
                    self.binds = binds;
                }

                let src = state.player.real_mic_source().to_string();
                if !src.is_empty() {
                    self.selected_source = src;
                }

                let server = match state.virtual_mic.server() {
                    crate::audio::virtual_mic::AudioServer::PipeWire => "pipewire",
                    crate::audio::virtual_mic::AudioServer::PulseAudio => "pulseaudio",
                };
                let sources = crate::audio::virtual_mic::VirtualMic::list_sources()
                    .unwrap_or_default();

                (
                    state.virtual_mic.is_active(),
                    state.player.play_to_speakers(),
                    state.player.is_mic_passthrough_active(),
                    server.to_string(),
                    sources,
                )
            } else {
                return;
            };

        self.input_sources = sources;
        let source_models: Vec<SharedString> = self
            .input_sources
            .iter()
            .map(|s| SharedString::from(s.as_str()))
            .collect();
        ui.set_input_sources(ModelRc::new(VecModel::from(source_models)));

        let sel_idx = if !self.selected_source.is_empty() {
            self.input_sources
                .iter()
                .position(|s| s == &self.selected_source)
                .map(|i| i as i32)
                .unwrap_or(-1)
        } else {
            let ui_idx = ui.get_selected_source_index();
            if ui_idx >= 0 && (ui_idx as usize) < self.input_sources.len() {
                self.selected_source = self.input_sources[ui_idx as usize].clone();
                ui_idx
            } else if !self.input_sources.is_empty() {
                self.selected_source = self.input_sources[0].clone();
                0
            } else {
                -1
            }
        };
        ui.set_selected_source_index(sel_idx);

        ui.set_virtual_mic_active(virtual_mic_active);
        ui.set_play_to_speakers(play_to_speakers);
        ui.set_mic_passthrough_enabled(mic_passthrough);
        ui.set_audio_server_name(server_name.into());

        self.sync_tracks_model(ui);
        self.sync_binds_model(ui);

        // Запускаем фоновое декодирование реальной PCM-волны для треков, которых еще нет в кэше
        let missing: Vec<(i64, String)> = self
            .tracks
            .iter()
            .filter_map(|t| {
                let id = t.id?;
                if !self.wave_cache.contains_key(&id) && self.wave_pending.insert(id) {
                    Some((id, t.file_path.clone()))
                } else {
                    None
                }
            })
            .collect();
        if !missing.is_empty() {
            let tx = self.async_tx.clone();
            thread::spawn(move || {
                for (id, path) in missing {
                    if let Ok(wave) = crate::audio::player::decode_waveform(&path, 28) {
                        let _ = tx.send(AsyncUiMessage::WaveformReady(id, wave));
                    }
                }
            });
        }
    }

    fn sync_tracks_model(&self, ui: &MainWindow) {
        // Не трогаем модель, пока пользователь тащит ручку обрезки — иначе сбросится TouchArea
        if self.dragging_trim_track_id.is_some() {
            return;
        }

        let filter = self.tracks_search.trim().to_lowercase();
        let state_guard = self.state.lock().ok();

        let mut items: Vec<TrackItem> = self
            .tracks
            .iter()
            .filter_map(|t| {
                let id = t.id.unwrap_or(0);
                let is_local = t.source.eq_ignore_ascii_case("local");
                if self.tracks_source_filter == 1 && !is_local {
                    return None;
                }
                if self.tracks_source_filter == 2 && is_local {
                    return None;
                }
                if !filter.is_empty() && !t.name.to_lowercase().contains(&filter) {
                    return None;
                }
                let bound = self.binds.iter().find(|b| b.track_id == id);
                if self.tracks_only_bound && bound.is_none() {
                    return None;
                }
                let is_playing = state_guard
                    .as_ref()
                    .map(|s| s.player.is_playing(id))
                    .unwrap_or(false);
                let play_progress = state_guard
                    .as_ref()
                    .map(|s| s.player.play_progress(id))
                    .unwrap_or(0.0);
                let (trim_start, trim_end) = self.trims.get(&id).copied().unwrap_or((0.0, 1.0));
                let wave_vec = self
                    .wave_cache
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| vec![0.18; 28]);
                Some(TrackItem {
                    id: id as i32,
                    name: t.name.clone().into(),
                    path_short: shorten_path(&t.file_path).into(),
                    hotkey: bound
                        .map(|b| format_key(b.keyval, b.modifiers))
                        .unwrap_or_default()
                        .into(),
                    has_hotkey: bound.is_some(),
                    is_playing,
                    play_progress,
                    trim_start,
                    trim_end,
                    wave: ModelRc::new(VecModel::from(wave_vec)),
                })
            })
            .collect();

        if self.tracks_sort == 1 {
            items.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        } else if self.tracks_sort == 2 {
            items.sort_by(|a, b| b.name.to_lowercase().cmp(&a.name.to_lowercase()));
        }

        ui.set_tracks_visible_count(items.len() as i32);
        ui.set_total_tracks_count(self.tracks.len() as i32);

        // Обновляем строки in-place, не пересоздавая VecModel
        let cur_len = self.tracks_model.row_count();
        let new_len = items.len();
        let common = cur_len.min(new_len);
        for i in 0..common {
            self.tracks_model.set_row_data(i, items[i].clone());
        }
        if new_len > cur_len {
            for item in items.into_iter().skip(cur_len) {
                self.tracks_model.push(item);
            }
        } else if cur_len > new_len {
            for _ in new_len..cur_len {
                self.tracks_model.remove(new_len);
            }
        }
    }

    fn sync_binds_model(&self, ui: &MainWindow) {
        let items: Vec<BindItem> = self
            .binds
            .iter()
            .map(|b| {
                let track_name = self
                    .tracks
                    .iter()
                    .find(|t| t.id == Some(b.track_id))
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| "неизвестный трек".to_string());
                BindItem {
                    id: b.id.unwrap_or(0) as i32,
                    track_id: b.track_id as i32,
                    track_name: track_name.into(),
                    hotkey: format_key(b.keyval, b.modifiers).into(),
                }
            })
            .collect();
        ui.set_binds(ModelRc::new(VecModel::from(items)));
    }

    fn sync_shop_model(&self, ui: &MainWindow) {
        let filter = self.shop_filter.trim().to_lowercase();
        let downloaded_names: std::collections::HashSet<String> = self
            .tracks
            .iter()
            .map(|t| t.name.trim().to_lowercase())
            .collect();

        let mut items: Vec<ShopItem> = self
            .shop_sounds
            .iter()
            .filter_map(|s| {
                let name_lower = s.name.trim().to_lowercase();
                if !filter.is_empty() && !name_lower.contains(&filter) {
                    return None;
                }
                let is_downloaded = downloaded_names.contains(&name_lower);
                if self.shop_hide_downloaded && is_downloaded {
                    return None;
                }
                Some(ShopItem {
                    name: s.name.clone().into(),
                    url: s.url.clone().into(),
                    source: s.category.clone().unwrap_or_default().into(),
                    is_previewing: self.active_preview_url.as_deref() == Some(s.url.as_str()),
                    is_downloaded,
                })
            })
            .collect();

        if self.shop_sort == 1 {
            items.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        } else if self.shop_sort == 2 {
            items.sort_by(|a, b| b.name.to_lowercase().cmp(&a.name.to_lowercase()));
        }

        ui.set_shop_visible_count(items.len() as i32);
        ui.set_shop_sounds(ModelRc::new(VecModel::from(items)));
    }

    fn sync_toasts_model(&mut self, ui: &MainWindow) {
        self.toasts.retain(|t| t.created_at.elapsed() < t.duration);
        let items: Vec<ToastItem> = self
            .toasts
            .iter()
            .map(|t| {
                let elapsed = t.created_at.elapsed().as_secs_f32();
                let total = t.duration.as_secs_f32().max(0.1);
                let progress = (1.0 - elapsed / total).clamp(0.0, 1.0);
                ToastItem {
                    id: t.id,
                    message: t.message.clone().into(),
                    kind: t.kind,
                    progress,
                }
            })
            .collect();
        ui.set_toasts(ModelRc::new(VecModel::from(items)));
    }
}

pub fn run(state: Arc<Mutex<AppState>>) -> Result<(), slint::PlatformError> {
    let ui = MainWindow::new()?;
    let ctrl = Rc::new(RefCell::new(Controller::new(state)));

    // Начальное заполнение данными и автоопределение языка
    let initial_lang = load_or_detect_lang();
    ui.global::<I18n>().set_lang(initial_lang);
    {
        let mut c = ctrl.borrow_mut();
        ui.set_tracks(ModelRc::from(Rc::clone(&c.tracks_model)));
        ui.set_master_volume(c.master_volume);
        c.refresh_data(&ui);
        c.sync_shop_model(&ui);
        c.sync_toasts_model(&ui);
    }

    // --- Переключение вкладок ---
    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_tab_changed(move |tab| {
            if let Some(ui) = ui_weak.upgrade() {
                if tab == 0 || tab == 2 || tab == 3 {
                    ctrl.borrow_mut().refresh_data(&ui);
                } else if tab == 1 {
                    let mut c = ctrl.borrow_mut();
                    if !c.shop_initialized {
                        c.shop_initialized = true;
                        let src = c.shop_source;
                        let tx = c.async_tx.clone();
                        ui.set_shop_loading(true);
                        ui.set_shop_error("".into());
                        thread::spawn(move || match fetch_shop_category(src, "trending") {
                            Ok(sounds) => {
                                let _ = tx.send(AsyncUiMessage::ShopSounds(sounds));
                            }
                            Err(e) => {
                                let _ = tx.send(AsyncUiMessage::ShopError(e.to_string()));
                            }
                        });
                    } else {
                        c.sync_shop_model(&ui);
                    }
                }
            }
        });
    }

    // --- Мастер-громкость ---
    {
        let ctrl = Rc::clone(&ctrl);
        ui.on_master_volume_changed(move |vol| {
            let mut c = ctrl.borrow_mut();
            c.master_volume = vol.clamp(0.0, 1.0);
        });
    }

    // --- Стоп все ---
    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_stop_all(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                if let Ok(mut s) = c.state.lock() {
                    s.player.stop_all();
                }
                c.active_preview_url = None;
                c.push_toast("воспроизведение остановлено", 0);
                c.sync_tracks_model(&ui);
                c.sync_shop_model(&ui);
                c.sync_toasts_model(&ui);
            }
        });
    }

    // --- Треки: добавить / поиск / play / stop / delete ---
    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_add_track_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter(
                        "Аудиофайлы (*.mp3, *.wav, *.ogg, *.flac)",
                        &["mp3", "wav", "ogg", "flac"],
                    )
                    .pick_file()
                {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("sound")
                        .to_string();
                    let file_path = path.to_string_lossy().to_string();

                    let mut c = ctrl.borrow_mut();
                    if let Ok(s) = c.state.lock() {
                        let _ = s.db.add_track(&Track {
                            id: None,
                            name: name.clone(),
                            file_path,
                            category_id: None,
                            volume: 1.0,
                            source: "local".to_string(),
                        });
                    }
                    c.push_toast(format!("трек «{}» добавлен", name), 1);
                    c.refresh_data(&ui);
                    c.sync_toasts_model(&ui);
                }
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_tracks_search_changed(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.tracks_search = text.to_string();
                c.sync_tracks_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_tracks_source_filter_changed(move |mode| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.tracks_source_filter = mode;
                c.sync_tracks_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_tracks_sort_changed(move |mode| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.tracks_sort = mode;
                c.sync_tracks_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_tracks_only_bound_toggled(move |only_bound| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.tracks_only_bound = only_bound;
                c.sync_tracks_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_play_track(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let vol = c.master_volume;
                let (trim_s, trim_e) = c.trims.get(&(id as i64)).copied().unwrap_or((0.0, 1.0));
                if let Some(track) = c.tracks.iter().find(|t| t.id == Some(id as i64)) {
                    let path = track.file_path.clone();
                    let play_err = c
                        .state
                        .lock()
                        .ok()
                        .and_then(|mut s| {
                            s.player
                                .play_trimmed(id as i64, &path, vol, trim_s, trim_e)
                                .err()
                        });
                    if let Some(e) = play_err {
                        c.push_toast(format!("ошибка воспроизведения: {}", e), 2);
                    }
                }
                c.sync_tracks_model(&ui);
                c.sync_toasts_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        ui.on_trim_drag_active(move |id, active| {
            let mut c = ctrl.borrow_mut();
            c.dragging_trim_track_id = if active { Some(id as i64) } else { None };
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_trim_track_changed(move |id, start, end| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.dragging_trim_track_id = None;
                let s = start.clamp(0.0, 0.94);
                let e = end.clamp((s + 0.06).min(1.0), 1.0);
                c.trims.insert(id as i64, (s, e));
                save_trims(&c.trims);
                let pct_s = (s * 100.0).round() as i32;
                let pct_e = (e * 100.0).round() as i32;
                c.push_toast(format!("обрезка: {}% – {}%", pct_s, pct_e), 0);
                c.sync_tracks_model(&ui);
                c.sync_toasts_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_stop_track(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                let c = ctrl.borrow();
                if let Ok(mut s) = c.state.lock() {
                    s.player.stop(id as i64);
                }
                c.sync_tracks_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_delete_track(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                if let Ok(s) = c.state.lock() {
                    let _ = s.db.delete_track(id as i64);
                    let _ = s.db.delete_bind_by_track(id as i64);
                }
                c.push_toast("трек удален", 0);
                c.refresh_data(&ui);
                c.sync_toasts_model(&ui);
            }
        });
    }

    // --- Бинды и захват клавиш ---
    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_start_bind_capture(move |track_id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.capturing_track_id = Some(track_id as i64);
                let name = c
                    .tracks
                    .iter()
                    .find(|t| t.id == Some(track_id as i64))
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| "звук".to_string());
                ui.set_capturing_track_name(name.into());
                ui.set_capturing_bind(true);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_cancel_bind_capture(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ctrl.borrow_mut().capturing_track_id = None;
                ui.set_capturing_bind(false);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_key_captured(move |text, ctrl_mod, shift_mod, alt_mod, meta_mod| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let Some(track_id) = c.capturing_track_id.take() else {
                    ui.set_capturing_bind(false);
                    return;
                };
                ui.set_capturing_bind(false);

                let key_str = text.to_string();
                let ch = key_str.chars().next();

                // Escape, Delete, Backspace очищают бинд
                if matches!(ch, Some('\u{001b}') | Some('\u{007f}') | Some('\u{0008}')) {
                    if let Ok(s) = c.state.lock() {
                        let _ = s.db.delete_bind_by_track(track_id);
                    }
                    c.push_toast("бинд очищен", 0);
                    c.refresh_data(&ui);
                    c.sync_toasts_model(&ui);
                    return;
                }

                let keyval = slint_key_to_evdev(&key_str);
                if keyval != 0 {
                    let mut modifiers = 0u32;
                    if ctrl_mod {
                        modifiers |= 1;
                    }
                    if shift_mod {
                        modifiers |= 2;
                    }
                    if alt_mod {
                        modifiers |= 4;
                    }
                    if meta_mod {
                        modifiers |= 8;
                    }
                    if let Ok(s) = c.state.lock() {
                        let _ = s.db.delete_bind_by_track(track_id);
                        let _ = s.db.add_bind(&Bind {
                            id: None,
                            track_id,
                            keyval,
                            modifiers,
                        });
                    }
                    c.push_toast(
                        format!("хоткей {} привязан", format_key(keyval, modifiers)),
                        1,
                    );
                    c.refresh_data(&ui);
                    c.sync_toasts_model(&ui);
                }
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_delete_bind(move |bind_id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                if let Ok(s) = c.state.lock() {
                    let _ = s.db.delete_bind(bind_id as i64);
                }
                c.push_toast("бинд удален", 0);
                c.refresh_data(&ui);
                c.sync_toasts_model(&ui);
            }
        });
    }

    // --- Магазин: myinstants, myinstants ru, voicemod tuna ---
    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_filter_changed(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.shop_filter = text.to_string();
                c.sync_shop_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_sort_changed(move |mode| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.shop_sort = mode;
                c.sync_shop_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_hide_downloaded_toggled(move |hide| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.shop_hide_downloaded = hide;
                c.sync_shop_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_refresh_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let q = ui.get_shop_search().trim().to_string();
                let (src, tx) = {
                    let c = ctrl.borrow();
                    (c.shop_source, c.async_tx.clone())
                };
                ui.set_shop_loading(true);
                ui.set_shop_error("".into());
                thread::spawn(move || {
                    let res = if q.is_empty() {
                        fetch_shop_category(src, "trending")
                    } else {
                        fetch_shop_search(src, &q)
                    };
                    match res {
                        Ok(sounds) => {
                            let _ = tx.send(AsyncUiMessage::ShopSounds(sounds));
                        }
                        Err(e) => {
                            let _ = tx.send(AsyncUiMessage::ShopError(e.to_string()));
                        }
                    }
                });
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_source_changed(move |src| {
            ctrl.borrow_mut().shop_source = src;
            if let Some(ui) = ui_weak.upgrade() {
                let q = ui.get_shop_search().trim().to_string();
                let tx = ctrl.borrow().async_tx.clone();
                ui.set_shop_loading(true);
                ui.set_shop_error("".into());
                thread::spawn(move || {
                    let res = if q.is_empty() {
                        fetch_shop_category(src, "trending")
                    } else {
                        fetch_shop_search(src, &q)
                    };
                    match res {
                        Ok(sounds) => {
                            let _ = tx.send(AsyncUiMessage::ShopSounds(sounds));
                        }
                        Err(e) => {
                            let _ = tx.send(AsyncUiMessage::ShopError(e.to_string()));
                        }
                    }
                });
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_search_submitted(move |query| {
            let q = query.trim().to_string();
            if q.is_empty() {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let src = ctrl.borrow().shop_source;
                ui.set_shop_loading(true);
                ui.set_shop_error("".into());
                let tx = ctrl.borrow().async_tx.clone();
                thread::spawn(move || match fetch_shop_search(src, &q) {
                    Ok(sounds) => {
                        let _ = tx.send(AsyncUiMessage::ShopSounds(sounds));
                    }
                    Err(e) => {
                        let _ = tx.send(AsyncUiMessage::ShopError(e.to_string()));
                    }
                });
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_category_clicked(move |cat| {
            let c_name = cat.to_string();
            if let Some(ui) = ui_weak.upgrade() {
                let src = ctrl.borrow().shop_source;
                ui.set_shop_loading(true);
                ui.set_shop_error("".into());
                let tx = ctrl.borrow().async_tx.clone();
                thread::spawn(move || match fetch_shop_category(src, &c_name) {
                    Ok(sounds) => {
                        let _ = tx.send(AsyncUiMessage::ShopSounds(sounds));
                    }
                    Err(e) => {
                        let _ = tx.send(AsyncUiMessage::ShopError(e.to_string()));
                    }
                });
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_preview_toggle(move |url| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let u = url.to_string();
                if c.active_preview_url.as_deref() == Some(u.as_str()) {
                    if let Ok(mut s) = c.state.lock() {
                        s.player.stop(999999);
                    }
                    c.active_preview_url = None;
                } else {
                    c.active_preview_url = Some(u.clone());
                    let state = Arc::clone(&c.state);
                    let tx = c.async_tx.clone();
                    thread::spawn(move || {
                        match crate::shop::myinstants::MyInstantsClient::new() {
                            Ok(client) => {
                                let direct = if is_direct_audio_url(&u) {
                                    Ok(u.clone())
                                } else {
                                    client.get_sound_mp3_url(&u)
                                };
                                match direct {
                                    Ok(mp3_url) => {
                                        let preview_path = std::env::temp_dir().join("soundpaad_preview.mp3");
                                        if let Err(e) = client.download_sound(&mp3_url, &preview_path) {
                                            let _ = tx.send(AsyncUiMessage::Toast(
                                                format!("ошибка предпрослушивания: {}", e),
                                                2,
                                            ));
                                            return;
                                        }
                                        if let Ok(mut s) = state.lock() {
                                            let _ = s.player.play(
                                                999999,
                                                &preview_path.to_string_lossy(),
                                                0.9,
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        let _ = tx.send(AsyncUiMessage::Toast(
                                            format!("ошибка ссылки превью: {}", e),
                                            2,
                                        ));
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(AsyncUiMessage::Toast(
                                    format!("ошибка клиента превью: {}", e),
                                    2,
                                ));
                            }
                        }
                    });
                }
                c.sync_shop_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_shop_download_clicked(move |name, url| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let sound = ShopSound {
                    name: name.to_string(),
                    url: url.to_string(),
                    category: None,
                };
                c.push_toast(format!("скачивание «{}»...", sound.name), 0);
                c.sync_toasts_model(&ui);
                let state = Arc::clone(&c.state);
                let tx = c.async_tx.clone();
                thread::spawn(move || {
                    download_and_add_sound(sound, state, tx);
                });
            }
        });
    }

    // --- Настройки ---
    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_recreate_virtual_mic(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                if let Ok(mut s) = c.state.lock() {
                    let _ = s.virtual_mic.create();
                    let sink = s.virtual_mic.sink_name().to_string();
                    s.player.set_virtual_mic_sink(&sink);
                }
                c.push_toast("виртуальный микрофон пересоздан", 1);
                c.refresh_data(&ui);
                c.sync_toasts_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_mic_source_selected(move |idx| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                if let Some(src) = c.input_sources.get(idx as usize).cloned() {
                    c.selected_source = src.clone();
                    if let Ok(mut s) = c.state.lock() {
                        s.player.set_real_mic_source(&src);
                    }
                    c.push_toast(format!("выбран микрофон: {}", src), 0);
                    c.sync_toasts_model(&ui);
                }
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_toggle_passthrough(move |enable| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let mut source = c.selected_source.clone();
                if source.is_empty() {
                    let ui_idx = ui.get_selected_source_index();
                    if ui_idx >= 0 {
                        if let Some(s) = c.input_sources.get(ui_idx as usize).cloned() {
                            source = s;
                        }
                    }
                }
                if source.is_empty() {
                    if let Some(first) = c.input_sources.first().cloned() {
                        source = first;
                    }
                }
                c.selected_source = source.clone();

                let mut err_msg = None;
                if let Ok(mut s) = c.state.lock() {
                    if enable {
                        if !source.is_empty() {
                            s.player.set_real_mic_source(&source);
                        }
                        if let Err(e) = s.player.start_mic_passthrough(&source) {
                            err_msg = Some(e.to_string());
                        }
                    } else {
                        s.player.stop_mic_passthrough();
                    }
                }
                if let Some(e) = err_msg {
                    c.push_toast(format!("ошибка микрофона: {}", e), 2);
                }
                c.refresh_data(&ui);
                c.sync_toasts_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_toggle_speakers(move |enable| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                if let Ok(mut s) = c.state.lock() {
                    s.player.set_play_to_speakers(enable);
                }
                c.push_toast(
                    format!("наушники: {}", if enable { "вкл" } else { "выкл" }),
                    0,
                );
                c.sync_toasts_model(&ui);
            }
        });
    }

    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_language_changed(move |lang| {
            save_lang(lang);
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<I18n>().set_lang(lang);
                let mut c = ctrl.borrow_mut();
                let msg = match lang {
                    1 => "language switched to english",
                    2 => "语言已切换为简体中文",
                    _ => "язык переключен на русский",
                };
                c.push_toast(msg, 1);
                c.sync_toasts_model(&ui);
            }
        });
    }

    // --- Закрытие тоста ---
    {
        let ctrl = Rc::clone(&ctrl);
        let ui_weak = ui.as_weak();
        ui.on_dismiss_toast(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.toasts.retain(|t| t.id != id);
                c.sync_toasts_model(&ui);
            }
        });
    }

    // --- Таймер UI (30 FPS для прогрессбаров, эквалайзера и async-сообщений) ---
    let timer = Timer::default();
    let timer_ctrl = Rc::clone(&ctrl);
    let timer_ui = ui.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let Some(ui) = timer_ui.upgrade() else {
            return;
        };
        let mut c = timer_ctrl.borrow_mut();
        c.audio_phase += 0.25;
        ui.set_audio_phase(c.audio_phase);

        // Async-сообщения из фоновых потоков
        let mut changed_shop = false;
        let mut refresh_needed = false;
        let mut tracks_dirty = false;
        while let Ok(msg) = c.async_rx.try_recv() {
            match msg {
                AsyncUiMessage::ShopSounds(sounds) => {
                    c.shop_sounds = sounds;
                    ui.set_shop_loading(false);
                    ui.set_shop_error("".into());
                    changed_shop = true;
                }
                AsyncUiMessage::ShopError(err) => {
                    ui.set_shop_loading(false);
                    ui.set_shop_error(err.into());
                }
                AsyncUiMessage::TrackDownloaded(name) => {
                    c.push_toast(format!("звук «{}» скачан и добавлен", name), 1);
                    refresh_needed = true;
                }
                AsyncUiMessage::WaveformReady(id, wave) => {
                    c.wave_pending.remove(&id);
                    c.wave_cache.insert(id, wave);
                    tracks_dirty = true;
                }
                AsyncUiMessage::Toast(text, kind) => {
                    c.push_toast(text, kind);
                }
            }
        }
        if changed_shop {
            c.sync_shop_model(&ui);
        }
        if refresh_needed {
            c.refresh_data(&ui);
            c.sync_shop_model(&ui);
        } else if tracks_dirty {
            c.sync_tracks_model(&ui);
        }

        // Обновляем тосты (прогрессбар и автоудаление)
        if !c.toasts.is_empty() {
            c.sync_toasts_model(&ui);
        }

        // Плавное обновление прогрессбара на играющих треках (30 FPS только когда что-то играет)
        let any_playing = c.state.lock().ok().map(|s| {
            c.tracks
                .iter()
                .any(|t| t.id.map(|id| s.player.is_playing(id)).unwrap_or(false))
        }).unwrap_or(false);

        if any_playing {
            c.sync_tracks_model(&ui);
            c.last_refresh = Instant::now();
        } else if c.last_refresh.elapsed() > Duration::from_secs(2) {
            c.last_refresh = Instant::now();
            c.sync_tracks_model(&ui);
        }
    });

    ui.run()
}

fn trims_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("soundpaad").join("trims.json"))
}

pub fn load_trims() -> HashMap<i64, (f32, f32)> {
    let Some(path) = trims_config_path() else {
        return HashMap::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_trims(trims: &HashMap<i64, (f32, f32)>) {
    if let Some(path) = trims_config_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string(trims) {
            let _ = std::fs::write(path, json);
        }
    }
}

fn lang_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("soundpaad").join("lang"))
}

fn load_or_detect_lang() -> i32 {
    if let Some(path) = lang_config_path() {
        if let Ok(raw) = std::fs::read_to_string(path) {
            match raw.trim() {
                "ru" | "0" => return 0,
                "en" | "1" => return 1,
                "zh" | "2" => return 2,
                _ => {}
            }
        }
    }

    let env_locale = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default()
        .to_lowercase();

    if env_locale.starts_with("ru") {
        0
    } else if env_locale.starts_with("zh") {
        2
    } else {
        1
    }
}

fn save_lang(lang: i32) {
    if let Some(path) = lang_config_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let code = match lang {
            0 => "ru",
            2 => "zh",
            _ => "en",
        };
        let _ = std::fs::write(path, code);
    }
}

fn shorten_path(path: &str) -> String {
    let p = std::path::Path::new(path);
    let file = p.file_name().and_then(|s| s.to_str()).unwrap_or(path);
    let parent = p
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str());
    match parent {
        Some(dir) => format!("{}/{}", dir, file),
        None => file.to_string(),
    }
}

fn is_direct_audio_url(url: &str) -> bool {
    let lower = url.split('?').next().unwrap_or(url).to_lowercase();
    lower.ends_with(".mp3")
        || lower.ends_with(".wav")
        || lower.ends_with(".ogg")
        || lower.ends_with(".flac")
}

fn dedupe_shop_sounds(items: &mut Vec<ShopSound>) {
    let mut seen_names = std::collections::HashSet::new();
    let mut seen_urls = std::collections::HashSet::new();
    items.retain(|s| {
        let norm = s.name.trim().to_lowercase();
        !norm.is_empty() && seen_names.insert(norm) && seen_urls.insert(s.url.clone())
    });
}

fn fetch_shop_search(source: i32, query: &str) -> anyhow::Result<Vec<ShopSound>> {
    let mut results = Vec::new();
    let mut last_err = None;

    if source == 0 || source == 1 || source == 2 {
        match crate::shop::myinstants::MyInstantsClient::new().and_then(|c| c.search(query)) {
            Ok(mut items) => {
                let tag = if source == 2 { "myinstants ru" } else { "myinstants" };
                for it in &mut items {
                    it.category = Some(tag.to_string());
                }
                results.extend(items);
            }
            Err(e) => last_err = Some(e),
        }
    }

    if source == 0 || source == 3 {
        match crate::shop::tuna::TunaClient::new().and_then(|c| c.search(query, 36)) {
            Ok(mut items) => {
                for it in &mut items {
                    it.category = Some("voicemod".to_string());
                }
                results.extend(items);
            }
            Err(e) => last_err = Some(e),
        }
    }

    dedupe_shop_sounds(&mut results);

    if results.is_empty() {
        if let Some(err) = last_err {
            return Err(err);
        }
    }
    Ok(results)
}

fn fetch_shop_category(source: i32, cat: &str) -> anyhow::Result<Vec<ShopSound>> {
    let mut results = Vec::new();
    let mut last_err = None;

    if source == 0 || source == 1 {
        let path = match cat {
            "memes" => "/en/categories/memes/",
            "games" => "/en/categories/games/",
            "anime" => "/en/categories/anime%20&%20manga/",
            _ => "/en/index/us/",
        };
        match crate::shop::myinstants::MyInstantsClient::new().and_then(|c| c.get_sounds(path)) {
            Ok(mut items) => {
                for it in &mut items {
                    it.category = Some("myinstants".to_string());
                }
                results.extend(items);
            }
            Err(e) => last_err = Some(e),
        }
    }

    if source == 2 {
        let path = match cat {
            "memes" => "/en/categories/memes/ru/",
            "games" => "/en/categories/games/ru/",
            "anime" => "/en/categories/anime%20&%20manga/ru/",
            _ => "/en/index/ru/",
        };
        match crate::shop::myinstants::MyInstantsClient::new().and_then(|c| c.get_sounds(path)) {
            Ok(mut items) => {
                for it in &mut items {
                    it.category = Some("myinstants ru".to_string());
                }
                results.extend(items);
            }
            Err(e) => last_err = Some(e),
        }
    }

    if source == 0 || source == 3 {
        let query = match cat {
            "memes" => "bruh vine boom",
            "games" => "game sound effect",
            "anime" => "anime sound effect",
            _ => "sound effect",
        };
        match crate::shop::tuna::TunaClient::new().and_then(|c| c.search(query, 36)) {
            Ok(mut items) => {
                for it in &mut items {
                    it.category = Some("voicemod".to_string());
                }
                results.extend(items);
            }
            Err(e) => last_err = Some(e),
        }
    }

    dedupe_shop_sounds(&mut results);

    if results.is_empty() {
        if let Some(err) = last_err {
            return Err(err);
        }
    }
    Ok(results)
}

fn download_and_add_sound(
    sound: ShopSound,
    state: Arc<Mutex<AppState>>,
    tx: Sender<AsyncUiMessage>,
) {
    let client = match crate::shop::myinstants::MyInstantsClient::new() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(AsyncUiMessage::Toast(format!("ошибка клиента: {}", e), 2));
            return;
        }
    };

    // Если ссылка уже ведет напрямую на аудиофайл — не парсим ее как HTML
    let audio_url = if is_direct_audio_url(&sound.url) {
        sound.url.clone()
    } else {
        match client.get_sound_mp3_url(&sound.url) {
            Ok(u) => u,
            Err(e) => {
                let _ = tx.send(AsyncUiMessage::Toast(format!("ошибка ссылки: {}", e), 2));
                return;
            }
        }
    };

    let sounds_dir = dirs::data_local_dir()
        .or_else(dirs::data_dir)
        .map(|d| d.join("soundpaad").join("sounds"))
        .unwrap_or_else(|| PathBuf::from("/tmp/soundpaad_sounds"));
    let _ = std::fs::create_dir_all(&sounds_dir);

    let ext = audio_url
        .split('?')
        .next()
        .and_then(|u| u.rsplit('.').next())
        .filter(|e| matches!(*e, "mp3" | "wav" | "ogg" | "flac"))
        .unwrap_or("mp3");

    let clean_name: String = sound
        .name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let trimmed = clean_name.trim();
    let file_name = if trimmed.is_empty() {
        format!(
            "sound_{}.{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
            ext
        )
    } else {
        format!("{}.{}", trimmed, ext)
    };
    let dest_path = sounds_dir.join(&file_name);

    if let Err(e) = client.download_sound(&audio_url, &dest_path) {
        let _ = tx.send(AsyncUiMessage::Toast(format!("ошибка загрузки: {}", e), 2));
        return;
    }

    if let Ok(state) = state.lock() {
        let _ = state.db.add_track(&Track {
            id: None,
            name: sound.name.clone(),
            file_path: dest_path.to_string_lossy().to_string(),
            category_id: None,
            volume: 1.0,
            source: sound.category.unwrap_or_else(|| "shop".to_string()),
        });
    }

    let _ = tx.send(AsyncUiMessage::TrackDownloaded(sound.name));
}

fn slint_key_to_evdev(text: &str) -> u32 {
    let Some(ch) = text.chars().next() else {
        return 0;
    };
    match ch.to_ascii_lowercase() {
        '1' => 2,
        '2' => 3,
        '3' => 4,
        '4' => 5,
        '5' => 6,
        '6' => 7,
        '7' => 8,
        '8' => 9,
        '9' => 10,
        '0' => 11,
        '-' => 12,
        '=' => 13,
        '\t' => 15,
        'q' => 16,
        'w' => 17,
        'e' => 18,
        'r' => 19,
        't' => 20,
        'y' => 21,
        'u' => 22,
        'i' => 23,
        'o' => 24,
        'p' => 25,
        '[' => 26,
        ']' => 27,
        '\n' | '\r' => 28,
        'a' => 30,
        's' => 31,
        'd' => 32,
        'f' => 33,
        'g' => 34,
        'h' => 35,
        'j' => 36,
        'k' => 37,
        'l' => 38,
        ';' => 39,
        '\'' => 40,
        '`' => 41,
        '\\' => 43,
        'z' => 44,
        'x' => 45,
        'c' => 46,
        'v' => 47,
        'b' => 48,
        'n' => 49,
        'm' => 50,
        ',' => 51,
        '.' => 52,
        '/' => 53,
        ' ' => 57,
        '\u{f704}' => 59, // F1
        '\u{f705}' => 60, // F2
        '\u{f706}' => 61, // F3
        '\u{f707}' => 62, // F4
        '\u{f708}' => 63, // F5
        '\u{f709}' => 64, // F6
        '\u{f70a}' => 65, // F7
        '\u{f70b}' => 66, // F8
        '\u{f70c}' => 67, // F9
        '\u{f70d}' => 68, // F10
        '\u{f70e}' => 87, // F11
        '\u{f70f}' => 88, // F12
        _ => 0,
    }
}

pub fn format_key(keyval: u32, modifiers: u32) -> String {
    let mut parts = Vec::new();
    if modifiers & 1 != 0 {
        parts.push("ctrl".to_string());
    }
    if modifiers & 2 != 0 {
        parts.push("shift".to_string());
    }
    if modifiers & 4 != 0 {
        parts.push("alt".to_string());
    }
    if modifiers & 8 != 0 {
        parts.push("super".to_string());
    }

    let key_name = match keyval {
        1 => "esc".to_string(),
        2 => "1".to_string(),
        3 => "2".to_string(),
        4 => "3".to_string(),
        5 => "4".to_string(),
        6 => "5".to_string(),
        7 => "6".to_string(),
        8 => "7".to_string(),
        9 => "8".to_string(),
        10 => "9".to_string(),
        11 => "0".to_string(),
        12 => "-".to_string(),
        13 => "=".to_string(),
        14 => "backspace".to_string(),
        15 => "tab".to_string(),
        16 => "q".to_string(),
        17 => "w".to_string(),
        18 => "e".to_string(),
        19 => "r".to_string(),
        20 => "t".to_string(),
        21 => "y".to_string(),
        22 => "u".to_string(),
        23 => "i".to_string(),
        24 => "o".to_string(),
        25 => "p".to_string(),
        26 => "[".to_string(),
        27 => "]".to_string(),
        28 => "enter".to_string(),
        30 => "a".to_string(),
        31 => "s".to_string(),
        32 => "d".to_string(),
        33 => "f".to_string(),
        34 => "g".to_string(),
        35 => "h".to_string(),
        36 => "j".to_string(),
        37 => "k".to_string(),
        38 => "l".to_string(),
        39 => ";".to_string(),
        40 => "'".to_string(),
        41 => "`".to_string(),
        43 => "\\".to_string(),
        44 => "z".to_string(),
        45 => "x".to_string(),
        46 => "c".to_string(),
        47 => "v".to_string(),
        48 => "b".to_string(),
        49 => "n".to_string(),
        50 => "m".to_string(),
        51 => ",".to_string(),
        52 => ".".to_string(),
        53 => "/".to_string(),
        55 => "kp_*".to_string(),
        57 => "space".to_string(),
        58 => "caps".to_string(),
        59 => "f1".to_string(),
        60 => "f2".to_string(),
        61 => "f3".to_string(),
        62 => "f4".to_string(),
        63 => "f5".to_string(),
        64 => "f6".to_string(),
        65 => "f7".to_string(),
        66 => "f8".to_string(),
        67 => "f9".to_string(),
        68 => "f10".to_string(),
        69 => "numlock".to_string(),
        70 => "scroll".to_string(),
        71 => "kp_7".to_string(),
        72 => "kp_8".to_string(),
        73 => "kp_9".to_string(),
        74 => "kp_-".to_string(),
        75 => "kp_4".to_string(),
        76 => "kp_5".to_string(),
        77 => "kp_6".to_string(),
        78 => "kp_+".to_string(),
        79 => "kp_1".to_string(),
        80 => "kp_2".to_string(),
        81 => "kp_3".to_string(),
        82 => "kp_0".to_string(),
        83 => "kp_.".to_string(),
        87 => "f11".to_string(),
        88 => "f12".to_string(),
        96 => "kp_enter".to_string(),
        98 => "kp_/".to_string(),
        102 => "home".to_string(),
        103 => "up".to_string(),
        104 => "pageup".to_string(),
        105 => "left".to_string(),
        106 => "right".to_string(),
        107 => "end".to_string(),
        108 => "down".to_string(),
        109 => "pagedown".to_string(),
        110 => "ins".to_string(),
        111 => "del".to_string(),
        119 => "pause".to_string(),
        other => {
            let key = evdev::KeyCode::new(other as u16);
            let s = format!("{:?}", key);
            s.strip_prefix("KEY_").unwrap_or(&s).to_lowercase()
        }
    };

    parts.push(key_name);
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_key_numpad_and_modifiers() {
        assert_eq!(format_key(96, 0), "kp_enter");
        assert_eq!(format_key(96, 1), "ctrl+kp_enter");
        assert_eq!(format_key(82, 0), "kp_0");
        assert_eq!(format_key(111, 0), "del");
        assert_eq!(format_key(1, 0), "esc");
        assert_eq!(format_key(30, 2), "shift+a");
        assert_eq!(format_key(59, 4), "alt+f1");
    }
}
