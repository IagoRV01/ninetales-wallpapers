//! Library browser and playback controls. Software-rendered (no GPU context),
//! thumbnails decoded lazily off the UI thread, state read from small files.

slint::include_modules!();
mod thumbs;

use ninetales_wallpapers::config::{Config, COVERED_CHOICES};
use ninetales_wallpapers::core::{self, Runtime};
use ninetales_wallpapers::i18n::{self, t, tf};
use ninetales_wallpapers::library::{self, Wallpaper, WorkshopStatus};
use ninetales_wallpapers::{install, login, player, proton, steam, util};
use slint::{ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker, SharedString, VecModel};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const SCALINGS: [&str; 3] = ["fill", "fit", "stretch"];
const BACKENDS: [&str; 2] = ["native", "proton"];
const FPS: [u32; 4] = [15, 24, 30, 60];
const FILTERS: [(&str, &str, &str); 6] = [
    ("", "Todos", "\u{e9b0}"),
    ("scene", "Escenas", "\u{e71c}"),
    ("video", "Vídeos", "\u{e02c}"),
    ("web", "Interactivos", "\u{e894}"),
    ("gif", "GIF", "\u{e908}"),
    ("image", "Imágenes", "\u{e3f4}"),
];

fn kind_label(kind: &str) -> String {
    t(match kind {
        "video" => "Vídeo",
        "scene" => "Escena animada",
        "web" => "Interactivo",
        "gif" => "GIF",
        _ => "Imagen",
    })
}

fn source_label(wall: &Wallpaper) -> String {
    match wall.source() {
        "workshop" => "Steam Workshop".into(),
        "bundled" => t("Incluido en Wallpaper Engine"),
        _ => t("Archivo local"),
    }
}

// ---------------------------------------------------------------- grid model

struct CardInfo {
    index: usize,
    title: SharedString,
    kind: SharedString,
    kind_label: SharedString,
    source: SharedString,
    thumb: String,
    video_thumb: bool,
    active: bool,
}

/// Rows of cards for a virtualised list: only visible rows are ever built.
struct Rows {
    cards: RefCell<Vec<CardInfo>>,
    columns: Cell<usize>,
    cache: Rc<thumbs::Cache>,
    notify: ModelNotify,
}

impl Model for Rows {
    type Data = CardRow;

    fn row_count(&self) -> usize {
        self.cards.borrow().len().div_ceil(self.columns.get().max(1))
    }

    fn row_data(&self, row: usize) -> Option<CardRow> {
        let cards = self.cards.borrow();
        let columns = self.columns.get().max(1);
        let start = row * columns;
        if start >= cards.len() {
            return None;
        }
        let items: Vec<Card> = cards[start..(start + columns).min(cards.len())]
            .iter()
            .map(|info| {
                let thumb = self.cache.get(&info.thumb, info.video_thumb);
                Card {
                    index: info.index as i32,
                    title: info.title.clone(),
                    kind: info.kind.clone(),
                    kind_label: info.kind_label.clone(),
                    source: info.source.clone(),
                    has_thumb: thumb.is_some(),
                    thumb: thumb.unwrap_or_default(),
                    active: info.active,
                }
            })
            .collect();
        Some(CardRow { cards: ModelRc::new(VecModel::from(items)) })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

impl Rows {
    fn refresh_thumb(&self, path: &str) {
        let columns = self.columns.get().max(1);
        let rows: Vec<usize> = self.cards.borrow().iter().enumerate().filter(|(_, c)| c.thumb == path).map(|(i, _)| i / columns).collect();
        for row in rows {
            self.notify.row_changed(row);
        }
    }
}

// ---------------------------------------------------------------- state

enum Update {
    Scan(Vec<Wallpaper>, Vec<String>),
    Workshop(WorkshopStatus),
    Thumb(thumbs::Request, Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>),
    Done(&'static str, Result<String, String>),
    Picked(&'static str, Option<PathBuf>),
}

struct Gui {
    window: AppWindow,
    wallpapers: Vec<Wallpaper>,
    query: String,
    kind: String,
    selected: Option<String>,
    rows: Rc<Rows>,
    cache: Rc<thumbs::Cache>,
    queue: Option<Arc<thumbs::Queue>>,
    outputs: Vec<String>,
    config: Config,
    runtime: Runtime,
    usage: Option<(i32, u64, Instant)>,
    avatar: String,
    login_bundle: Option<PathBuf>,
    toast_timer: slint::Timer,
    status_timer: slint::Timer,
    ticks: u64,
}

thread_local! {
    static GUI: RefCell<Option<Rc<RefCell<Gui>>>> = const { RefCell::new(None) };
}

static REFRESH: AtomicBool = AtomicBool::new(false);
static WATCHER: OnceLock<std::thread::Thread> = OnceLock::new();

fn with_gui<R>(f: impl FnOnce(&mut Gui) -> R) -> Option<R> {
    let gui = GUI.with(|g| g.borrow().clone())?;
    let mut gui = gui.try_borrow_mut().ok()?;
    Some(f(&mut gui))
}

/// Deliver a background result to the UI thread.
fn post(update: Update) {
    let _ = slint::invoke_from_event_loop(move || {
        with_gui(|gui| gui.handle(update));
    });
}

fn background(task: &'static str, work: impl FnOnce() -> anyhow::Result<String> + Send + 'static) {
    std::thread::spawn(move || {
        let result = work().map_err(|e| i18n::localize(&e.to_string()));
        post(Update::Done(task, result));
    });
}

fn pick(task: &'static str, title: String, folder: bool, images_only: bool) {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        let path = runtime.ok().and_then(|runtime| {
            runtime.block_on(async move {
                let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
                if images_only {
                    dialog = dialog.add_filter("Image", &["png", "jpg", "jpeg", "webp", "bmp", "gif"]);
                }
                let handle = if folder { dialog.pick_folder().await } else { dialog.pick_file().await };
                handle.map(|h| h.path().to_path_buf())
            })
        });
        post(Update::Picked(task, path));
    });
}

impl Gui {
    fn toast(&mut self, text: &str, error: bool) {
        let w = &self.window;
        w.set_toast_text(text.into());
        w.set_toast_error(error);
        w.set_toast_visible(true);
        let weak = w.as_weak();
        self.toast_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(if error { 9 } else { 5 }), move || {
            if let Some(w) = weak.upgrade() {
                w.set_toast_visible(false);
            }
        });
    }

    fn handle(&mut self, update: Update) {
        match update {
            Update::Scan(walls, errors) => {
                self.window.set_scanning(false);
                if !errors.is_empty() {
                    let _ = std::fs::create_dir_all(util::state_dir());
                    let _ = std::fs::write(util::state_dir().join("biblioteca.log"), errors.join("\n"));
                }
                if walls != self.wallpapers {
                    self.wallpapers = walls;
                    self.cache.forget_pending();
                    self.filter();
                }
                let libraries = library::steam_libraries();
                let missing = core::renderer_path().is_none() || library::find_assets(&self.config, &libraries).is_none();
                self.window.set_notice_text(if missing { t("Para usar escenas, instala el motor y Wallpaper Engine desde Steam.").into() } else { "".into() });
            }
            Update::Workshop(status) => {
                let text = match status.queue.as_str() {
                    "paused" => t("Steam tiene la descarga de Workshop pausada. Reanúdala en Steam; los fondos aparecerán aquí al terminar."),
                    "downloading" => t("Steam está descargando tus fondos de Workshop. Se añadirán automáticamente cuando terminen."),
                    "pending" => t("Hay fondos de Workshop pendientes en Steam. Abre Descargas para comprobar o reanudar la cola."),
                    _ => String::new(),
                };
                self.window.set_banner_text(text.into());
            }
            Update::Thumb(request, buffer) => {
                if request.size == thumbs::LARGE {
                    let current = self.selected_wallpaper().map(|w| w.preview.clone());
                    if current.as_deref() == Some(request.path.as_str()) {
                        if let Some(buffer) = buffer {
                            self.window.set_sel_preview(slint::Image::from_rgba8(buffer));
                            self.window.set_sel_has_preview(true);
                        }
                    }
                } else {
                    self.cache.insert(&request.path, buffer);
                    self.rows.refresh_thumb(&request.path);
                }
            }
            Update::Done(task, result) => {
                match task {
                    "apply" => self.window.set_applying(false),
                    "login" => self.window.set_login_busy(false),
                    _ => {}
                }
                match result {
                    Ok(message) if task == "login" => {
                        let bundle = PathBuf::from(&message);
                        self.window.set_login_command(format!("sudo sh {}", steam::shell_quote(&bundle.join("install.sh").to_string_lossy())).into());
                        self.login_bundle = Some(bundle);
                    }
                    Ok(message) if !message.is_empty() => self.toast(&message, false),
                    Ok(_) => {}
                    Err(error) => self.toast(&error, true),
                }
                self.poll_status(true);
            }
            Update::Picked(task, Some(path)) => self.picked(task, path),
            Update::Picked(_, None) => {}
        }
    }

    fn picked(&mut self, task: &str, path: PathBuf) {
        let text = path.to_string_lossy().into_owned();
        match task {
            "file" | "folder" => {
                let result = Config::update(|c| {
                    let list = if task == "folder" { &mut c.library_paths } else { &mut c.files };
                    if !list.contains(&text) {
                        list.push(text.clone());
                    }
                });
                if let Ok(config) = result {
                    self.config = config;
                    self.window.set_folders(string_model(&self.config.library_paths));
                }
                if task == "file" {
                    self.selected = Some(util::resolve(&path).to_string_lossy().into_owned());
                }
                refresh_library();
            }
            "assets" => {
                let assets = if path.join("assets").is_dir() { path.join("assets") } else { path };
                if let Ok(config) = Config::update(|c| c.assets_dir = Some(assets.to_string_lossy().into_owned())) {
                    self.config = config;
                }
                refresh_library();
            }
            "avatar" => {
                self.avatar = text;
                self.load_avatar();
            }
            _ => {}
        }
    }

    fn filter(&mut self) {
        let query = self.query.to_lowercase();
        let active = self.config.selection.as_ref().map(|s| s.path.clone());
        let visible: Vec<usize> = self
            .wallpapers
            .iter()
            .enumerate()
            .filter(|(_, w)| (self.kind.is_empty() || w.kind == self.kind) && (query.is_empty() || w.title.to_lowercase().contains(&query)))
            .map(|(i, _)| i)
            .collect();
        *self.rows.cards.borrow_mut() = visible
            .iter()
            .map(|&i| {
                let w = &self.wallpapers[i];
                let video_thumb = w.preview.is_empty() && w.kind == "video";
                CardInfo {
                    index: i,
                    title: w.title.as_str().into(),
                    kind: w.kind.as_str().into(),
                    kind_label: kind_label(&w.kind).into(),
                    source: source_label(w).into(),
                    thumb: if video_thumb { w.media.clone() } else { w.preview.clone() },
                    video_thumb,
                    active: active.as_deref() == Some(w.path.as_str()),
                }
            })
            .collect();
        self.rows.notify.reset();
        let filters: Vec<Filter> = FILTERS
            .iter()
            .map(|(key, label, glyph)| Filter {
                key: (*key).into(),
                label: t(label).into(),
                glyph: (*glyph).into(),
                count: self.wallpapers.iter().filter(|w| key.is_empty() || w.kind == *key).count() as i32,
            })
            .filter(|f| f.key.is_empty() || f.count > 0)
            .collect();
        self.window.set_filters(ModelRc::new(VecModel::from(filters)));
        let count = visible.len().to_string();
        self.window.set_count_text(tf(if visible.len() == 1 { "{count} fondo" } else { "{count} fondos" }, &[("count", &count)]).into());
        self.window.set_empty_text(
            if self.window.get_scanning() && self.wallpapers.is_empty() {
                t("Buscando fondos…")
            } else if self.wallpapers.is_empty() {
                t("Añade un archivo o descarga un fondo desde Steam Workshop.")
            } else {
                t("No hay coincidencias.")
            }
            .into(),
        );
        self.show_selection();
    }

    fn selected_wallpaper(&self) -> Option<&Wallpaper> {
        let path = self.selected.as_ref()?;
        self.wallpapers.iter().find(|w| &w.path == path)
    }

    fn show_selection(&mut self) {
        let index = self.selected.as_ref().and_then(|p| self.wallpapers.iter().position(|w| &w.path == p));
        let w = &self.window;
        w.set_selected_index(index.map_or(-1, |i| i as i32));
        let Some(wall) = index.map(|i| self.wallpapers[i].clone()) else {
            w.set_sel_title(t("Elige un fondo").into());
            w.set_sel_meta(t("Selecciona una miniatura de la biblioteca.").into());
            w.set_sel_has_preview(false);
            w.set_sel_kind("".into());
            return;
        };
        w.set_sel_title(wall.title.as_str().into());
        w.set_sel_meta(format!("{} · {}", kind_label(&wall.kind), source_label(&wall)).into());
        w.set_sel_kind(wall.kind.as_str().into());
        w.set_sel_kind_label(kind_label(&wall.kind).into());
        w.set_sel_has_preview(false);
        let preview = if wall.preview.is_empty() && wall.kind == "video" { wall.media.clone() } else { wall.preview.clone() };
        if preview.is_empty() {
            return;
        }
        let request = thumbs::Request { path: preview, video: wall.preview.is_empty(), size: thumbs::LARGE };
        match &self.queue {
            Some(queue) => {
                queue.push(request);
            }
            None => {
                if let Some(buffer) = thumbs::load(&request) {
                    w.set_sel_preview(slint::Image::from_rgba8(buffer));
                    w.set_sel_has_preview(true);
                }
            }
        }
    }

    fn sync_quick_settings(&mut self) {
        let c = self.config.clone();
        let monitors: Vec<String> = ninetales_wallpapers::hypr::monitors().into_iter().map(|m| m.name).collect();
        let mut outputs = vec!["*".to_string()];
        outputs.extend(monitors.iter().cloned());
        let mut labels = vec![t("Todas las pantallas")];
        labels.extend(monitors.iter().cloned());
        if c.output != "*" && !monitors.contains(&c.output) {
            outputs.push(c.output.clone());
            labels.push(tf("{output} (desconectada)", &[("output", &c.output)]));
        }
        let w = &self.window;
        w.set_outputs(string_model(&labels));
        w.set_output_index(outputs.iter().position(|o| o == &c.output).unwrap_or(0) as i32);
        self.outputs = outputs;
        w.set_scaling_index(SCALINGS.iter().position(|s| *s == c.scaling).unwrap_or(0) as i32);
        w.set_backend_index(BACKENDS.iter().position(|s| *s == c.backend).unwrap_or(0) as i32);
        w.set_fps_index(FPS.iter().position(|f| *f == c.fps).unwrap_or(2) as i32);
        w.set_sound(!c.muted);
        w.set_pause_fullscreen(c.pause_fullscreen);
        w.set_pause_covered(c.pause_covered);
        w.set_covered_index(COVERED_CHOICES.iter().position(|t| *t == c.covered_threshold).unwrap_or(0) as i32);
        w.set_pause_battery(c.pause_battery);
        w.set_autostart(c.autostart);
        w.set_renderer_note(
            if c.backend == "native" {
                t("El motor nativo no abre el .exe ni registra horas en Steam.")
            } else {
                t("Con «Iniciar mediante Steam», aplica el fondo aquí para iniciar el motor oficial.")
            }
            .into(),
        );
    }

    fn quick_changed(&mut self) {
        let w = &self.window;
        let output = self.outputs.get(w.get_output_index().max(0) as usize).cloned().unwrap_or_else(|| "*".into());
        let (scaling, backend) = (SCALINGS[w.get_scaling_index().clamp(0, 2) as usize], BACKENDS[w.get_backend_index().clamp(0, 1) as usize]);
        let fps = FPS[w.get_fps_index().clamp(0, 3) as usize];
        let threshold = COVERED_CHOICES[w.get_covered_index().clamp(0, 2) as usize];
        let (sound, fullscreen, covered, battery, autostart) =
            (w.get_sound(), w.get_pause_fullscreen(), w.get_pause_covered(), w.get_pause_battery(), w.get_autostart());
        match Config::update(|c| {
            c.output = output;
            c.scaling = scaling.into();
            c.backend = backend.into();
            c.fps = fps;
            c.muted = !sound;
            c.pause_fullscreen = fullscreen;
            c.pause_covered = covered;
            c.covered_threshold = threshold;
            c.pause_battery = battery;
            c.autostart = autostart;
        }) {
            Ok(config) => self.config = config,
            Err(error) => self.toast(&error.to_string(), true),
        }
        self.sync_quick_settings();
    }

    fn poll_status(&mut self, force: bool) {
        self.ticks += 1;
        let state = core::status();
        let config = Config::load();
        if config != self.config {
            let selection_changed = config.selection.as_ref().map(|s| &s.path) != self.config.selection.as_ref().map(|s| &s.path);
            self.config = config;
            self.sync_quick_settings();
            if selection_changed {
                self.filter();
            }
        }
        if force || state != (Runtime { heartbeat: state.heartbeat, ..self.runtime.clone() }) {
            let phase = state.status.as_str();
            let mut title = t(match phase {
                "activo" => "Reproduciendo",
                "pausado" => "En pausa",
                "cargando" => "Cargando",
                "espera" => "Fondo estático",
                "error" => "No se pudo aplicar",
                _ => "Listo para aplicar",
            });
            match state.launch_source.as_str() {
                "steam" if phase != "detenido" => title.push_str(" · Steam"),
                "native" if phase != "detenido" => title = format!("{title} · {}", t("Nativo")),
                "proton" if phase != "detenido" => title.push_str(" · Proton"),
                _ => {}
            }
            let mut detail = if matches!(phase, "espera" | "detenido") { String::new() } else { i18n::localize(&state.detail) };
            if !state.audio_error.is_empty() {
                detail = format!("{detail}\n{}", i18n::localize(&state.audio_error)).trim().to_string();
            } else if state.auto_muted && !self.config.muted {
                detail = format!("{detail}\n{}", t("Sonido del fondo silenciado: otra aplicación está reproduciendo audio.")).trim().to_string();
            }
            let w = &self.window;
            w.set_state(phase.into());
            w.set_state_title(title.into());
            w.set_state_detail(detail.into());
            w.set_pause_label(if self.config.manual_paused { t("Reanudar") } else { t("Pausar") }.into());
            w.set_can_pause(self.config.selection.is_some());
            self.runtime = state.clone();
        }
        if force || self.ticks % 2 == 0 {
            self.update_usage();
        }
    }

    /// Live memory and CPU of the renderer process tree.
    fn update_usage(&mut self) {
        let pid = self.runtime.renderer_pid;
        if pid <= 1 || !self.runtime.active {
            self.usage = None;
            self.window.set_usage("".into());
            return;
        }
        let tree = util::process_tree(pid);
        let rss: u64 = tree.iter().map(|&p| util::rss_kib(p)).sum();
        let ticks: u64 = tree.iter().map(|&p| util::cpu_ticks(p)).sum();
        let now = Instant::now();
        let cpu = match self.usage {
            Some((previous, before, at)) if previous == pid => {
                let seconds = now.duration_since(at).as_secs_f64().max(0.1);
                Some(ticks.saturating_sub(before) as f64 / util::clock_ticks() as f64 / seconds * 100.0)
            }
            _ => None,
        };
        self.usage = Some((pid, ticks, now));
        let ram = format!("{} MB", rss / 1024);
        let text = match cpu {
            Some(cpu) => tf("Consumo del fondo: {ram} · CPU {cpu} %", &[("ram", &ram), ("cpu", &format!("{cpu:.0}"))]),
            None => tf("Consumo del fondo: {ram}", &[("ram", &ram)]),
        };
        self.window.set_usage(text.into());
    }

    fn open_settings(&mut self, page: i32) {
        let c = Config::load();
        let w = &self.window;
        let languages: Vec<String> = i18n::LANGUAGES.iter().map(|(k, n)| if *k == "auto" { t(n) } else { n.to_string() }).collect();
        w.set_languages(string_model(&languages));
        w.set_language_index(i18n::LANGUAGES.iter().position(|(k, _)| *k == c.language).unwrap_or(0) as i32);
        w.set_s_on_open(c.steam_on_open);
        w.set_s_autostart(c.autostart);
        w.set_s_backend(BACKENDS.iter().position(|b| *b == c.backend).unwrap_or(0) as i32);
        w.set_s_fps(FPS.iter().position(|f| *f == c.fps).unwrap_or(2) as i32);
        w.set_s_scaling(SCALINGS.iter().position(|s| *s == c.scaling).unwrap_or(0) as i32);
        w.set_s_sound(!c.muted);
        w.set_s_auto_mute(c.auto_mute);
        w.set_s_fullscreen(c.pause_fullscreen);
        w.set_s_battery(c.pause_battery);
        w.set_s_covered(c.pause_covered);
        w.set_s_covered_index(COVERED_CHOICES.iter().position(|t| *t == c.covered_threshold).unwrap_or(0) as i32);
        w.set_s_tracking(c.steam_tracking);
        w.set_folders(string_model(&c.library_paths));
        w.set_has_renderer(core::renderer_path().is_some());
        self.avatar = if c.login_avatar.is_empty() { util::home().join(".face").to_string_lossy().into_owned() } else { c.login_avatar.clone() };
        self.load_avatar();
        self.refresh_steam();
        let libraries = library::steam_libraries();
        let report = serde_json::json!({
            "version": core::VERSION,
            "official_renderer": proton::discover(&c, &libraries),
            "native_renderer": core::renderer_path(),
            "ffmpeg": core::ffmpeg(),
            "vaapi_device": player::vaapi_device(),
            "steam_launch_configured": steam::info(&libraries).configured,
            "runtime": core::status(),
        });
        let w = &self.window;
        w.set_diagnostics(serde_json::to_string_pretty(&report).unwrap_or_default().into());
        w.set_settings_page(page);
        w.set_settings_open(true);
    }

    fn refresh_steam(&mut self) {
        let info = steam::info(&library::steam_libraries());
        let w = &self.window;
        w.set_steam_configured(info.configured);
        w.set_steam_status(if info.configured { t("Configurado") } else { t("Pendiente de configurar") }.into());
        w.set_playtime(
            match info.playtime_minutes {
                Some(m) => tf("Tiempo registrado por Steam: {hours} h {minutes} min", &[("hours", &(m / 60).to_string()), ("minutes", &(m % 60).to_string())]),
                None => t("Steam aún no ofrece un tiempo registrado."),
            }
            .into(),
        );
        w.set_launch_option(info.launch_options.into());
    }

    fn load_avatar(&mut self) {
        let w = &self.window;
        w.set_avatar_path(self.avatar.as_str().into());
        match thumbs::image_from_path(Path::new(&self.avatar), (192, 192)) {
            Some(image) => {
                w.set_avatar(image);
                w.set_has_avatar(true);
            }
            None => w.set_has_avatar(false),
        }
    }

    /// Returns true when the window must be rebuilt for a new language.
    fn save_settings(&mut self) -> bool {
        let w = &self.window;
        let language = i18n::LANGUAGES.get(w.get_language_index().max(0) as usize).map(|(k, _)| k.to_string()).unwrap_or_else(|| "auto".into());
        let current = Config::load();
        let mut next = current.clone();
        next.language = language;
        next.steam_on_open = w.get_s_on_open();
        next.autostart = w.get_s_autostart();
        next.backend = BACKENDS[w.get_s_backend().clamp(0, 1) as usize].into();
        next.fps = FPS[w.get_s_fps().clamp(0, 3) as usize];
        next.scaling = SCALINGS[w.get_s_scaling().clamp(0, 2) as usize].into();
        next.muted = !w.get_s_sound();
        next.auto_mute = w.get_s_auto_mute();
        next.pause_fullscreen = w.get_s_fullscreen();
        next.pause_battery = w.get_s_battery();
        next.pause_covered = w.get_s_covered();
        next.covered_threshold = COVERED_CHOICES[w.get_s_covered_index().clamp(0, 2) as usize];
        next.steam_tracking = w.get_s_tracking();
        next.login_avatar = self.avatar.clone();
        let playback_changed = next.backend != current.backend || next.fps != current.fps || next.scaling != current.scaling
            || next.muted != current.muted || next.steam_tracking != current.steam_tracking;
        let steam_ready = next.backend == "proton" && next.steam_tracking && steam::info(&library::steam_libraries()).configured
            && core::status().launch_source != "steam";
        let language_changed = next.language != current.language;
        if let Some(selection) = current.selection.as_ref().filter(|_| playback_changed || steam_ready) {
            let path = PathBuf::from(&selection.path);
            let config = next.clone();
            self.window.set_applying(true);
            background("apply", move || {
                core::apply(&path, move |c| *c = Config { selection: c.selection.clone(), generation: c.generation, ..config })?;
                Ok(String::new())
            });
        } else if let Err(error) = next.save() {
            self.toast(&error.to_string(), true);
            return false;
        }
        self.config = next;
        self.window.set_settings_open(false);
        self.sync_quick_settings();
        language_changed
    }
}

fn string_model(items: &[String]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.iter().map(|s| SharedString::from(s.as_str())).collect::<Vec<_>>()))
}

fn refresh_library() {
    REFRESH.store(true, Ordering::SeqCst);
    if let Some(thread) = WATCHER.get() {
        thread.unpark();
    }
    with_gui(|gui| gui.window.set_scanning(true));
}

/// Cheap signature every five seconds; a full scan only when something changed.
fn start_watcher() {
    let handle = std::thread::spawn(|| {
        let mut signature = None;
        let mut workshop: Option<WorkshopStatus> = None;
        loop {
            let config = Config::load();
            let libraries = library::steam_libraries();
            let current = library::library_signature(&config, &libraries);
            let forced = REFRESH.swap(false, Ordering::SeqCst);
            if forced || signature != Some(current) {
                let scan = library::scan_library(&config, &libraries);
                post(Update::Scan(scan.wallpapers, scan.errors));
                signature = Some(current);
            }
            let status = library::workshop_status(&libraries);
            if workshop.as_ref() != Some(&status) {
                post(Update::Workshop(status.clone()));
                workshop = Some(status);
            }
            std::thread::park_timeout(Duration::from_secs(5));
        }
    });
    let _ = WATCHER.set(handle.thread().clone());
}

fn start_thumbnail_worker(queue: Arc<thumbs::Queue>) {
    std::thread::spawn(move || loop {
        let request = queue.pop();
        let buffer = thumbs::load(&request);
        post(Update::Thumb(request, buffer));
    });
}

fn build_window(rows: Rc<Rows>) -> Result<AppWindow, slint::PlatformError> {
    let window = AppWindow::new()?;
    window.global::<T>().on_tr(|text| t(&text).into());
    window.set_rows(ModelRc::from(rows.clone() as Rc<dyn Model<Data = CardRow>>));
    window.set_version(format!("Ninetales Wallpapers {}", core::VERSION).into());
    window.set_pause_label(t("Pausar").into());

    window.on_columns_changed(move |columns| {
        rows.columns.set(columns.max(1) as usize);
        rows.notify.reset();
    });
    window.on_search_changed(|text| {
        with_gui(|g| {
            g.query = text.to_string();
            g.filter();
        });
    });
    window.on_filter_selected(|key| {
        with_gui(|g| {
            g.kind = key.to_string();
            g.filter();
        });
    });
    window.on_card_clicked(|index| {
        with_gui(|g| {
            g.selected = g.wallpapers.get(index as usize).map(|w| w.path.clone());
            g.show_selection();
        });
    });
    window.on_card_activated(|index| {
        with_gui(|g| {
            g.selected = g.wallpapers.get(index as usize).map(|w| w.path.clone());
            g.show_selection();
        });
        apply_selected();
    });
    window.on_apply(apply_selected);
    window.on_toggle_pause(|| {
        background("pause", || core::toggle_pause().map(|_| String::new()));
    });
    window.on_stop(|| {
        background("stop", || core::stop().map(|_| t("Restaurando el fondo estático…")));
    });
    window.on_refresh(refresh_library);
    window.on_open_steam(|section| {
        if let Err(error) = steam::open_steam(&section) {
            with_gui(|g| g.toast(&i18n::localize(&error.to_string()), true));
        }
    });
    window.on_add_file(|| pick("file", t("Añadir un fondo"), false, false));
    window.on_add_folder(|| pick("folder", t("Añadir carpeta de fondos"), true, false));
    window.on_choose_assets(|| pick("assets", t("Carpeta de Wallpaper Engine"), true, false));
    window.on_choose_avatar(|| pick("avatar", t("Foto de perfil"), false, true));
    window.on_quick_changed(|| {
        with_gui(|g| g.quick_changed());
    });
    window.on_open_settings(|page| {
        with_gui(|g| g.open_settings(page));
    });
    window.on_save_settings(|| {
        if with_gui(|g| g.save_settings()) == Some(true) {
            // Defer: the window cannot be replaced from inside its own callback.
            slint::Timer::single_shot(Duration::from_millis(10), rebuild);
        }
    });
    window.on_copy_launch_option(|| {
        let option = steam::launch_options();
        let copied = util::which("wl-copy")
            .and_then(|program| std::process::Command::new(program).arg(&option).status().ok())
            .is_some_and(|s| s.success());
        with_gui(|g| {
            if copied {
                g.toast(&t("Opción copiada al portapapeles."), false);
            } else {
                g.toast(&t("No se pudo copiar; selecciona el texto y usa Ctrl+C."), true);
            }
        });
    });
    window.on_check_steam(|| {
        with_gui(|g| {
            g.refresh_steam();
            if g.window.get_steam_configured() {
                g.toast(&t("La opción está configurada en Steam. Aplica un fondo con el motor oficial para iniciar la sesión."), false);
            } else {
                g.toast(&t("Steam todavía no ha guardado esta opción. Pégala en sus propiedades y cierra la ventana de propiedades."), true);
            }
        });
    });
    window.on_remove_folder(|index| {
        with_gui(|g| {
            let Some(path) = g.config.library_paths.get(index as usize).cloned() else { return };
            if let Ok(config) = Config::update(|c| c.library_paths.retain(|p| p != &path)) {
                g.window.set_folders(string_model(&config.library_paths));
                g.config = config;
            }
        });
        refresh_library();
    });
    window.on_install_renderer(|| {
        let script = install::tools_dir().join("install-renderer.sh");
        let script = if script.is_file() { script } else { PathBuf::from("install-renderer.sh") };
        if let Err(error) = core::terminal(&t("Instalar motor de Wallpaper Engine"), &["bash", &script.to_string_lossy()], true) {
            with_gui(|g| g.toast(&i18n::localize(&error.to_string()), true));
        }
    });
    window.on_open_logs(|| {
        let _ = std::fs::create_dir_all(util::state_dir());
        if let Err(error) = core::open_uri(&util::file_uri(&util::state_dir())) {
            with_gui(|g| g.toast(&error.to_string(), true));
        }
    });
    window.on_prepare_login(|| {
        let Some((wallpaper, avatar)) = with_gui(|g| {
            g.window.set_login_busy(true);
            (g.selected.clone().or_else(|| g.config.selection.as_ref().map(|s| s.path.clone())), g.avatar.clone())
        }) else {
            return;
        };
        background("login", move || {
            let bundle = login::prepare(wallpaper.as_deref(), Some(&avatar))?;
            Config::update(|c| {
                c.login_avatar = avatar.clone();
                c.login_wallpaper = wallpaper.clone().unwrap_or_default();
            })?;
            Ok(bundle.to_string_lossy().into_owned())
        });
    });
    window.on_login_preview(|| {
        with_gui(|g| {
            let Some(bundle) = g.login_bundle.clone() else { return };
            let result = std::process::Command::new("sddm-greeter")
                .args(["--test-mode", "--theme"])
                .arg(bundle.join("theme"))
                .env_clear()
                .envs(ninetales_wallpapers::desktop::desktop_environment(None))
                .spawn();
            if let Err(error) = result {
                g.toast(&error.to_string(), true);
            }
        });
    });
    window.on_login_apply(|| {
        with_gui(|g| {
            let Some(bundle) = g.login_bundle.clone() else { return };
            let script = bundle.join("install.sh").to_string_lossy().into_owned();
            if let Err(error) = core::terminal(&t("Inicio de sesión"), &["sudo", "sh", &script], true) {
                g.toast(&i18n::localize(&error.to_string()), true);
            }
        });
    });
    window.on_dismiss_toast(|| {
        with_gui(|g| g.window.set_toast_visible(false));
    });
    Ok(window)
}

fn apply_selected() {
    let Some(path) = with_gui(|g| {
        let path = g.selected.clone()?;
        g.window.set_applying(true);
        Some(path)
    })
    .flatten() else {
        return;
    };
    background("apply", move || {
        let wall = core::apply(Path::new(&path), |_| {})?;
        Ok(tf("Preparando {title}…", &[("title", &wall.title)]))
    });
}

fn populate(gui: &mut Gui) {
    gui.window.set_scanning(gui.wallpapers.is_empty());
    gui.sync_quick_settings();
    gui.filter();
    gui.poll_status(true);
}

/// Recreate the window after a language change.
fn rebuild() {
    let Some(rows) = with_gui(|g| g.rows.clone()) else { return };
    i18n::configure(&Config::load().language);
    let Ok(window) = build_window(rows) else { return };
    let old = with_gui(|g| std::mem::replace(&mut g.window, window));
    with_gui(|g| {
        populate(g);
        let _ = g.window.show();
    });
    if let Some(old) = old {
        let _ = old.hide();
    }
    start_status_timer();
}

fn start_status_timer() {
    with_gui(|g| {
        g.status_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
            with_gui(|g| g.poll_status(false));
        });
    });
}

/// Restore the selected wallpaper when the app opens (if enabled).
fn start_wallpaper() {
    let config = Config::load();
    if !config.steam_on_open {
        return;
    }
    std::thread::spawn(move || {
        let mut config = config;
        let libraries = library::steam_libraries();
        if config.selection.is_none() && config.backend == "proton" {
            if let Some(initial) = library::initial_wallpaper(&libraries) {
                if let Ok(saved) = Config::update(|c| c.selection = Some(initial.clone())) {
                    config = saved;
                }
            }
        }
        if config.selection.is_none() {
            return;
        }
        if config.backend == "proton" && config.steam_tracking && !steam::info(&libraries).configured {
            let _ = slint::invoke_from_event_loop(|| {
                with_gui(|g| g.open_settings(3));
            });
            return;
        }
        if let Err(error) = core::ensure_daemon() {
            post(Update::Done("start", Err(i18n::localize(&error.to_string()))));
        }
    });
}

// ---------------------------------------------------------------- screenshots

mod offscreen {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, WindowAdapter};
    use std::rc::Rc;

    pub struct Offscreen(pub Rc<MinimalSoftwareWindow>);

    impl Platform for Offscreen {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    pub fn window() -> Rc<MinimalSoftwareWindow> {
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer)
    }
}

/// Render the UI to a PNG without a display (development and documentation).
fn screenshot(target: &str) -> anyhow::Result<()> {
    use slint::platform::software_renderer::Rgb565Pixel;
    let (width, height) = (1240u32, 800u32);
    let soft = offscreen::window();
    soft.set_size(slint::PhysicalSize::new(width, height));
    slint::platform::set_platform(Box::new(offscreen::Offscreen(soft.clone()))).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let cache = Rc::new(thumbs::Cache::new(None));
    let rows = Rc::new(Rows { cards: RefCell::new(Vec::new()), columns: Cell::new(4), cache: cache.clone(), notify: ModelNotify::default() });
    let window = build_window(rows.clone())?;
    let config = Config::load();
    let scan = library::scan_library(&config, &library::steam_libraries());
    let mut gui = Gui {
        window: window.clone_strong(),
        wallpapers: scan.wallpapers,
        query: String::new(),
        kind: String::new(),
        selected: config.selection.as_ref().map(|s| s.path.clone()),
        rows,
        cache,
        queue: None,
        outputs: vec![],
        config,
        runtime: Runtime::default(),
        usage: None,
        avatar: String::new(),
        login_bundle: None,
        toast_timer: slint::Timer::default(),
        status_timer: slint::Timer::default(),
        ticks: 0,
    };
    populate(&mut gui);
    if let Ok(page) = std::env::var("NW_SCREENSHOT_SETTINGS") {
        gui.open_settings(page.parse().unwrap_or(0));
    }
    window.show()?;
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(200));
        slint::platform::update_timers_and_animations();
        let mut buffer = vec![Rgb565Pixel::default(); (width * height) as usize];
        soft.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, width as usize);
        });
        soft.request_redraw();
        let mut image = image::RgbImage::new(width, height);
        for (pixel, out) in buffer.iter().zip(image.pixels_mut()) {
            let v = pixel.0;
            *out = image::Rgb([((v >> 11) as u8) << 3, (((v >> 5) & 0x3f) as u8) << 2, ((v & 0x1f) as u8) << 3]);
        }
        image.save(target)?;
    }
    Ok(())
}

fn main() {
    let config = Config::load();
    i18n::configure(&config.language);
    if let Ok(target) = std::env::var("NW_SCREENSHOT") {
        if let Err(error) = screenshot(&target) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    // Keep the UI on the CPU: no GL context, no GPU memory for a settings window.
    slint::BackendSelector::new().renderer_name("software".into()).select().ok();
    let _ = slint::set_xdg_app_id(util::APP_ID);
    let queue = Arc::new(thumbs::Queue::default());
    let cache = Rc::new(thumbs::Cache::new(Some(queue.clone())));
    let rows = Rc::new(Rows { cards: RefCell::new(Vec::new()), columns: Cell::new(4), cache: cache.clone(), notify: ModelNotify::default() });
    let window = match build_window(rows.clone()) {
        Ok(window) => window,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    let gui = Rc::new(RefCell::new(Gui {
        window,
        wallpapers: Vec::new(),
        query: String::new(),
        kind: String::new(),
        selected: config.selection.as_ref().map(|s| s.path.clone()),
        rows,
        cache,
        queue: Some(queue.clone()),
        outputs: vec![],
        config,
        runtime: Runtime::default(),
        usage: None,
        avatar: String::new(),
        login_bundle: None,
        toast_timer: slint::Timer::default(),
        status_timer: slint::Timer::default(),
        ticks: 0,
    }));
    GUI.with(|g| *g.borrow_mut() = Some(gui.clone()));
    with_gui(populate);
    start_thumbnail_worker(queue);
    start_watcher();
    start_status_timer();
    start_wallpaper();
    let shown = with_gui(|g| g.window.show());
    if let Some(Err(error)) = shown {
        eprintln!("{error}");
        std::process::exit(1);
    }
    let _ = slint::run_event_loop();
    // Worker threads never finish on their own; playback continues in the supervisor.
    std::process::exit(0);
}
