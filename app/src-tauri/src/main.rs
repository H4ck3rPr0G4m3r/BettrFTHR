//! BettrFTHR desktop app: library, settings, tray, and supervision of the capture engine.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard;
mod editor;
mod engine;
mod games;
mod library;
mod settings;
mod sound;
mod storage;

use engine::Engine;
use parking_lot::Mutex;
use serde_json::{Value, json};
use settings::{BufferMode, Settings};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Listener, Manager, State, WindowEvent};

struct Paths {
    settings: PathBuf,
    engine_config: PathBuf,
    thumbs: PathBuf,
    /// Short-lived Discord exports and export job files.
    exports: PathBuf,
}

struct AppState {
    paths: Paths,
    settings: Mutex<Settings>,
    engine: Engine,
    game: Mutex<Option<games::Game>>,
    game_names: Mutex<games::GameNames>,
    detection_on: Arc<AtomicBool>,
    storage: storage::Storage,
}

impl AppState {
    fn wants_engine(&self) -> bool {
        let s = self.settings.lock();
        s.buffer_mode == BufferMode::Always || self.game.lock().is_some()
    }
}

type Res<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Development builds (run from cargo's `target` folder) never register themselves to start
/// with Windows; only an installed copy does.
fn is_dev_build() -> bool {
    std::env::current_exe()
        .map(|p| p.components().any(|c| c.as_os_str().eq_ignore_ascii_case("target")))
        .unwrap_or(true)
}

fn apply_autostart(app: &AppHandle, enabled: bool) {
    use tauri_plugin_autostart::ManagerExt;
    if is_dev_build() {
        return;
    }
    let launcher = app.autolaunch();
    let res = if enabled { launcher.enable() } else { launcher.disable() };
    if let Err(e) = res {
        tracing::warn!("autostart: {e}");
    }
}

fn write_engine_config(path: &Path, s: &Settings) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(&s.engine_config())?)?;
    Ok(())
}

fn allow_media(app: &AppHandle, s: &Settings, thumbs: &Path) {
    let _ = std::fs::create_dir_all(&s.out_dir);
    let scope = app.asset_protocol_scope();
    if let Err(e) = scope.allow_directory(&s.out_dir, true) {
        tracing::warn!("asset scope: {e}");
    }
    let _ = scope.allow_directory(thumbs, false);
}

// ---------------------------------------------------------------------------------------
// Commands

#[tauri::command]
fn get_settings(state: State<AppState>) -> Settings {
    state.settings.lock().clone()
}

#[tauri::command]
fn set_settings(app: AppHandle, state: State<AppState>, settings: Settings) -> Res<Settings> {
    let new = settings.sanitized();
    new.save(&state.paths.settings).map_err(err)?;
    let restart = {
        let mut cur = state.settings.lock();
        let restart = cur.engine_differs(&new);
        *cur = new.clone();
        restart
    };
    state.detection_on.store(new.game_detection, Ordering::Relaxed);
    allow_media(&app, &new, &state.paths.thumbs);
    apply_autostart(&app, new.start_with_windows);
    if restart {
        write_engine_config(&state.paths.engine_config, &new).map_err(err)?;
        state.engine.restart();
    }
    state.engine.set_wanted(state.wants_engine());
    state.storage.kick();
    Ok(new)
}

#[tauri::command]
fn engine_state(state: State<AppState>) -> engine::EngineState {
    state.engine.state()
}

#[tauri::command]
fn engine_command(state: State<AppState>, cmd: Value) -> Res<()> {
    state.engine.send(cmd)
}

#[tauri::command]
fn restart_engine(state: State<AppState>) {
    state.engine.restart();
}

#[tauri::command]
fn current_game(state: State<AppState>) -> Option<games::Game> {
    state.game.lock().clone()
}

#[tauri::command]
async fn list_clips(state: State<'_, AppState>) -> Res<Vec<library::Clip>> {
    let root = state.settings.lock().out_dir.clone();
    let thumbs = state.paths.thumbs.clone();
    tauri::async_runtime::spawn_blocking(move || library::scan(&root, &thumbs))
        .await
        .map_err(err)
}

#[tauri::command]
async fn merge_game_folders(state: State<'_, AppState>, game: String) -> Res<usize> {
    if state.engine.state().recording.is_some() {
        return Err("Finish recording before merging folders.".into());
    }
    if state.storage.status().busy.is_some() {
        return Err("Wait for clip compression to finish before merging folders.".into());
    }
    let root = state.settings.lock().out_dir.clone();
    tauri::async_runtime::spawn_blocking(move || library::merge_game_folders(&root, &game))
        .await
        .map_err(err)?
        .map_err(err)
}

#[tauri::command]
fn store_thumb(state: State<AppState>, path: PathBuf, jpeg: Vec<u8>, duration: f64) -> Res<PathBuf> {
    library::store_thumb(&path, &state.paths.thumbs, &jpeg, duration).map_err(err)
}

#[tauri::command]
fn rename_clip(state: State<AppState>, path: PathBuf, title: String) -> Res<PathBuf> {
    let root = state.settings.lock().out_dir.clone();
    library::ensure_inside(&root, &path).map_err(err)?;
    library::rename(&path, &title).map_err(err)
}

#[tauri::command]
fn storage_status(state: State<AppState>) -> storage::Status {
    state.storage.status()
}

/// "Check now": runs a pass right away (it still only acts above the limit).
#[tauri::command]
fn storage_run(state: State<AppState>) {
    state.storage.kick();
}

#[tauri::command]
fn delete_clips(state: State<AppState>, paths: Vec<PathBuf>) -> Res<()> {
    let root = state.settings.lock().out_dir.clone();
    for p in &paths {
        library::ensure_inside(&root, p).map_err(err)?;
    }
    library::recycle(&paths).map_err(err)
}

/// Opens the clip folder in Explorer (done here: the JS opener API needs a path scope).
#[tauri::command]
fn open_clip_folder(app: AppHandle, state: State<AppState>) -> Res<()> {
    use tauri_plugin_opener::OpenerExt;
    let dir = state.settings.lock().out_dir.clone();
    std::fs::create_dir_all(&dir).map_err(err)?;
    app.opener().open_path(dir.to_string_lossy(), None::<&str>).map_err(err)
}

/// Plays a save sound so it can be picked in Settings.
#[tauri::command]
fn preview_sound(style: sound::Style, volume: f32) {
    sound::play(sound::Cue::Saved, style, volume);
}

/// The folder with engine.log (for bug reports).
#[tauri::command]
fn open_logs(app: AppHandle) -> Res<()> {
    use tauri_plugin_opener::OpenerExt;
    let dir = app.path().app_local_data_dir().map_err(err)?;
    app.opener().open_path(dir.to_string_lossy(), None::<&str>).map_err(err)
}

#[tauri::command]
fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn reveal_clip(app: AppHandle, state: State<AppState>, path: PathBuf) -> Res<()> {
    use tauri_plugin_opener::OpenerExt;
    let root = state.settings.lock().out_dir.clone();
    library::ensure_inside(&root, &path).map_err(err)?;
    app.opener().reveal_item_in_dir(&path).map_err(err)
}

#[tauri::command]
fn copy_clip(path: PathBuf) -> Res<()> {
    clipboard::copy_file(&path).map_err(err)
}

/// Duration, keyframes and per-source waveforms for the editor (cached per file version).
#[tauri::command]
async fn probe_clip(state: State<'_, AppState>, path: PathBuf) -> Res<Value> {
    let root = state.settings.lock().out_dir.clone();
    library::ensure_inside(&root, &path).map_err(err)?;
    let cache = library::cache_path(&path, &state.paths.thumbs, "probe.json");
    tauri::async_runtime::spawn_blocking(move || editor::probe(&path, cache))
        .await
        .map_err(err)?
}

#[derive(serde::Deserialize)]
struct ExportRequest {
    input: PathBuf,
    start: f64,
    end: f64,
    sources: Vec<editor::SourceEdit>,
    /// "library": a new clip next to the original (keeps per-source tracks);
    /// "discord": a temporary file without extra tracks, put on the clipboard.
    target: String,
}

#[tauri::command]
async fn export_clip(app: AppHandle, state: State<'_, AppState>, req: ExportRequest) -> Res<Value> {
    let root = state.settings.lock().out_dir.clone();
    library::ensure_inside(&root, &req.input).map_err(err)?;
    let discord = req.target == "discord";
    let output = if discord {
        let name = req.input.file_name().ok_or("bad clip path")?;
        let out = state.paths.exports.join(name);
        let _ = std::fs::remove_file(&out);
        out
    } else {
        library::edit_path(&req.input)
    };
    let job = editor::ExportJob {
        input: req.input,
        output: output.clone(),
        start: req.start,
        end: req.end,
        sources: req.sources,
        keep_sources: !discord,
        compressed: false,
        // Decimal MB, a little under Discord's MiB limits, to stay on the safe side.
        fit_bytes: discord.then(|| state.settings.lock().discord_limit_mb as u64 * 1_000_000),
    };
    // Unique per export: concurrent exports must not overwrite each other's job file.
    static JOB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let job_file = state
        .paths
        .exports
        .join(format!("job-{}-{seq}.json", std::process::id()));
    let h = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        editor::export(&job, &job_file, |p| {
            let _ = h.emit("export-progress", p);
        })
    })
    .await
    .map_err(err)??;
    if discord {
        clipboard::copy_file(&output).map_err(err)?;
    }
    Ok(result)
}

/// Audio endpoints for the source picker. Asks the engine binary directly so it works even
/// while the engine is idle.
#[tauri::command]
async fn list_audio_devices() -> Res<Vec<Value>> {
    let exe = engine::find_exe().ok_or("bettr-engine.exe not found")?;
    tauri::async_runtime::spawn_blocking(move || {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new(exe)
            .arg("--list-audio")
            .creation_flags(0x0800_0000)
            .output()
            .map_err(err)?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect())
    })
    .await
    .map_err(err)?
}

// ---------------------------------------------------------------------------------------

/// Opens the main window, creating its webview if needed. While the app sits in the tray the
/// window doesn't exist at all: a hidden WebView2 still costs ~200 MB across its processes and
/// keeps rendering the 1 Hz engine status, so it is destroyed on close and rebuilt here.
fn show_main(app: &AppHandle) {
    let w = match app.get_webview_window("main") {
        Some(w) => w,
        None => {
            let Some(cfg) = app.config().app.windows.iter().find(|w| w.label == "main") else {
                return;
            };
            match tauri::WebviewWindowBuilder::from_config(app, cfg).and_then(|b| b.build()) {
                Ok(w) => w,
                Err(e) => {
                    tracing::error!("create main window: {e}");
                    return;
                }
            }
        }
    };
    let _ = w.unminimize();
    let _ = w.show();
    let _ = w.set_focus();
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Open BettrFTHR", true, None::<&str>)?;
    let save = MenuItem::with_id(app, "save", "Save clip", true, None::<&str>)?;
    let record = MenuItem::with_id(app, "record", "Start / stop recording", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&show, &save, &record, &sep, &quit])?;
    TrayIconBuilder::with_id("tray")
        .icon(app.default_window_icon().cloned().expect("window icon"))
        .tooltip("BettrFTHR")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| {
            let state = app.state::<AppState>();
            match ev.id.as_ref() {
                "show" => show_main(app),
                "save" => {
                    let _ = state.engine.send(json!({"cmd": "save"}));
                }
                "record" => {
                    let _ = state.engine.send(json!({"cmd": "record_toggle"}));
                }
                "quit" => {
                    state.engine.shutdown();
                    app.exit(0);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let config_dir = app.path().app_config_dir()?;
            let data_dir = app.path().app_local_data_dir()?;
            std::fs::create_dir_all(&config_dir)?;
            std::fs::create_dir_all(&data_dir)?;
            let paths = Paths {
                settings: config_dir.join("settings.json"),
                engine_config: config_dir.join("engine.json"),
                thumbs: data_dir.join("thumbs"),
                exports: data_dir.join("exports"),
            };
            let _ = std::fs::create_dir_all(&paths.exports);
            editor::clean_exports(&paths.exports);
            let settings = Settings::load(&paths.settings);
            if !paths.settings.exists() {
                let _ = settings.save(&paths.settings);
            }
            write_engine_config(&paths.engine_config, &settings)?;
            allow_media(&handle, &settings, &paths.thumbs);

            let want = settings.buffer_mode == BufferMode::Always;
            let engine = Engine::start(
                handle.clone(),
                engine::find_exe(),
                paths.engine_config.clone(),
                data_dir.join("engine.log"),
                want,
            );
            let detection_on = Arc::new(AtomicBool::new(settings.game_detection));
            app.manage(AppState {
                paths,
                settings: Mutex::new(settings),
                engine,
                game: Mutex::new(None),
                game_names: Mutex::new(games::GameNames::load(data_dir.join("game-names.json"))),
                detection_on: detection_on.clone(),
                storage: storage::Storage::start(handle.clone()),
            });

            {
                let h = handle.clone();
                games::spawn_detector(
                    &app.state::<AppState>().game_names.lock(),
                    move || detection_on.load(Ordering::Relaxed),
                    move |game| {
                        let state = h.state::<AppState>();
                        *state.game.lock() = game.clone();
                        state.engine.set_game(game.as_ref().map(|g| g.name.clone()));
                        state.engine.set_wanted(state.wants_engine());
                        let _ = h.emit("game", game);
                    },
                );
            }

            // Audible confirmation, mostly for when the app is hidden behind a game.
            {
                let h = handle.clone();
                app.listen_any("engine-event", move |ev| {
                    let Ok(v) = serde_json::from_str::<Value>(ev.payload()) else {
                        return;
                    };
                    let kind = v.get("event").and_then(|e| e.as_str()).unwrap_or_default();
                    if matches!(kind, "clip_saved" | "recording_started")
                        && let Some(name) = v.get("game").and_then(Value::as_str)
                    {
                        let state = h.state::<AppState>();
                        let game = state.game.lock().clone();
                        if let Some(game) = game
                            && let Err(e) = state.game_names.lock().remember(&game, name)
                        {
                            tracing::warn!("could not save game name: {e}");
                        }
                    }
                    let (on, style, volume) = {
                        let s = h.state::<AppState>().settings.lock().clone();
                        (s.save_sound, s.sound_style, s.sound_volume)
                    };
                    if matches!(kind, "clip_saved" | "recording_stopped") {
                        h.state::<AppState>().storage.kick();
                    }
                    if matches!(kind, "error" | "warning") {
                        // The in-app toast covers it while the window is open; in the tray
                        // (webview destroyed) it would be invisible, so notify natively.
                        if h.get_webview_window("main").is_none() {
                            use tauri_plugin_notification::NotificationExt;
                            let msg = v
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("Something went wrong");
                            let title = if kind == "error" {
                                "BettrFTHR error"
                            } else {
                                "BettrFTHR warning"
                            };
                            let _ = h.notification().builder().title(title).body(msg).show();
                        }
                        return;
                    }
                    let cue = match kind {
                        "clip_saved" => sound::Cue::Saved,
                        "recording_started" => sound::Cue::RecordStart,
                        "recording_stopped" => sound::Cue::RecordStop,
                        _ => return,
                    };
                    if on {
                        sound::play(cue, style, volume);
                    }
                });
            }

            apply_autostart(&handle, app.state::<AppState>().settings.lock().start_with_windows);
            build_tray(app)?;
            // Started with Windows it stays in the tray, without a webview until opened.
            if !std::env::args().any(|a| a == "--minimized") {
                show_main(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, ev| {
            if let WindowEvent::CloseRequested { api, .. } = ev {
                let app = window.app_handle();
                let state = app.state::<AppState>();
                // Close to tray: let the window (and its webview) be destroyed; the run loop
                // below keeps the app alive in the tray.
                if !state.settings.lock().close_to_tray {
                    api.prevent_close();
                    state.engine.shutdown();
                    app.exit(0);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            set_settings,
            engine_state,
            engine_command,
            restart_engine,
            current_game,
            list_clips,
            merge_game_folders,
            store_thumb,
            rename_clip,
            delete_clips,
            open_clip_folder,
            reveal_clip,
            open_logs,
            preview_sound,
            app_version,
            copy_clip,
            probe_clip,
            export_clip,
            list_audio_devices,
            storage_status,
            storage_run,
        ])
        .build(tauri::generate_context!())
        .expect("build tauri app")
        .run(|app, ev| {
            if let tauri::RunEvent::ExitRequested { code, api, .. } = ev {
                // No code: the last window closed (closed to the tray). Explicit exits carry one.
                if code.is_none() {
                    api.prevent_exit();
                } else {
                    app.state::<AppState>().engine.shutdown();
                }
            }
        });
}
