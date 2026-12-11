#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use auto_resume::platform::{self, WindowInfo};
use auto_resume::service::{self, CreatedSchedule, DetectPayload, NewSchedule, ScheduleView, UpdateSchedule};
use auto_resume::store::Store;
use tauri::tray::TrayIconBuilder;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::{
    Emitter, LogicalPosition, LogicalSize, Manager, PhysicalPosition, PhysicalSize, WebviewWindow,
    WindowEvent,
};

struct OverlayFocus(Arc<AtomicBool>);
/// What the pill follower (`start_follower`) must stay out of: the open panel
/// (the UI anchors it) and a drag in progress (since when; it lapses after a while
/// in case the end of the drag never arrives).
#[derive(Default)]
struct Follow {
    panel_open: AtomicBool,
    /// The panel's own file picker is open: it is a separate window, but the panel
    /// must not step aside for it.
    picking: AtomicBool,
    /// The panel is a drop box (opened by its paperclip): it stays up and in front
    /// while the user switches to Finder / Explorer to drag files onto it.
    dropbox: AtomicBool,
    /// A graceful Codex Desktop restart is in flight: prevents double-clicks and
    /// keeps the panel from hiding while Codex closes and reopens (~5 s).
    restarting: AtomicBool,
    /// Focus is briefly away from Codex on purpose (`start_codex_refresher`): the
    /// pill stays put instead of stepping aside.
    bouncing: AtomicBool,
    dragging_since: Mutex<Option<std::time::Instant>>,
    /// The Codex window as read when the drag began; the drag's end uses it too.
    drag_bounds: Mutex<Option<WindowInfo>>,
}
/// Current panel content height (logical px), set by the UI to fit its content.
struct PanelHeight(Mutex<f64>);
/// The panel's height when it opened (logical px). Its position is worked out from
/// this, so later growth (e.g. unfolding the schedule list) only moves its bottom edge
/// instead of shifting the whole panel up under the cursor.
struct OpenHeight(Mutex<f64>);

/// The open panel's size for `layout`: its width and height now, and the height it is
/// placed by.
#[derive(Clone, Copy, Debug)]
struct PanelSize {
    w: f64,
    h: f64,
    anchor_h: f64,
}

impl PanelSize {
    #[cfg(test)]
    fn fixed(h: f64) -> Self {
        PanelSize { w: PANEL_W, h, anchor_h: h }
    }
}

/// The open panel's width (logical px): `PANEL_W`, except while an image preview
/// widens it (see `resize_panel`).
struct PanelWidth(Mutex<f64>);

fn current_panel_w(window: &WebviewWindow) -> f64 {
    window
        .try_state::<PanelWidth>()
        .and_then(|s| s.0.lock().ok().map(|v| *v))
        .unwrap_or(PANEL_W)
}
/// The pill's width (logical px): it grows with its content, e.g. a countdown.
struct PillWidth(Mutex<f64>);
/// Where the pill sits: its anchor on the Codex window and its offset from there.
struct PillHome(Mutex<Spot>);
/// Tray labels from the UI's locale file (key -> text); English defaults until set.
struct TrayLabels(Mutex<HashMap<String, String>>);


/// The pill's width until the UI reports its content width (`resize_pill`).
const PILL_W: f64 = 178.0;
const PILL_MIN_W: f64 = 72.0;
const PILL_MAX_W: f64 = 360.0;
const PILL_H: f64 = 36.0;
const PANEL_W: f64 = 380.0;
/// Initial panel height; the UI then sets the height that fits its content.
const PANEL_H: f64 = 260.0;
/// Room around the panel card and the pill for their shadows (the window is
/// transparent). Must match --pad / --pill-pad in ui/style.css.
const PAD: f64 = 24.0;
const PILL_PAD: f64 = 8.0;
const LOCALE_KEY: &str = "ui_locale";
const LOCALES: &[(&str, &str)] = &[
    ("en-US", "English (US)"),
    ("es-419", "Español (Latinoamérica)"),
    ("pt-BR", "Português (Brasil)"),
    ("ja-JP", "日本語"),
    ("ko-KR", "한국어"),
    ("zh-CN", "简体中文"),
];
/// The UI's translations, embedded so the UI never loads anything itself.
const LOCALE_FILES: &[(&str, &str)] = &[
    ("en-US", include_str!("../ui/locales/en-US.json")),
    ("es-419", include_str!("../ui/locales/es-419.json")),
    ("pt-BR", include_str!("../ui/locales/pt-BR.json")),
    ("ja-JP", include_str!("../ui/locales/ja-JP.json")),
    ("ko-KR", include_str!("../ui/locales/ko-KR.json")),
    ("zh-CN", include_str!("../ui/locales/zh-CN.json")),
];
const MARGIN: f64 = 12.0;
/// The pill keeps a fixed offset (logical px, "dx,dy") from one of eight anchor
/// points on the Codex window, picked while dragging (nearest wins); so it follows
/// that part of the window, e.g. the input box at the bottom, as Codex resizes.
const ANCHOR_KEY: &str = "overlay_anchor";
const OFFSET_KEY: &str = "overlay_offset";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    TopLeft,
    TopCenter,
    TopRight,
    MiddleLeft,
    MiddleRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl Anchor {
    const ALL: [Anchor; 8] = [
        Anchor::TopLeft,
        Anchor::TopCenter,
        Anchor::TopRight,
        Anchor::MiddleLeft,
        Anchor::MiddleRight,
        Anchor::BottomLeft,
        Anchor::BottomCenter,
        Anchor::BottomRight,
    ];

    /// Ids match the old position presets, so their saved values still apply.
    fn id(self) -> &'static str {
        match self {
            Anchor::TopLeft => "top-left",
            Anchor::TopCenter => "top-center",
            Anchor::TopRight => "top-right",
            Anchor::MiddleLeft => "middle-left",
            Anchor::MiddleRight => "middle-right",
            Anchor::BottomLeft => "bottom-left",
            Anchor::BottomCenter => "bottom-center",
            Anchor::BottomRight => "bottom-right",
        }
    }

    fn from_id(id: &str) -> Option<Anchor> {
        Anchor::ALL.into_iter().find(|a| a.id() == id)
    }

    /// Where a `w`×`h` pill sits at this anchor with no offset (top-left corner):
    /// `margin` in from the window's edges, or centred along them.
    fn home(self, codex: (f64, f64, f64, f64), w: f64, h: f64, margin: f64) -> (f64, f64) {
        let (bx, by, bw, bh) = codex;
        let x = match self {
            Anchor::TopLeft | Anchor::MiddleLeft | Anchor::BottomLeft => bx + margin,
            Anchor::TopCenter | Anchor::BottomCenter => bx + (bw - w) / 2.0,
            Anchor::TopRight | Anchor::MiddleRight | Anchor::BottomRight => bx + bw - w - margin,
        };
        let y = match self {
            Anchor::TopLeft | Anchor::TopCenter | Anchor::TopRight => by + margin,
            Anchor::MiddleLeft | Anchor::MiddleRight => by + (bh - h) / 2.0,
            _ => by + bh - h - margin,
        };
        (x, y)
    }
}

/// The pill's place: an anchor and a fixed offset (logical px) from its home.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Spot {
    anchor: Anchor,
    offset: (f64, f64),
}

/// The default: the middle of Codex's right edge, clear of the title bar and menus.
const HOME: Spot = Spot { anchor: Anchor::MiddleRight, offset: (0.0, 0.0) };

/// The overlay's appearance: "auto" (follow the system), "light" or "dark". Codex
/// has its own theme setting that we can't read (it isn't exposed publicly), so
/// the user can match it here.
const THEME_KEY: &str = "ui_theme";

fn stored_theme() -> String {
    Store::open()
        .ok()
        .and_then(|s| s.setting(THEME_KEY).ok().flatten())
        .filter(|t| t == "light" || t == "dark")
        .unwrap_or_else(|| "auto".to_string())
}

/// Set the overlay window's native appearance; the UI's light/dark styles follow it.
fn apply_theme(app: &tauri::AppHandle) {
    let theme = match stored_theme().as_str() {
        "light" => Some(tauri::Theme::Light),
        "dark" => Some(tauri::Theme::Dark),
        _ => None,
    };
    for label in ["main", popover::LABEL] {
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.set_theme(theme);
        }
    }
    // The pages apply it too: on Windows the window theme does not reliably
    // reach WebView2's prefers-color-scheme.
    let _ = app.emit("theme-changed", stored_theme());
}

#[tauri::command]
fn ui_theme() -> String {
    stored_theme()
}

fn stored_locale() -> String {
    Store::open()
        .ok()
        .and_then(|s| s.setting(LOCALE_KEY).ok().flatten())
        .filter(|l| l == "auto" || LOCALES.iter().any(|(id, _)| id == l))
        .unwrap_or_else(|| "auto".to_string())
}

fn label(app: &tauri::AppHandle, key: &str, fallback: &str) -> String {
    app.try_state::<TrayLabels>()
        .and_then(|l| l.0.lock().ok().and_then(|m| m.get(key).cloned()))
        .unwrap_or_else(|| fallback.to_string())
}

fn stored_spot() -> Spot {
    let Ok(store) = Store::open() else { return HOME };
    let setting = |k| store.setting(k).ok().flatten();
    // An unknown anchor (e.g. the old "above" preset) falls back to the default.
    let Some(anchor) = setting(ANCHOR_KEY).and_then(|a| Anchor::from_id(&a)) else { return HOME };
    let offset = setting(OFFSET_KEY)
        .and_then(|v| {
            let (x, y) = v.split_once(',')?;
            Some((x.trim().parse::<f64>().ok()?, y.trim().parse::<f64>().ok()?))
        })
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .unwrap_or((0.0, 0.0));
    Spot { anchor, offset }
}

fn save_spot(spot: Spot) {
    match Store::open() {
        Ok(store) => {
            let offset = format!("{:.0},{:.0}", spot.offset.0, spot.offset.1);
            for (k, v) in [(ANCHOR_KEY, spot.anchor.id()), (OFFSET_KEY, offset.as_str())] {
                if let Err(e) = store.set_setting(k, v) {
                    eprintln!("[settings] save failed: {e:#}");
                }
            }
        }
        Err(e) => eprintln!("[settings] store open failed: {e:#}"),
    }
}

#[tauri::command]
fn ui_log(msg: String) {
    use std::io::Write;
    // Debug aid only: off unless AUTO_RESUME_UI_LOG names a file.
    let Some(path) = std::env::var_os("AUTO_RESUME_UI_LOG").map(std::path::PathBuf::from) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

#[tauri::command]
async fn active_codex_window() -> Option<WindowInfo> {
    let found = tauri::async_runtime::spawn_blocking(|| platform::gui().active_window())
        .await
        .ok()
        .flatten();
    // Log only the changes (Codex in front or not), with no window title.
    let now = if found.is_some() { 1 } else { 2 };
    if SEEN_CODEX.swap(now, Ordering::Relaxed) != now {
        diag(if found.is_some() { "codex in front: pill shown" } else { "codex not in front: pill hidden" });
    }
    found
}

/// 0 = not polled yet, 1 = Codex in front, 2 = not (for `diag` on changes only).
static SEEN_CODEX: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// Milliseconds since start of the UI's last heartbeat (0 = none yet).
static LAST_BEAT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn started() -> std::time::Instant {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *START.get_or_init(std::time::Instant::now)
}

/// A short event log in the data folder (desktop.log, ~256 KB, one old copy kept):
/// start-up, pill shown/hidden, UI reloads. No chat names, prompts or titles.
fn diag(msg: &str) {
    use std::io::Write;
    // Tests never write into the real data folder.
    if cfg!(test) {
        return;
    }
    static DIAG_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    let _guard = DIAG_LOCK.get_or_init(|| Mutex::new(())).lock();
    let Ok(dir) = auto_resume::paths::data_dir() else { return };
    let path = dir.join("desktop.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let old = dir.join("desktop.log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, old);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

fn raw_hwnd(window: &WebviewWindow) -> isize {
    #[cfg(windows)]
    {
        window.hwnd().map(|h| h.0 as isize).unwrap_or(0)
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        0
    }
}

fn hide_window_now(window: &WebviewWindow) -> Result<(), String> {
    let hwnd = raw_hwnd(window);
    if platform::gui().hide_overlay_native(hwnd) {
        Ok(())
    } else {
        window.hide().map_err(|e| e.to_string())
    }
}

/// Show the window again after `hide_window_now`. On Windows that hide is native,
/// which Tauri doesn't track: it still counts the window as visible, so its own
/// show() would do nothing and the window would stay hidden.
fn show_window_now(window: &WebviewWindow) -> Result<(), String> {
    join_all_spaces(window);
    let hwnd = raw_hwnd(window);
    if platform::gui().show_overlay_native(hwnd) {
        Ok(())
    } else {
        window.show().map_err(|e| e.to_string())
    }
}

/// macOS: let the overlay show on every Space, a full-screen Codex's included, so
/// it stays with Codex there. Applied again before each show, on the main thread
/// (AppKit needs it); the outcome is logged when it changes.
fn join_all_spaces(window: &WebviewWindow) {
    #[cfg(target_os = "macos")]
    {
        static LOGGED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
        let w = window.clone();
        let _ = window.run_on_main_thread(move || {
            let _ = w.set_visible_on_all_workspaces(true);
            let ok = w.ns_window().is_ok_and(|ns| platform::gui().show_on_all_spaces(ns));
            let now = if ok { 1 } else { 2 };
            if LOGGED.swap(now, Ordering::Relaxed) != now {
                diag(if ok { "overlay joins all Spaces" } else { "overlay could not join all Spaces" });
            }
        });
    }
    #[cfg(not(target_os = "macos"))]
    let _ = window;
}

/// Whether showing the closed pill now is safe: it is hidden, and the popover
/// isn't open (on macOS showing a window makes it key, which would close it).
fn may_show_pill(window: &WebviewWindow) -> bool {
    !window.is_visible().unwrap_or(false) && !popover::is_open(window.app_handle())
}

fn overlay_is_foreground(window: &WebviewWindow, focus: Option<&OverlayFocus>) -> bool {
    let hwnd = raw_hwnd(window);
    if hwnd != 0 {
        platform::gui().is_own_window_foreground(hwnd)
    } else {
        window.is_focused().unwrap_or(false)
            || focus.is_some_and(|f| f.0.load(Ordering::Relaxed))
    }
}

/// What the pill shows about new sessions: how many run inside this app.
#[derive(serde::Serialize)]
struct Beat {
    running: usize,
    /// Sessions ended so far (only grows): a change means one finished.
    ended: usize,
}

/// The UI calls this every 2 s whatever it is doing; see `start_watchdog`.
#[tauri::command]
fn heartbeat() -> Beat {
    let ms = started().elapsed().as_millis() as u64;
    if LAST_BEAT.swap(ms.max(1), Ordering::Relaxed) == 0 {
        diag(&format!("ui started after {ms} ms"));
    }
    Beat {
        running: auto_resume::codex::standalone_sessions_running(),
        ended: auto_resume::codex::standalone_sessions_ended(),
    }
}

/// Before quitting or updating: while a new session runs on this app's own
/// app-server, quitting ends it. Asks first; true = go ahead. Blocks: call it off
/// the main thread.
pub(crate) fn confirm_stopping_sessions(app: &tauri::AppHandle, text_key: &str, text: &str, go_key: &str, go: &str) -> bool {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    if auto_resume::codex::standalone_sessions_running() == 0 {
        return true;
    }
    // One question at a time: a second Quit or Install while it is open does nothing.
    static ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ASKING.swap(true, Ordering::SeqCst) {
        return false;
    }
    let go_ahead = app
        .dialog()
        .message(label(app, text_key, text))
        .title("auto-resume")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(label(app, go_key, go), label(app, "tray.cancel", "Cancel")))
        .blocking_show();
    ASKING.store(false, Ordering::SeqCst);
    go_ahead
}

/// How long the UI has been silent on screen (ms): since its last beat or since the
/// window came on screen, whichever is later. A beat can land between the reads
/// (beat > now): saturate instead of wrapping around.
fn silent_on_screen_ms(now: u64, beat: u64, shown_at: u64) -> u64 {
    now.saturating_sub(beat.max(shown_at))
}

/// If the UI goes silent on screen (its page failed to start, e.g. on a first launch
/// after an update), reload it: at most 3 times in 10 minutes.
///
/// Only while the window is shown: a hidden webview's timers are suspended (WebKit's
/// default inactive scheduling) or throttled (WebView2), so a healthy hidden page is
/// silent too. Never while the panel is open: it hides with its unsaved text while
/// another app is in front, a reload would drop that text, and an open panel means
/// the page did start.
fn start_watchdog(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut reloads: Vec<std::time::Instant> = Vec::new();
        let mut shown_at: Option<u64> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let Some(w) = app.get_webview_window("main") else { continue };
            let panel_open = app.try_state::<Follow>().is_some_and(|f| f.panel_open.load(Ordering::Relaxed));
            let now = started().elapsed().as_millis() as u64;
            if panel_open || !w.is_visible().unwrap_or(false) {
                shown_at = None;
                continue;
            }
            let shown = *shown_at.get_or_insert(now);
            let silent_ms = silent_on_screen_ms(now, LAST_BEAT.load(Ordering::Relaxed), shown);
            if silent_ms < 10_000 {
                continue;
            }
            reloads.retain(|t| t.elapsed() < std::time::Duration::from_secs(600));
            if reloads.len() >= 3 {
                continue;
            }
            diag(&format!("ui silent on screen for {} s: reloading it", silent_ms / 1000));
            reloads.push(std::time::Instant::now());
            LAST_BEAT.store(now.max(1), Ordering::Relaxed); // give the reload time
            let _ = w.reload();
        }
    });
}

#[tauri::command]
async fn detect_active() -> Result<DetectPayload, String> {
    tauri::async_runtime::spawn_blocking(service::detect_active)
        .await
        .map_err(|e| format!("detect task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn reset_info() -> Result<service::ResetInfo, String> {
    tauri::async_runtime::spawn_blocking(service::reset_info)
        .await
        .map_err(|e| format!("reset task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn list_schedules() -> Result<Vec<ScheduleView>, String> {
    tauri::async_runtime::spawn_blocking(service::list_schedules)
        .await
        .map_err(|e| format!("list task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// The skills the prompt's picker offers for the chosen chat's folder. `reload` re-scans
/// them (the panel does that on every open, so newly installed skills appear).
#[tauri::command]
async fn list_skills(cwd: Option<String>, reload: Option<bool>) -> Result<Vec<service::SkillOption>, String> {
    tauri::async_runtime::spawn_blocking(move || service::list_skills(cwd, reload.unwrap_or(false)))
        .await
        .map_err(|e| format!("skills task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// Configured MCP servers, tools, and resources for the chosen chat's folder.
#[tauri::command]
async fn list_mcp(cwd: Option<String>) -> Result<Vec<auto_resume::codex::McpServer>, String> {
    tauri::async_runtime::spawn_blocking(move || service::list_mcp(cwd))
        .await
        .map_err(|e| format!("mcp task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// Registered Codex Desktop projects (`project/list`).
#[tauri::command]
async fn list_projects() -> Result<Vec<auto_resume::codex::Project>, String> {
    tauri::async_runtime::spawn_blocking(service::list_projects)
        .await
        .map_err(|e| format!("projects task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// Visible Codex models and the current default model / reasoning effort for `cwd`
/// (stable `model/list` + `config/read`).
#[tauri::command]
async fn list_models(cwd: Option<String>) -> Result<service::ModelCatalog, String> {
    tauri::async_runtime::spawn_blocking(move || service::list_models(cwd))
        .await
        .map_err(|e| format!("models task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// Finished new-session receipts the user hasn't closed yet, for the panel.
#[tauri::command]
async fn recent_sessions() -> Result<Vec<auto_resume::model::RecentSessionRun>, String> {
    tauri::async_runtime::spawn_blocking(service::recent_sessions)
        .await
        .map_err(|e| format!("recent sessions task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// Dismiss finished new-session receipts in the panel (CLI logs stay intact).
#[tauri::command]
async fn clear_recent_sessions() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(service::clear_recent_sessions)
        .await
        .map_err(|e| format!("clear recent sessions task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// What the restart banner needs: whether Codex Desktop is running (Restart vs
/// Open), whether this platform can restart it, and when it was launched (sessions
/// made before that are already visible, so the banner stops asking).
#[derive(serde::Serialize)]
struct CodexAppState {
    running: bool,
    can_restart: bool,
    /// The user's setting: offer the restart at all (on by default).
    restart_prompt: bool,
    launched_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[tauri::command]
async fn codex_app_state() -> Result<CodexAppState, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let gui = platform::gui();
        CodexAppState {
            running: auto_resume::codex::app_running(),
            can_restart: gui.can_restart_codex(),
            restart_prompt: Store::open().is_ok_and(|s| s.restart_prompt()),
            launched_at: gui.codex_launched_at(),
        }
    })
    .await
    .map_err(|e| format!("app check failed: {e}"))
}

/// Gracefully quit and relaunch Codex Desktop (or open it if closed).
#[tauri::command]
async fn restart_codex(app: tauri::AppHandle) -> Result<platform::RestartCodexOutcome, String> {
    let Some(follow) = app.try_state::<Follow>() else {
        return Err("window state unavailable".into());
    };
    if follow
        .restarting
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Codex is already restarting".into());
    }
    let res = tauri::async_runtime::spawn_blocking(|| {
        // Quitting Codex now would cut off a prompt being sent or a session being run.
        if service::schedules_in_flight().unwrap_or(true) {
            return Ok(platform::RestartCodexOutcome::Busy);
        }
        platform::gui().restart_codex()
    })
        .await
        .map_err(|e| format!("restart task failed: {e}"))
        .and_then(|r| r.map_err(|e| format!("{e:#}")));
    follow.restarting.store(false, Ordering::SeqCst);
    res
}

#[tauri::command]
async fn update_schedule(req: UpdateSchedule) -> Result<ScheduleView, String> {
    tauri::async_runtime::spawn_blocking(move || service::update_schedule(&req))
        .await
        .map_err(|e| format!("update task failed: {e}"))?
        .map_err(save_error)
}

// ---------- attachments (see src/attach.rs and README) ----------

/// Files picked, dropped or pasted as paths: what each becomes (image or file).
/// One bad path doesn't stop the others; its error comes back in its place.
#[tauri::command]
async fn inspect_attachments(paths: Vec<String>) -> Result<Vec<Result<service::AttachmentPreview, String>>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        paths.iter().map(|p| service::inspect_attachment(p).map_err(|e| format!("{e:#}"))).collect()
    })
    .await
    .map_err(|e| format!("inspect task failed: {e}"))
}

/// The system file picker (several files at once); an empty list when canceled.
#[tauri::command]
async fn pick_attachments(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let set_picking = |app: &tauri::AppHandle, on: bool| {
        if let Some(f) = app.try_state::<Follow>() {
            f.picking.store(on, Ordering::Relaxed);
        }
    };
    set_picking(&app, true);
    let handle = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        handle
            .dialog()
            .file()
            .blocking_pick_files()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|f| f.into_path().ok())
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    })
    .await
    .map_err(|e| format!("picker failed: {e}"));
    set_picking(&app, false);
    picked
}

/// Enter or leave drop-box mode: while on, the panel doesn't step aside for other
/// apps and stays in front of their windows, so files can be dragged onto it.
#[tauri::command]
fn set_dropbox(window: WebviewWindow, follow: tauri::State<'_, Follow>, open: bool) -> Result<(), String> {
    follow.dropbox.store(open, Ordering::Relaxed);
    if open {
        // The window is already always-on-top in tauri.conf.json; the follower
        // skip is what keeps the drop box from stepping aside.
        show_window_now(&window)?;
    }
    Ok(())
}

/// A saved schedule's image, as a `data:` URL for its thumbnail and preview.
#[tauri::command]
async fn attachment_image(schedule_id: String, position: usize) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || service::attachment_image(&schedule_id, position))
        .await
        .map_err(|e| format!("image task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// Show a file in Finder / Explorer, selected. Never opens it: opening could run a
/// script or an installer.
#[tauri::command]
fn reveal_file(app: tauri::AppHandle, path: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    if !std::path::Path::new(&path).exists() {
        return Err("File not found".into());
    }
    app.opener().reveal_item_in_dir(&path).map_err(|e| e.to_string())
}

#[tauri::command]
async fn cancel_schedule(id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || service::cancel_schedule(&id))
        .await
        .map_err(|e| format!("cancel task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

/// A failed save, as the panel shows it. A known cause becomes `i18n:<key>`, which
/// the panel shows in the user's language; anything else is the error's own text.
fn save_error(e: anyhow::Error) -> String {
    if e.chain().any(|c| c.is::<auto_resume::codex::ImageQueueUnsupported>()) {
        diag(&format!("save refused: {e:#}"));
        return "i18n:attach.images_unsupported".into();
    }
    format!("{e:#}")
}

#[tauri::command]
async fn queue_prompt(req: NewSchedule) -> Result<CreatedSchedule, String> {
    tauri::async_runtime::spawn_blocking(move || service::create_schedule(&req))
        .await
        .map_err(|e| format!("queue task failed: {e}"))?
        .map_err(save_error)
}

/// A monitor's usable area (menu bar / taskbar excluded) in the same units as
/// the Codex bounds, plus that monitor's scale factor.
#[derive(Clone)]
struct Area {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    scale: f64,
}

fn all_areas(window: &WebviewWindow, logical: bool) -> Vec<Area> {
    let mut monitors = window.available_monitors().unwrap_or_default();
    if monitors.is_empty() {
        monitors.extend(window.current_monitor().ok().flatten());
    }
    monitors
        .iter()
        .map(|m| {
            let s = m.scale_factor();
            let wa = m.work_area();
            // macOS reports points (logical); Windows reports physical pixels.
            let k = if logical { s } else { 1.0 };
            Area {
                x: wa.position.x as f64 / k,
                y: wa.position.y as f64 / k,
                w: wa.size.width as f64 / k,
                h: wa.size.height as f64 / k,
                scale: s,
            }
        })
        .collect()
}

fn nearest_area(areas: &[Area], px: f64, py: f64) -> Option<&Area> {
    let dist = |a: &Area| {
        let dx = (a.x - px).max(0.0).max(px - (a.x + a.w));
        let dy = (a.y - py).max(0.0).max(py - (a.y + a.h));
        dx * dx + dy * dy
    };
    areas
        .iter()
        .min_by(|a, b| dist(a).partial_cmp(&dist(b)).unwrap_or(std::cmp::Ordering::Equal))
}

/// The monitor that contains the centre of the Codex window (else the nearest
/// one, else the overlay's current monitor).
fn area_for(window: &WebviewWindow, bounds: &WindowInfo) -> Option<Area> {
    let cx = bounds.x as f64 + bounds.width as f64 / 2.0;
    let cy = bounds.y as f64 + bounds.height as f64 / 2.0;
    let areas = all_areas(window, bounds.logical);
    nearest_area(&areas, cx, cy).cloned()
}

/// A window rectangle in the Codex bounds' units, plus that unit's size.
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    unit: f64,
}

/// Where the pill and (when open) the panel go, as visible boxes without their
/// shadow margins, plus the drag offset actually in effect after clamping.
struct Boxes {
    pill: Rect,
    panel: Option<Rect>,
    offset: (f64, f64),
}

/// The Codex window's monitor area, the size of one logical px in the bounds'
/// units, and the Codex window rectangle (x, y, w, h) in those units.
fn frame(window: &WebviewWindow, bounds: &WindowInfo) -> Result<(Option<Area>, f64, (f64, f64, f64, f64)), String> {
    let area = area_for(window, bounds);
    // Physical bounds (Windows) are converted with the scale of Codex's own
    // monitor, not the overlay's, so mixed-DPI setups place correctly.
    let scale = match &area {
        Some(a) => a.scale,
        None => window.scale_factor().map_err(|e| e.to_string())?,
    };
    let unit = if bounds.logical { 1.0 } else { scale };
    let codex = (bounds.x as f64, bounds.y as f64, bounds.width as f64, bounds.height as f64);
    Ok((area, unit, codex))
}

/// The pill sits at its anchor's home moved by its offset, kept inside the Codex
/// window and on screen. Across adjacent monitors, the pill follows its own
/// target monitor rather than stalling at the bezel of Codex's centre monitor.
fn boxes(
    window: &WebviewWindow,
    bounds: &WindowInfo,
    spot: Spot,
    pill_w: f64,
    panel_h: Option<PanelSize>,
) -> Result<Boxes, String> {
    let areas = all_areas(window, bounds.logical);
    let fallback_scale = window.scale_factor().map_err(|e| e.to_string())?;
    let codex = (
        bounds.x as f64,
        bounds.y as f64,
        bounds.width as f64,
        bounds.height as f64,
    );
    Ok(layout_multi(
        &areas,
        bounds.logical,
        fallback_scale,
        codex,
        spot,
        pill_w,
        panel_h,
    ))
}

/// Multi-monitor layout: computes the pill's natural target on Codex first, then
/// selects the monitor containing the pill's own centre so dragging Codex across
/// displays glides smoothly across the bezel instead of stalling until >50% of
/// Codex has crossed over.
fn layout_multi(
    areas: &[Area],
    logical: bool,
    fallback_scale: f64,
    codex: (f64, f64, f64, f64),
    spot: Spot,
    pill_w: f64,
    panel_h: Option<PanelSize>,
) -> Boxes {
    let (bx, by, bw, bh) = codex;
    let codex_area = nearest_area(areas, bx + bw / 2.0, by + bh / 2.0);
    let base_unit = if logical {
        1.0
    } else {
        codex_area.map(|a| a.scale).unwrap_or(fallback_scale)
    };
    let raw_w = pill_w * base_unit;
    let raw_h = PILL_H * base_unit;
    let (hx, hy) = spot.anchor.home(codex, raw_w, raw_h, MARGIN * base_unit);
    let raw_x = (hx + spot.offset.0 * base_unit).clamp(bx, (bx + bw - raw_w).max(bx));
    let raw_y = (hy + spot.offset.1 * base_unit).clamp(by, (by + bh - raw_h).max(by));

    // Pick whichever monitor actually contains the pill's target centre.
    let pill_area = nearest_area(areas, raw_x + raw_w / 2.0, raw_y + raw_h / 2.0).or(codex_area);
    let unit = if logical {
        1.0
    } else {
        pill_area.map(|a| a.scale).unwrap_or(fallback_scale)
    };
    let mut b = layout(pill_area, unit, codex, spot, pill_w, panel_h);
    // When dragging Codex across two adjacent monitors, allow the closed pill to
    // straddle the shared bezel smoothly instead of snapping across the inner margin.
    if panel_h.is_none() && areas.len() > 1 {
        let contains = |px: f64, py: f64| {
            areas
                .iter()
                .any(|a| px >= a.x && px <= a.x + a.w && py >= a.y && py <= a.y + a.h)
        };
        let (pw, ph) = (b.pill.w, b.pill.h);
        let (hx, hy) = spot.anchor.home(codex, pw, ph, MARGIN * unit);
        let nx = (hx + spot.offset.0 * unit).clamp(bx, (bx + bw - pw).max(bx));
        let ny = (hy + spot.offset.1 * unit).clamp(by, (by + bh - ph).max(by));
        if contains(nx, ny)
            && contains(nx + pw, ny)
            && contains(nx, ny + ph)
            && contains(nx + pw, ny + ph)
        {
            b.pill.x = nx;
            b.pill.y = ny;
            b.offset = ((nx - hx) / unit, (ny - hy) / unit);
        }
    }
    b
}

/// `boxes` without the window lookups: `codex` is the Codex window (x, y, w, h)
/// and `area` its monitor's usable area, both in the bounds' units.
fn layout(
    area: Option<&Area>,
    unit: f64,
    codex: (f64, f64, f64, f64),
    spot: Spot,
    pill_w: f64,
    panel_h: Option<PanelSize>,
) -> Boxes {
    let margin = MARGIN * unit;
    let (bx, by, bw, bh) = codex;
    // A small screen gets a shorter panel; the panel scrolls inside.
    let fit = |w: f64, h: f64| match area {
        Some(a) => (
            w.min(a.w - 2.0 * margin).max(PILL_MIN_W * unit),
            h.min(a.h - 2.0 * margin).max(PILL_H * unit),
        ),
        None => (w, h),
    };
    // Negative coordinates stay valid: a secondary display can be left of or
    // above the primary one. Only the monitor's own edges clamp.
    let on_screen = |x: f64, y: f64, w: f64, h: f64| match area {
        Some(a) => (
            x.clamp(a.x + margin, (a.x + a.w - w - margin).max(a.x + margin)),
            y.clamp(a.y + margin, (a.y + a.h - h - margin).max(a.y + margin)),
        ),
        None => (x, y),
    };
    let (w, h) = fit(pill_w * unit, PILL_H * unit);
    let (hx, hy) = spot.anchor.home(codex, w, h, margin);
    let x = (hx + spot.offset.0 * unit).clamp(bx, (bx + bw - w).max(bx));
    let y = (hy + spot.offset.1 * unit).clamp(by, (by + bh - h).max(by));
    let (x, y) = on_screen(x, y, w, h);
    let panel = panel_h.map(|size| {
        let (pw, ph) = fit(size.w * unit, size.h * unit);
        let (_, anchor_h) = fit(size.w * unit, size.anchor_h * unit);
        let mid = match area {
            Some(a) => a.y + a.h / 2.0,
            None => by + bh / 2.0,
        };
        // Down from a high pill, up from a low one. Either way the top edge is set by
        // the opening height, so growing later extends the bottom; `on_screen` moves
        // it up only as far as the screen edge requires.
        let py = if y + h / 2.0 <= mid { y } else { y + h - anchor_h };
        let (px, py) = on_screen(x + (w - pw) / 2.0, py, pw, ph);
        Rect { x: px, y: py, w: pw, h: ph, unit }
    });
    Boxes {
        pill: Rect { x, y, w, h, unit },
        panel,
        offset: ((x - hx) / unit, (y - hy) / unit),
    }
}

/// The window for a visible box: `pad` (logical) beyond it on every side for its shadow.
fn padded(r: &Rect, pad: f64) -> Rect {
    let p = pad * r.unit;
    Rect { x: r.x - p, y: r.y - p, w: r.w + 2.0 * p, h: r.h + 2.0 * p, unit: r.unit }
}

fn apply(window: &WebviewWindow, r: &Rect, logical: bool) -> Result<(), String> {
    // Position first, then size: resizing first can trip a DPI change on the
    // old monitor (seen in Windows testing).
    if logical {
        window.set_position(LogicalPosition::new(r.x, r.y)).map_err(|e| e.to_string())?;
        window.set_size(LogicalSize::new(r.w, r.h)).map_err(|e| e.to_string())
    } else {
        window
            .set_position(PhysicalPosition::new(r.x.round() as i32, r.y.round() as i32))
            .map_err(|e| e.to_string())?;
        window
            .set_size(PhysicalSize::new(r.w.round() as u32, r.h.round() as u32))
            .map_err(|e| e.to_string())
    }
}

/// Size and place the overlay relative to the Codex window.
/// When `open == false` on Windows, uses atomic `SetWindowPos(..., SWP_NOACTIVATE)`
/// so showing/moving the pill never steals focus or latches `OverlayFocus`.
fn place_at(
    window: &WebviewWindow,
    bounds: &WindowInfo,
    open: bool,
    height: f64,
    pill_w: f64,
    spot: Spot,
) -> Result<(), String> {
    let anchor_h = window
        .try_state::<OpenHeight>()
        .and_then(|s| s.0.lock().ok().map(|v| *v))
        .unwrap_or(height);
    let w = current_panel_w(window);
    let b = boxes(window, bounds, spot, pill_w, open.then_some(PanelSize { w, h: height, anchor_h }))?;
    let r = match &b.panel {
        Some(panel) => padded(panel, PAD),
        None => padded(&b.pill, PILL_PAD),
    };
    if !open && !bounds.logical {
        let hwnd = raw_hwnd(window);
        if platform::gui().place_overlay_noactivate(
            hwnd,
            r.x.round() as i32,
            r.y.round() as i32,
            r.w.round() as i32,
            r.h.round() as i32,
        ) {
            return Ok(());
        }
        // No native placement (Linux): place it, then show it as the native path
        // does, since callers leave showing a closed pill in physical pixels to it.
        apply(window, &r, false)?;
        return show_window_now(window);
    }
    apply(window, &r, bounds.logical)
}

fn current_height(state: &tauri::State<'_, PanelHeight>) -> f64 {
    state.0.lock().map(|h| *h).unwrap_or(PANEL_H)
}

fn current_pill_w(state: &tauri::State<'_, PillWidth>) -> f64 {
    state.0.lock().map(|w| *w).unwrap_or(PILL_W)
}

/// Codex's window as it is now; the UI's copy (`bounds`) only as a fallback, since
/// it can lag behind a move.
fn fresh(bounds: WindowInfo) -> WindowInfo {
    platform::gui().codex_window().unwrap_or(bounds)
}

fn current_spot(state: &tauri::State<'_, PillHome>) -> Spot {
    state.0.lock().map(|o| *o).unwrap_or(HOME)
}

#[tauri::command]
fn position_overlay(
    window: WebviewWindow,
    height: tauri::State<'_, PanelHeight>,
    pill_w: tauri::State<'_, PillWidth>,
    home: tauri::State<'_, PillHome>,
    bounds: WindowInfo,
    open: bool,
) -> Result<(), String> {
    // While the panel is open the UI's copy can lag (the follower pauses then).
    let bounds = if open { fresh(bounds) } else { bounds };
    place_at(&window, &bounds, open, current_height(&height), current_pill_w(&pill_w), current_spot(&home))?;
    // For the closed pill on Windows, `place_at` already showed it with SWP_NOACTIVATE.
    // On macOS showing a window also makes it key, so the closed pill is shown only
    // when hidden, and not while the popover is open: taking focus closes it.
    if open || (bounds.logical && may_show_pill(&window)) {
        show_window_now(&window)?;
    }
    Ok(())
}

/// Fit the open panel to its content height (logical px). `width` widens it while an
/// image preview shows (the UI caps it); omitted, the panel has its normal width.
#[tauri::command]
fn resize_panel(
    window: WebviewWindow,
    state: tauri::State<'_, PanelHeight>,
    pill_w: tauri::State<'_, PillWidth>,
    home: tauri::State<'_, PillHome>,
    bounds: WindowInfo,
    height: f64,
    width: Option<f64>,
) -> Result<(), String> {
    let height = height.clamp(120.0, 900.0);
    if let Ok(mut h) = state.0.lock() {
        *h = height;
    }
    if let Some(w) = window.try_state::<PanelWidth>() {
        if let Ok(mut w) = w.0.lock() {
            *w = width.map(|v| v.clamp(PANEL_W, 1200.0)).unwrap_or(PANEL_W);
        }
    }
    let bounds = fresh(bounds);
    place_at(&window, &bounds, true, height, current_pill_w(&pill_w), current_spot(&home))
}

/// Fit the pill's window to the pill's content width (logical px); re-place the
/// closed pill now when its Codex window is known.
#[tauri::command]
fn resize_pill(
    window: WebviewWindow,
    state: tauri::State<'_, PillWidth>,
    home: tauri::State<'_, PillHome>,
    bounds: Option<WindowInfo>,
    width: f64,
) -> Result<(), String> {
    let width = width.clamp(PILL_MIN_W, PILL_MAX_W);
    if let Ok(mut w) = state.0.lock() {
        *w = width;
    }
    match bounds {
        Some(b) => place_at(&window, &fresh(b), false, 0.0, width, current_spot(&home)),
        None => Ok(()),
    }
}

/// One anchor's home for the current pill, in the drag view's coordinates.
/// `shown` is false when that home is off screen (part of Codex is off screen);
/// such an anchor is neither drawn nor picked.
#[derive(serde::Serialize, Debug)]
struct AnchorView {
    id: &'static str,
    x: f64,
    y: f64,
    shown: bool,
}

/// The drag view: the overlay covers the on-screen part of the Codex window
/// (logical px, origin at the overlay's top-left) so the UI can move the pill and
/// show the anchor without moving windows. `codex_*` is the whole Codex window in
/// the same coordinates (the indicator sits on its real edges); the pill's top-left
/// stays within `min_*`..`max_*` (the same limits as at rest), so it never leaves
/// the screen even when Codex partly does.
#[derive(serde::Serialize, Debug)]
struct DragView {
    w: f64,
    h: f64,
    pill_x: f64,
    pill_y: f64,
    codex_x: f64,
    codex_y: f64,
    codex_w: f64,
    codex_h: f64,
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    anchors: Vec<AnchorView>,
    /// The fresh Codex bounds the view was built from (for the UI's later calls).
    bounds: Option<WindowInfo>,
}

#[tauri::command]
fn drag_begin(
    window: WebviewWindow,
    pill_w: tauri::State<'_, PillWidth>,
    home: tauri::State<'_, PillHome>,
    follow: tauri::State<'_, Follow>,
    bounds: WindowInfo,
) -> Result<DragView, String> {
    if let Ok(mut d) = follow.dragging_since.lock() {
        *d = Some(std::time::Instant::now());
    }
    // Read Codex's window now rather than trust the UI's last copy, which can be
    // stale if Codex moved since; the drag's end reuses this reading.
    // Codex is not the active app at this point (pressing the pill activated this
    // one), so ask for Codex's window directly.
    let bounds = fresh(bounds);
    if let Ok(mut b) = follow.drag_bounds.lock() {
        *b = Some(bounds.clone());
    }
    let (area, unit, codex) = frame(&window, &bounds)?;
    let (rect, mut view) = drag_view(area.as_ref(), unit, codex, current_spot(&home), current_pill_w(&pill_w));
    ui_log(format!(
        "drag_begin codex={codex:?} logical={} overlay=({:.0},{:.0},{:.0},{:.0}) view={view:?}",
        bounds.logical, rect.x, rect.y, rect.w, rect.h
    ));
    apply(&window, &rect, bounds.logical)?;
    view.bounds = Some(bounds);
    Ok(view)
}

/// `drag_begin` without the window: the overlay rectangle (Codex ∩ the monitor's
/// usable area) and what the UI needs to draw the drag.
fn drag_view(area: Option<&Area>, unit: f64, codex: (f64, f64, f64, f64), spot: Spot, pill_w: f64) -> (Rect, DragView) {
    let b = layout(area, unit, codex, spot, pill_w, None);
    let (bx, by, bw, bh) = codex;
    let (pw, ph) = (b.pill.w, b.pill.h);
    // Where the pill's top-left may go: inside Codex and `MARGIN` in from the
    // monitor's edges, as `layout` clamps it at rest.
    let (mut lx0, mut ly0, mut lx1, mut ly1) = (bx, by, bx + bw - pw, by + bh - ph);
    // The overlay: the on-screen part of Codex.
    let (mut x0, mut y0, mut x1, mut y1) = (bx, by, bx + bw, by + bh);
    if let Some(a) = area {
        let m = MARGIN * unit;
        let (ax0, ay0, ax1, ay1) = (a.x, a.y, a.x + a.w, a.y + a.h);
        let (ix0, iy0, ix1, iy1) = (x0.max(ax0), y0.max(ay0), x1.min(ax1), y1.min(ay1));
        if ix1 - ix0 >= pw + 2.0 * m && iy1 - iy0 >= ph + 2.0 * m {
            (x0, y0, x1, y1) = (ix0, iy0, ix1, iy1);
            lx0 = lx0.max(ax0 + m);
            ly0 = ly0.max(ay0 + m);
            lx1 = lx1.min(ax1 - m - pw);
            ly1 = ly1.min(ay1 - m - ph);
        } else {
            // Codex (almost) entirely off this monitor: use the monitor itself.
            (x0, y0, x1, y1) = (ax0, ay0, ax1, ay1);
            (lx0, ly0, lx1, ly1) = (ax0 + m, ay0 + m, ax1 - m - pw, ay1 - m - ph);
        }
    }
    // The resting pill is within the limits already; keep both around it regardless.
    lx0 = lx0.min(b.pill.x);
    ly0 = ly0.min(b.pill.y);
    lx1 = lx1.max(b.pill.x).max(lx0);
    ly1 = ly1.max(b.pill.y).max(ly0);
    x0 = x0.min(lx0);
    y0 = y0.min(ly0);
    x1 = x1.max(lx1 + pw);
    y1 = y1.max(ly1 + ph);
    let anchors = Anchor::ALL
        .into_iter()
        .map(|a| {
            let (x, y) = a.home(codex, pw, ph, MARGIN * unit);
            let shown = x >= lx0 - 0.5 && y >= ly0 - 0.5 && x <= lx1 + 0.5 && y <= ly1 + 0.5;
            AnchorView { id: a.id(), x: (x - x0) / unit, y: (y - y0) / unit, shown }
        })
        .collect();
    let rect = Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0, unit };
    let local = |v: f64, o: f64| (v - o) / unit;
    let view = DragView {
        w: rect.w / unit,
        h: rect.h / unit,
        pill_x: local(b.pill.x, x0),
        pill_y: local(b.pill.y, y0),
        codex_x: local(bx, x0),
        codex_y: local(by, y0),
        codex_w: bw / unit,
        codex_h: bh / unit,
        min_x: local(lx0, x0),
        min_y: local(ly0, y0),
        max_x: local(lx1, x0),
        max_y: local(ly1, y0),
        anchors,
        bounds: None,
    };
    (rect, view)
}

/// End a drag: keep `anchor` and the pill's offset (logical px) from its home,
/// save them, and shrink the overlay back to the pill.
#[tauri::command]
fn drag_end(
    window: WebviewWindow,
    pill_w: tauri::State<'_, PillWidth>,
    home: tauri::State<'_, PillHome>,
    follow: tauri::State<'_, Follow>,
    bounds: WindowInfo,
    anchor: Option<String>,
    dx: f64,
    dy: f64,
) -> Result<(), String> {
    let bounds = follow.drag_bounds.lock().ok().and_then(|mut b| b.take()).unwrap_or(bounds);
    let mut spot = current_spot(&home);
    if let Some(a) = anchor.as_deref().and_then(Anchor::from_id) {
        if dx.is_finite() && dy.is_finite() {
            spot = Spot { anchor: a, offset: (dx, dy) };
        }
    }
    let placed = boxes(&window, &bounds, spot, current_pill_w(&pill_w), None).and_then(|b| {
        let spot = Spot { anchor: spot.anchor, offset: b.offset };
        if let Ok(mut o) = home.0.lock() {
            *o = spot;
        }
        save_spot(spot);
        apply(&window, &padded(&b.pill, PILL_PAD), bounds.logical)
    });
    // Always end the drag, even if placing failed, so the follower resumes.
    if let Ok(mut d) = follow.dragging_since.lock() {
        *d = None;
    }
    // Pressing the pill made this app the active one; hand focus back to Codex,
    // as closing the panel does, so the user can keep typing there.
    std::thread::spawn(|| {
        let _ = platform::gui().activate_codex();
    });
    placed
}

/// Keep the closed pill synced with Codex:
/// - follows Codex moves/resizes smoothly (33 ms while moving, 80 ms while visible);
/// - hides the pill promptly (~80 ms) when Codex is minimized or covered by another
///   app, without waiting on WebView2's throttled 1.2 s JS poll.
/// Codex lists a session that ran inside auto-resume only when its window next
/// becomes active. When one finishes while Codex is in front, take focus briefly and
/// give it back, but only once the user has paused (no input for `IDLE_SECS`), so
/// typing in Codex is never cut off. If Codex isn't in front, nothing is needed: it
/// refreshes when the user switches to it.
fn start_codex_refresher(app: tauri::AppHandle) {
    use std::time::Duration;
    const IDLE_SECS: f64 = 5.0;
    const AWAY: Duration = Duration::from_millis(1500);
    std::thread::spawn(move || {
        let gui = platform::gui();
        let mut seen = chrono::Utc::now();
        let mut pending = false;
        loop {
            std::thread::sleep(Duration::from_secs(2));
            if let Ok(runs) = service::recent_sessions() {
                let newest = runs
                    .iter()
                    .filter(|r| {
                        r.outcome == "completed"
                            && r.transport.as_deref().is_some_and(|t| t.starts_with("standalone"))
                    })
                    .map(|r| r.finished_at)
                    .max();
                if let Some(t) = newest.filter(|t| *t > seen) {
                    seen = t;
                    pending = true;
                    diag("Codex refresh: a session finished inside auto-resume");
                }
            }
            if !pending {
                continue;
            }
            if !gui.codex_is_frontmost() {
                diag("Codex refresh: not needed, Codex is not in front");
                pending = false;
                continue;
            }
            if gui.user_idle_secs().is_some_and(|s| s >= IDLE_SECS) {
                let follow = app.state::<Follow>();
                let own = app.get_webview_window("main").map(|w| raw_hwnd(&w)).unwrap_or(0);
                follow.bouncing.store(true, Ordering::SeqCst);
                let done = gui.bounce_codex_focus(own, AWAY);
                follow.bouncing.store(false, Ordering::SeqCst);
                diag(&format!("Codex refresh by focus: {}", if done { "done" } else { "not done" }));
                pending = false;
            }
        }
    });
}

fn start_follower(app: tauri::AppHandle) {
    use std::time::{Duration, Instant};
    std::thread::spawn(move || {
        let mut last: Option<(i32, i32, i32, i32)> = None;
        let mut fast_until = Instant::now();
        let mut away_since: Option<Instant> = None;
        let mut match_note: Option<String> = None;
        loop {
            let now = Instant::now();
            // How Codex's window is recognised (Windows), logged when it changes.
            let note = platform::gui().codex_match_note();
            if note.is_some() && note != match_note {
                diag(&format!("Codex window: {}", note.as_deref().unwrap_or("")));
                match_note = note;
            }
            let follow = app.state::<Follow>();
            let dragging = follow
                .dragging_since
                .lock()
                .map(|d| d.is_some_and(|t| t.elapsed() < Duration::from_secs(30)))
                .unwrap_or(false);
            let Some(window) = app.get_webview_window("main") else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            let visible = window.is_visible().unwrap_or(false);
            let sleep_ms = if now < fast_until {
                33
            } else if visible {
                80
            } else {
                180
            };
            std::thread::sleep(Duration::from_millis(sleep_ms));

            if dragging || follow.bouncing.load(Ordering::Relaxed) {
                last = None;
                continue;
            }
            if follow.panel_open.load(Ordering::Relaxed)
                && (follow.picking.load(Ordering::Relaxed)
                    || follow.dropbox.load(Ordering::Relaxed)
                    || follow.restarting.load(Ordering::Relaxed))
            {
                away_since = None;
                continue;
            }
            if follow.panel_open.load(Ordering::Relaxed) {
                last = None;
                // The open panel steps aside, unsaved text and all, while another
                // app is in front, and comes back when Codex does. The short grace
                // covers the moment focus passes from Codex to the opening panel.
                if let Some(b) = platform::gui().active_window() {
                    away_since = None;
                    if !visible {
                        let h = current_height(&app.state::<PanelHeight>());
                        let pill_w = current_pill_w(&app.state::<PillWidth>());
                        let spot = current_spot(&app.state::<PillHome>());
                        if place_at(&window, &b, true, h, pill_w, spot).is_ok() {
                            let _ = show_window_now(&window);
                        }
                    }
                } else if visible
                    && !overlay_is_foreground(&window, app.try_state::<OverlayFocus>().as_deref())
                    // The popover in front is this app too, not another app.
                    && !popover::is_open(&app)
                {
                    let since = *away_since.get_or_insert(now);
                    if since.elapsed() >= Duration::from_millis(300) {
                        let _ = hide_window_now(&window);
                        away_since = None;
                    }
                } else {
                    away_since = None;
                }
                continue;
            }
            away_since = None;
            if let Some(b) = platform::gui().active_window() {
                let key = (b.x, b.y, b.width, b.height);
                if visible && last == Some(key) {
                    continue;
                }
                let first = last.is_none();
                last = Some(key);
                if !first {
                    fast_until = Instant::now() + Duration::from_millis(1500);
                }
                let pill_w = current_pill_w(&app.state::<PillWidth>());
                let spot = current_spot(&app.state::<PillHome>());
                if place_at(&window, &b, false, 0.0, pill_w, spot).is_ok() {
                    // On Windows `place_at` already showed it (SWP_NOACTIVATE). On macOS show
                    // it here too: otherwise a pill hidden in passing (Codex not yet in
                    // front right after the panel closes) waits for the UI's slower poll.
                    if b.logical && may_show_pill(&window) {
                        join_all_spaces(&window);
                        let _ = window.show();
                    }
                    let _ = app.emit("codex-bounds", &b);
                }
            } else if visible {
                last = None;
                // Hide promptly when Codex is minimized or another app is in front,
                // unless the user is actively clicking our own overlay window.
                let focus = app.try_state::<OverlayFocus>();
                if !overlay_is_foreground(&window, focus.as_deref()) {
                    let _ = hide_window_now(&window);
                }
            } else {
                last = None;
            }
        }
    });
}

#[tauri::command]
fn hide_overlay(
    window: WebviewWindow,
    focus: tauri::State<'_, OverlayFocus>,
) -> Result<(), String> {
    // A poll must never hide the window that currently owns OS foreground focus:
    // that is the window receiving the user's click.
    if overlay_is_foreground(&window, Some(&focus)) {
        ui_log("hide skipped: overlay focused".into());
        return Ok(());
    }
    ui_log("hide executed".into());
    hide_window_now(&window)
}

/// Where the pill sits inside the open panel's window (logical px), so the UI can
/// morph one into the other in place.
#[derive(serde::Serialize)]
struct PillOffset {
    x: f64,
    y: f64,
}

#[tauri::command]
fn toggle_panel(
    window: WebviewWindow,
    state: tauri::State<'_, PanelHeight>,
    pill_state: tauri::State<'_, PillWidth>,
    home: tauri::State<'_, PillHome>,
    follow: tauri::State<'_, Follow>,
    open: bool,
    bounds: Option<WindowInfo>,
    height: Option<f64>,
) -> Result<Option<PillOffset>, String> {
    follow.panel_open.store(open, Ordering::Relaxed);
    if !open {
        follow.dropbox.store(false, Ordering::Relaxed);
        // Only place back on a live, non-minimized Codex window; never fall back
        // to stale bounds (which can clamp to the top-left corner when minimized).
        match platform::gui().codex_window() {
            Some(b) => {
                place_at(&window, &b, false, 0.0, current_pill_w(&pill_state), current_spot(&home))?;
                let _ = platform::gui().activate_codex();
            }
            None => hide_window_now(&window)?,
        }
        return Ok(None);
    }
    let b = bounds
        .map(fresh)
        .or_else(|| platform::gui().codex_window())
        .ok_or_else(|| "No active Codex window to anchor to.".to_string())?;
    let h = height.unwrap_or_else(|| current_height(&state)).clamp(120.0, 900.0);
    if let Ok(mut s) = state.0.lock() {
        *s = h;
    }
    if let Some(open_h) = window.try_state::<OpenHeight>() {
        if let Ok(mut s) = open_h.0.lock() {
            *s = h;
        }
    }
    let pill_w = current_pill_w(&pill_state);
    if let Some(w) = window.try_state::<PanelWidth>() {
        if let Ok(mut w) = w.0.lock() {
            *w = PANEL_W;
        }
    }
    let placed = boxes(&window, &b, current_spot(&home), pill_w, Some(PanelSize { w: PANEL_W, h, anchor_h: h }))?;
    let pill = placed.pill;
    let panel = padded(placed.panel.as_ref().ok_or("no panel box")?, PAD);
    let (pw, ph) = (panel.w / panel.unit, panel.h / panel.unit);
    apply(&window, &panel, b.logical)?;
    show_window_now(&window)?;
    window.set_focus().map_err(|e| e.to_string())?;
    let u = panel.unit;
    Ok(Some(PillOffset {
        x: ((pill.x - panel.x) / u).clamp(0.0, (pw - pill_w).max(0.0)),
        y: ((pill.y - panel.y) / u).clamp(0.0, (ph - PILL_H).max(0.0)),
    }))
}

#[tauri::command]
fn ui_locale() -> String {
    stored_locale()
}

/// One locale file's JSON text (see ui/locales/README.md).
#[tauri::command]
fn locale_strings(tag: String) -> Result<&'static str, String> {
    LOCALE_FILES
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, text)| *text)
        .ok_or_else(|| format!("no locale {tag}"))
}

/// The shell's own dialogs' labels (update, quit while a session runs), from the
/// UI's locale file.
#[tauri::command]
fn set_tray_labels(app: tauri::AppHandle, labels: HashMap<String, String>) {
    if let Some(state) = app.try_state::<TrayLabels>() {
        if let Ok(mut m) = state.0.lock() {
            *m = labels;
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(menu) = app.try_state::<LinuxTrayMenu>() {
        let _ = menu.open.set_text(label(&app, "tray.open", "Show auto-resume"));
        let _ = menu.quit.set_text(label(&app, "tray.quit", "Quit"));
    }
}

/// Linux: the tray's menu items, relabelled when the language changes.
#[cfg(target_os = "linux")]
struct LinuxTrayMenu {
    open: tauri::menu::MenuItem<tauri::Wry>,
    quit: tauri::menu::MenuItem<tauri::Wry>,
}

/// The project's page: the only link the app opens (allowed by the policy gate).
const SITE: &str = auto_resume::WEBSITE;

fn setup_tray(app: &mut tauri::App) -> tauri::Result<()> {
    // macOS: a black-on-transparent template glyph that the menu bar recolours
    // for light/dark. Elsewhere template images are ignored and a black glyph
    // would vanish on a dark taskbar, so the coloured app icon is used.
    #[cfg(target_os = "macos")]
    let (icon, template) = (
        tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?,
        true,
    );
    #[cfg(not(target_os = "macos"))]
    let (icon, template) = (
        tauri::image::Image::from_bytes(include_bytes!("../icons/tray-color.png"))?,
        false,
    );
    // No menu: either click opens the popover (settings and actions).
    let builder = TrayIconBuilder::with_id("main")
        .icon(icon)
        .icon_as_template(template)
        .tooltip("auto-resume")
        .on_tray_icon_event(|tray, event| popover::on_tray_event(tray.app_handle(), event));
    // Linux (AppIndicator): an icon without a menu may not show at all, and clicks
    // aren't reported, so a short menu opens the popover instead. Its labels come
    // from the page once it has loaded the language (set_tray_labels).
    #[cfg(target_os = "linux")]
    let builder = {
        use tauri::menu::{Menu, MenuItem};
        let handle = app.handle();
        let open = MenuItem::with_id(handle, "open", label(handle, "tray.open", "Show auto-resume"), true, None::<&str>)?;
        let quit = MenuItem::with_id(handle, "quit", label(handle, "tray.quit", "Quit"), true, None::<&str>)?;
        let menu = Menu::with_items(handle, &[&open, &quit])?;
        app.manage(LinuxTrayMenu { open, quit });
        builder.menu(&menu).on_menu_event(|app, event| match event.id().as_ref() {
            "open" => popover::open_by_pointer(app),
            // As the popover's Quit: a new session running inside this app would
            // stop, so the popover asks first.
            "quit" if auto_resume::codex::standalone_sessions_running() > 0 => popover::open_by_pointer(app),
            "quit" => app.exit(0),
            _ => {}
        })
    };
    let tray = builder.build(app)?;
    // The tray is reference-counted; drop would remove it. Keep it for the app.
    app.manage(tray);
    Ok(())
}

/// Put the pill back at its default spot.
fn reset_position(app: &tauri::AppHandle) {
    if let Some(home) = app.try_state::<PillHome>() {
        if let Ok(mut o) = home.0.lock() {
            *o = HOME;
        }
    }
    save_spot(HOME);
    // Re-place immediately instead of waiting for the next 1.2s JS poll.
    if let (Some(window), Some(b)) = (
        app.get_webview_window("main"),
        platform::gui().codex_window(),
    ) {
        let open = app
            .try_state::<Follow>()
            .is_some_and(|f| f.panel_open.load(Ordering::Relaxed));
        let h = app
            .try_state::<PanelHeight>()
            .and_then(|s| s.0.lock().ok().map(|v| *v))
            .unwrap_or(PANEL_H);
        let pw = app
            .try_state::<PillWidth>()
            .and_then(|s| s.0.lock().ok().map(|v| *v))
            .unwrap_or(PILL_W);
        // Bring Codex forward either way: the tray popover had the focus, so an open
        // panel has stepped aside and only returns with Codex.
        let _ = platform::gui().activate_codex();
        let _ = place_at(&window, &b, open, h, pw, HOME);
        let _ = app.emit("codex-bounds", &b);
    }
}

fn start_scheduler() {
    std::thread::Builder::new()
        .name("auto-resume-scheduler".into())
        .spawn(|| {
            if let Err(e) = auto_resume::scheduler::run_loop(30, false) {
                eprintln!("[scheduler] stopped: {e:#}");
            }
        })
        .expect("spawn scheduler thread");
}


mod popover;
mod update;

/// macOS: About as a native alert showing the app bundle's icon (the generic
/// dialog shows a placeholder icon for this menu-bar app). Runs the alert on the
/// main thread and waits for it. `Some(true)` = the first button (`ok`).
fn main() {
    started();
    // Started by the macOS updater: the previous copy is still quitting, so wait
    // (up to 10 s) for it to let go of the single-instance lock.
    let after_update = std::env::args().any(|a| a == "--after-update");
    let mut locked = platform::gui().acquire_single_instance();
    let waited = std::time::Instant::now();
    while !locked && after_update && waited.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(200));
        locked = platform::gui().acquire_single_instance();
    }
    if !locked {
        diag("another copy is already running: exiting");
        eprintln!("auto-resume desktop is already running.");
        // Without this a newer copy (an update, a test build) exits silently and the
        // old one keeps running, which looks as if the new one changed nothing.
        platform::gui().tell_already_running(
            "auto-resume is already running (its icon is in the notification area).\n\n\
             To start this copy instead, click that icon and choose Quit, then open this one again.",
        );
        std::process::exit(0);
    }
    // Version only: the executable's path can contain the user's account name.
    diag(&format!("start {}", auto_resume::version_label()));
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            ui_log,
            heartbeat,
            active_codex_window,
            detect_active,
            reset_info,
            queue_prompt,
            list_schedules,
            list_skills,
            list_mcp,
            list_projects,
            list_models,
            recent_sessions,
            clear_recent_sessions,
            codex_app_state,
            restart_codex,
            update_schedule,
            inspect_attachments,
            pick_attachments,
            set_dropbox,
            attachment_image,
            reveal_file,
            cancel_schedule,
            position_overlay,
            hide_overlay,
            toggle_panel,
            resize_panel,
            resize_pill,
            drag_begin,
            drag_end,
            ui_locale,
            ui_theme,
            locale_strings,
            set_tray_labels,
            popover::popover_state,
            popover::popover_set,
            popover::popover_action,
            popover::popover_check_updates,
            popover::popover_update,
            popover::popover_pick_projectless,
            popover::popover_resize,
        ])
        .setup(|app| {
            // Menu-bar accessory: no Dock icon, even for the raw executable
            // (the .app bundle also sets LSUIElement). GUI-only, so it lives
            // here rather than in the shared platform layer the CLI links.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            if let Some(w) = app.get_webview_window("main") {
                // A panel, so it can show on Codex's full-screen Space too.
                #[cfg(target_os = "macos")]
                {
                    let ok = w.ns_window().is_ok_and(|ns| platform::gui().make_overlay_panel(ns));
                    diag(if ok { "overlay is a panel" } else { "overlay could not become a panel" });
                }
                join_all_spaces(&w);
            }

            let focused = Arc::new(AtomicBool::new(false));
            app.manage(OverlayFocus(focused.clone()));
            app.manage(PanelHeight(Mutex::new(PANEL_H)));
            app.manage(OpenHeight(Mutex::new(PANEL_H)));
            app.manage(PanelWidth(Mutex::new(PANEL_W)));
            app.manage(PillWidth(Mutex::new(PILL_W)));
            app.manage(PillHome(Mutex::new(stored_spot())));
            app.manage(TrayLabels(Mutex::new(HashMap::new())));
            app.manage(Follow::default());
            if let Some(w) = app.get_webview_window("main") {
                let focused = focused.clone();
                let handle = app.handle().clone();
                let win = w.clone();
                w.on_window_event(move |event| match event {
                    WindowEvent::Focused(value) => focused.store(*value, Ordering::Relaxed),
                    // Files dropped on the open panel become attachments; entering and
                    // leaving light up the drop box.
                    WindowEvent::DragDrop(drop) => {
                        let open = handle.try_state::<Follow>().is_some_and(|f| f.panel_open.load(Ordering::Relaxed));
                        if open {
                            match drop {
                                tauri::DragDropEvent::Enter { paths, .. } => {
                                    let _ = handle.emit("files-dragging", paths.len());
                                }
                                tauri::DragDropEvent::Leave => {
                                    let _ = handle.emit("files-dragging", 0usize);
                                }
                                tauri::DragDropEvent::Drop { paths, .. } => {
                                    let _ = handle.emit("files-dragging", 0usize);
                                    let paths: Vec<String> =
                                        paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                                    let _ = handle.emit("files-dropped", paths);
                                    // A drop leaves Finder / Explorer in front, so the drop box
                                    // would get no hover (no ×) and no Esc. Take focus while it
                                    // is open: the user's next step is here.
                                    if handle.try_state::<Follow>().is_some_and(|f| f.dropbox.load(Ordering::Relaxed)) {
                                        let _ = win.set_focus();
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                });
            }
            popover::create(app)?;
            setup_tray(app)?;
            apply_theme(app.handle());
            // Keep "Open at login" pointing at this copy of the app if it moved.
            if let Ok(exe) = std::env::current_exe() {
                let p = platform::gui();
                if p.login_item_enabled() {
                    let _ = p.set_login_item(true, &exe);
                }
            }
            // Download folders left by an earlier in-app update (temp folder).
            std::thread::spawn(update::remove_leftovers);
            start_scheduler();
            start_follower(app.handle().clone());
            start_codex_refresher(app.handle().clone());
            start_watchdog(app.handle().clone());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("run auto-resume desktop");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_image_queue_api_becomes_a_message_key() {
        let e = anyhow::Error::new(auto_resume::codex::ImageQueueUnsupported("method not found".into()));
        assert_eq!(save_error(e), "i18n:attach.images_unsupported");
        assert_eq!(save_error(anyhow::anyhow!("the message is empty")), "the message is empty");
    }

    #[test]
    fn silence_counts_only_since_the_ui_came_on_screen() {
        // Beat at 5 s, hidden (and suspended) until 600 s: just shown, not silent.
        assert_eq!(silent_on_screen_ms(600_000, 5_000, 600_000), 0);
        assert_eq!(silent_on_screen_ms(611_000, 5_000, 600_000), 11_000);
        // On screen all along: since the last beat.
        assert_eq!(silent_on_screen_ms(20_000, 15_000, 1_000), 5_000);
        // No beat yet: since it was shown.
        assert_eq!(silent_on_screen_ms(12_000, 0, 1_000), 11_000);
        // A beat that lands between the reads doesn't wrap around.
        assert_eq!(silent_on_screen_ms(20_000, 20_500, 1_000), 0);
    }

    fn top(offset: (f64, f64)) -> Spot {
        Spot { anchor: Anchor::TopCenter, offset }
    }

    const SCREEN: Area = Area { x: 0.0, y: 25.0, w: 1440.0, h: 875.0, scale: 2.0 };
    const CODEX: (f64, f64, f64, f64) = (100.0, 60.0, 1100.0, 780.0);

    #[test]
    fn a_wider_preview_panel_stays_centred_on_the_pill_and_on_screen() {
        let size = PanelSize { w: 640.0, h: 500.0, anchor_h: 300.0 };
        let b = layout(Some(&SCREEN), 1.0, CODEX, top((0.0, 0.0)), 140.0, Some(size));
        let p = b.panel.unwrap();
        assert_eq!(p.w, 640.0);
        assert_eq!(p.x + p.w / 2.0, b.pill.x + b.pill.w / 2.0);
        // At the right edge (the default spot), it is pushed back inside the screen.
        let b = layout(Some(&SCREEN), 1.0, CODEX, HOME, 140.0, Some(size));
        let p = b.panel.unwrap();
        assert!(p.x + p.w <= SCREEN.x + SCREEN.w - MARGIN + 0.01, "x {} w {}", p.x, p.w);
    }

    #[test]
    fn default_is_the_middle_of_the_right_edge() {
        let b = layout(Some(&SCREEN), 1.0, CODEX, HOME, 140.0, None);
        assert_eq!((b.pill.x, b.pill.y), (100.0 + 1100.0 - 140.0 - MARGIN, 60.0 + (780.0 - PILL_H) / 2.0));
    }

    #[test]
    fn top_centre_sits_in_the_title_bar() {
        let b = layout(Some(&SCREEN), 1.0, CODEX, top((0.0, 0.0)), 140.0, None);
        assert_eq!((b.pill.x, b.pill.y), (100.0 + (1100.0 - 140.0) / 2.0, 60.0 + MARGIN));
        assert_eq!(b.offset, (0.0, 0.0));
    }

    #[test]
    fn offset_follows_window_and_stays_inside_it() {
        let b = layout(Some(&SCREEN), 1.0, CODEX, top((200.0, 300.0)), 140.0, None);
        assert_eq!((b.pill.x, b.pill.y), (580.0 + 200.0, 72.0 + 300.0));
        let moved = layout(Some(&SCREEN), 1.0, (300.0, 100.0, 1100.0, 780.0), top((200.0, 300.0)), 140.0, None);
        assert_eq!((moved.pill.x - b.pill.x, moved.pill.y - b.pill.y), (200.0, 40.0));
        // Dragged far past the right edge: clamped to the window, and the offset
        // in effect says so (that is what gets saved).
        let far = layout(Some(&SCREEN), 1.0, CODEX, top((5000.0, 0.0)), 140.0, None);
        assert_eq!(far.pill.x, 100.0 + 1100.0 - 140.0);
        assert_eq!(far.offset, (1100.0 - 140.0 - 480.0, 0.0));
    }

    #[test]
    fn panel_opens_down_from_a_high_pill_and_up_from_a_low_one() {
        let high = layout(Some(&SCREEN), 1.0, CODEX, top((0.0, 0.0)), 140.0, Some(PanelSize::fixed(300.0)));
        let p = high.panel.unwrap();
        assert_eq!(p.y, high.pill.y);
        assert_eq!(p.x + p.w / 2.0, high.pill.x + high.pill.w / 2.0);
        let low = layout(Some(&SCREEN), 1.0, CODEX, top((0.0, 700.0)), 140.0, Some(PanelSize::fixed(300.0)));
        let p = low.panel.unwrap();
        assert_eq!(p.y + p.h, low.pill.y + low.pill.h);
    }

    #[test]
    fn a_growing_panel_keeps_its_top_and_extends_down() {
        for offset in [(0.0, 0.0), (0.0, 500.0)] {
            let opened = layout(Some(&SCREEN), 1.0, CODEX, top(offset), 140.0, Some(PanelSize::fixed(300.0)));
            let grown = layout(Some(&SCREEN), 1.0, CODEX, top(offset), 140.0, Some(PanelSize { w: PANEL_W, h: 380.0, anchor_h: 300.0 }));
            let (a, b) = (opened.panel.unwrap(), grown.panel.unwrap());
            assert_eq!(b.y, a.y, "top stays put (offset {offset:?})");
            assert_eq!(b.h, 380.0);
        }
        // Near the screen's bottom edge it moves up only as far as needed.
        let low = layout(Some(&SCREEN), 1.0, CODEX, top((0.0, 700.0)), 140.0, Some(PanelSize { w: PANEL_W, h: 600.0, anchor_h: 300.0 }));
        let p = low.panel.unwrap();
        assert!(p.y + p.h <= SCREEN.y + SCREEN.h - MARGIN);
    }

    #[test]
    fn physical_units_scale_the_offset() {
        let screen = Area { x: 0.0, y: 0.0, w: 2880.0, h: 1800.0, scale: 2.0 };
        let codex = (200.0, 120.0, 2200.0, 1560.0);
        let b = layout(Some(&screen), 2.0, codex, top((100.0, 50.0)), 140.0, None);
        assert_eq!(b.pill.w, 280.0);
        assert_eq!(b.offset, (100.0, 50.0));
    }

    #[test]
    fn panel_stays_on_screen() {
        // Pill pushed against the right screen edge: the wider panel shifts left.
        let codex = (900.0, 60.0, 540.0, 780.0);
        let b = layout(Some(&SCREEN), 1.0, codex, top((1000.0, 0.0)), 140.0, Some(PanelSize::fixed(300.0)));
        let p = b.panel.unwrap();
        assert!(p.x + p.w <= SCREEN.x + SCREEN.w - MARGIN);
    }

    #[test]
    fn middle_anchors_sit_halfway_down_the_side_edges() {
        let left = layout(Some(&SCREEN), 1.0, CODEX, Spot { anchor: Anchor::MiddleLeft, offset: (0.0, 0.0) }, 140.0, None);
        assert_eq!((left.pill.x, left.pill.y), (100.0 + MARGIN, 60.0 + (780.0 - PILL_H) / 2.0));
        let right = layout(Some(&SCREEN), 1.0, CODEX, Spot { anchor: Anchor::MiddleRight, offset: (0.0, 0.0) }, 140.0, None);
        assert_eq!(right.pill.x, 100.0 + 1100.0 - 140.0 - MARGIN);
        assert_eq!(right.pill.y, left.pill.y);
    }

    #[test]
    fn bottom_anchor_follows_the_bottom_edge() {
        let spot = Spot { anchor: Anchor::BottomCenter, offset: (0.0, -60.0) };
        let b = layout(Some(&SCREEN), 1.0, CODEX, spot, 140.0, None);
        assert_eq!(b.pill.y, 60.0 + 780.0 - PILL_H - MARGIN - 60.0);
        let taller = layout(Some(&SCREEN), 1.0, (100.0, 60.0, 1100.0, 820.0), spot, 140.0, None);
        assert_eq!(taller.pill.y - b.pill.y, 40.0);
        // Low on the screen: the panel opens upward.
        let open = layout(Some(&SCREEN), 1.0, CODEX, spot, 140.0, Some(PanelSize::fixed(300.0)));
        let p = open.panel.unwrap();
        assert_eq!(p.y + p.h, open.pill.y + open.pill.h);
    }

    #[test]
    fn anchor_ids_round_trip_and_old_presets_still_load() {
        for a in Anchor::ALL {
            assert_eq!(Anchor::from_id(a.id()), Some(a));
        }
        assert_eq!(Anchor::from_id("top-center"), Some(Anchor::TopCenter));
        assert_eq!(Anchor::from_id("above"), None);
    }

    #[test]
    fn pill_stays_on_screen_when_codex_is_partly_off_it() {
        // Codex pushed half past the left and bottom screen edges.
        let codex = (-600.0, 500.0, 1100.0, 780.0);
        for anchor in Anchor::ALL {
            for offset in [(0.0, 0.0), (-5000.0, 5000.0), (5000.0, -5000.0)] {
                let b = layout(Some(&SCREEN), 1.0, codex, Spot { anchor, offset }, 140.0, Some(PanelSize::fixed(300.0)));
                for r in [&b.pill, b.panel.as_ref().unwrap()] {
                    assert!(r.x >= SCREEN.x + MARGIN && r.x + r.w <= SCREEN.x + SCREEN.w - MARGIN, "{anchor:?} {offset:?}");
                    assert!(r.y >= SCREEN.y + MARGIN && r.y + r.h <= SCREEN.y + SCREEN.h - MARGIN, "{anchor:?} {offset:?}");
                }
            }
        }
    }

    #[test]
    fn drag_view_covers_only_the_on_screen_part() {
        let codex = (-600.0, 500.0, 1100.0, 780.0);
        let (r, v) = drag_view(Some(&SCREEN), 1.0, codex, HOME, 140.0);
        assert_eq!((r.x, r.y), (SCREEN.x, 500.0));
        assert_eq!(r.x + r.w, 500.0);
        assert_eq!(r.y + r.h, SCREEN.y + SCREEN.h);
        // Codex's real edges, in view coordinates (partly outside the view).
        assert_eq!((v.codex_x, v.codex_y, v.codex_w, v.codex_h), (-600.0, 0.0, 1100.0, 780.0));
        // The pill's limits keep it on screen and inside Codex.
        assert_eq!((v.min_x, v.max_x), (MARGIN, 500.0 - 140.0));
        assert_eq!(v.max_y, SCREEN.y + SCREEN.h - MARGIN - PILL_H - 500.0);
        assert!(v.pill_x >= v.min_x && v.pill_x <= v.max_x && v.pill_y >= v.min_y && v.pill_y <= v.max_y);
        let shown: Vec<_> = v.anchors.iter().filter(|a| a.shown).map(|a| a.id).collect();
        assert_eq!(shown, vec!["top-right"]);
        // Fully on screen: the view is the Codex window and all anchors show.
        let (r, v) = drag_view(Some(&SCREEN), 1.0, CODEX, HOME, 140.0);
        assert_eq!((r.x, r.y, r.w, r.h), CODEX);
        assert_eq!((v.codex_x, v.codex_y, v.codex_w, v.codex_h), (0.0, 0.0, 1100.0, 780.0));
        assert!(v.anchors.iter().all(|a| a.shown));
        // Maximized Codex: the overlay is the work area itself, the edges are Codex's.
        let max = (SCREEN.x, SCREEN.y, SCREEN.w, SCREEN.h);
        let (r, v) = drag_view(Some(&SCREEN), 1.0, max, HOME, 140.0);
        assert_eq!((r.x, r.y, r.w, r.h), max);
        assert_eq!((v.codex_x, v.codex_y), (0.0, 0.0));
    }

    #[test]
    fn pill_glides_across_adjacent_monitors_without_bezel_stall() {
        let left = Area { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0, scale: 1.0 };
        let right = Area { x: 1920.0, y: 0.0, w: 2560.0, h: 1440.0, scale: 1.0 };
        let areas = [left, right];
        // Codex center is still on the left monitor (x=1000..2100 -> center 1550),
        // while a right-anchored pill is already inside the right monitor (x ~ 1948).
        let codex = (1000.0, 100.0, 1100.0, 780.0);
        let spot = Spot { anchor: Anchor::TopRight, offset: (0.0, 0.0) };
        let b = layout_multi(&areas, false, 1.0, codex, spot, 140.0, None);
        assert!(
            b.pill.x >= 1920.0,
            "pill should glide into right monitor rather than stalling at left monitor's right edge (got {})",
            b.pill.x
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_task_dialog_resolves_with_tauri_manifest() {
        assert!(
            auto_resume::platform::windows::task_dialog_available(),
            "Tauri embeds a Common Controls v6 manifest, so TaskDialogIndirect must resolve"
        );
    }
}
