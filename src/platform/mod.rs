//! The only OS-dependent layer.
//!
//! Business logic (scheduler, queue client, matcher) must not call `cfg!` or
//! shell out to OS tools directly. Add a new OS by implementing [`Platform`]
//! (and [`GuiPlatform`] for the desktop app) and registering it in [`current`]
//! and [`gui`].
//!
//! The command-line tools use only [`current`]. Desktop-only services (dialogs,
//! the overlay window, self-update) are in [`GuiPlatform`], built only with the
//! `gui` feature that the desktop app turns on.

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub mod fallback;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
mod uia;
#[cfg(windows)]
pub mod windows;

/// How this copy of the desktop app can replace itself with a newer release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfUpdate {
    /// Installed by the setup program: the new setup program upgrades it.
    Installer,
    /// An app bundle this user may update: in place when the bundle is theirs, or
    /// by swapping it within a folder they may write to.
    AppBundle(PathBuf),
}

/// A frontmost Codex window in screen coordinates. `logical` is true when
/// the platform reports points (macOS Accessibility), false for physical pixels.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub logical: bool,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub enum TitleProbe {
    Available(String),
    Unavailable(String),
}

/// What the header reader may collect. Only text in the top band or
/// inside a toolbar is returned, so message text further down is never read into
/// memory beyond the comparison of its position.
#[derive(Debug, Clone)]
pub struct UiQuery {
    /// Height of the top band, in points/DIPs from the window's top edge.
    pub band: f64,
    /// Skip list subtrees entirely (the sidebar's chat rows).
    pub skip_lists: bool,
    pub max_elements: usize,
    pub max_depth: usize,
}

/// One text-bearing element near the top of the Codex window.
#[derive(Debug, Clone, Serialize)]
pub struct UiText {
    pub text: String,
    /// Platform-neutral role: "text", "textfield", "heading", "button", "link", "other".
    pub role: String,
    /// Top edge relative to the window's top, in points/DIPs.
    pub y: f64,
    /// Height in points/DIPs. Off-screen (scrolled-away) elements report ~0.
    pub height: f64,
    /// Inside an element with the toolbar role.
    pub in_toolbar: bool,
    /// Document (pre-order) position, for tie-breaking by reading order.
    pub order: usize,
}

/// The header reader's result for the Codex window.
#[derive(Debug, Clone, Serialize)]
pub enum UiProbe {
    Available {
        window_title: Option<String>,
        /// Title of the web content (the page title).
        page_title: Option<String>,
        texts: Vec<UiText>,
        visited: usize,
        millis: u64,
    },
    Unavailable(String),
}

/// A keep-awake assertion. `ensure(None)` releases it.
pub trait KeepAwake: Send {
    fn ensure(&mut self, until: Option<DateTime<Utc>>) -> Result<bool>;
    fn stop(&mut self);
}

/// OS services used by both the command-line tool and the desktop app. Keep
/// this the only place that knows about process names, Accessibility/Windows
/// APIs, power management, and path roots. Desktop-only services are in
/// [`GuiPlatform`].
pub trait Platform: Send + Sync {
    fn name(&self) -> &'static str;
    fn app_running(&self) -> bool;
    fn app_process_names(&self) -> Vec<String>;
    fn focused_window_title(&self) -> TitleProbe;
    /// Whether the window title can name the chat. False where it is static
    /// (Windows: always the app name), so detection uses the header only.
    fn title_names_chat(&self) -> bool {
        true
    }
    /// Read text near the top of Codex's focused window through the OS
    /// accessibility API (read-only). See [`UiQuery`].
    fn focused_window_ui(&self, _query: &UiQuery) -> UiProbe {
        UiProbe::Unavailable("reading the chat header is not implemented on this platform yet".into())
    }
    /// The frontmost Codex window, or None when Codex is not the active app.
    fn active_window(&self) -> Option<WindowInfo>;
    /// Codex's current window even while another app is in front (e.g. this
    /// overlay, right after the user clicked it). For keeping the overlay on
    /// Codex as it moves; whether to show the overlay still goes by
    /// `active_window`. Read-only, like `active_window`.
    fn codex_window(&self) -> Option<WindowInfo> {
        self.active_window()
    }
    /// Whether the desktop app is set to open at login (opt-in from its tray menu).
    fn login_item_enabled(&self) -> bool {
        false
    }
    /// Turn opening at login on (running `exe`) or off, with the platform's
    /// documented per-user mechanism; no admin rights, nothing system-wide.
    fn set_login_item(&self, on: bool, _exe: &Path) -> Result<()> {
        if on {
            bail!("opening at login is not supported on this platform");
        }
        Ok(())
    }
    fn keep_awake(&self) -> Box<dyn KeepAwake>;
    fn data_dir(&self) -> Result<PathBuf>;
    /// The user's home folder, for showing paths shortened with `~`.
    fn home_dir(&self) -> Option<PathBuf>;
    /// Real Codex executable. Windows must reject `.cmd`/`.bat`/`.ps1` shims.
    fn codex_executable(&self) -> Result<PathBuf>;
    // Future: schedule_wake, window_bounds, open_app, accessibility_status.
}

/// OS services only the desktop app uses: its overlay window, dialogs, single
/// instance and self-update. Behind the `gui` feature, so command-line builds
/// never link them (Windows: the About dialog needs a newer comctl32.dll than a
/// console program loads, and would stop the program from starting).
#[cfg(feature = "gui")]
pub trait GuiPlatform: Platform {
    /// Ask the OS for accessibility permission. UI must call this explicitly;
    /// polling never prompts.
    fn request_accessibility(&self) -> bool {
        false
    }
    /// Bring the Codex app/window back after an overlay closes.
    fn activate_codex(&self) -> bool {
        false
    }
    /// Atomically position, size, and show the closed pill without activating it
    /// (Win32 `SetWindowPos` + `SWP_NOACTIVATE`). Returns `true` when handled natively.
    fn place_overlay_noactivate(
        &self,
        _raw_hwnd: isize,
        _x: i32,
        _y: i32,
        _w: i32,
        _h: i32,
    ) -> bool {
        false
    }
    /// Hide the overlay window natively (Win32 `ShowWindow(SW_HIDE)`).
    fn hide_overlay_native(&self, _raw_hwnd: isize) -> bool {
        false
    }
    /// Show a window hidden by `hide_overlay_native`, without taking focus.
    /// Needed because the toolkit's own show() doesn't know about a native hide
    /// and does nothing. `false` = not handled here.
    fn show_overlay_native(&self, _raw_hwnd: isize) -> bool {
        false
    }
    /// True when the overlay's own native window currently holds OS foreground focus.
    fn is_own_window_foreground(&self, _raw_hwnd: isize) -> bool {
        false
    }
    /// Whether the host needs an explicit Accessibility grant.
    fn accessibility_permission_needed(&self) -> bool {
        false
    }
    /// Acquire the GUI's single-instance lock (CLI unaffected).
    fn acquire_single_instance(&self) -> bool {
        true
    }
    /// A native About dialog with the app's own icon: `heading` in large type,
    /// `body` below, two buttons. `Some(true)` when the first (`ok`) is chosen;
    /// `None` = not provided here (the GUI then uses its generic dialog).
    fn about_dialog(&self, _heading: &str, _body: &str, _ok: &str, _cancel: &str) -> Option<bool> {
        None
    }
    /// Whether this user may write to `path` (a folder), asked of the system without
    /// writing anything: a test file inside an app bundle would itself be a change
    /// that macOS's App Management protection guards.
    fn can_write(&self, _path: &Path) -> bool {
        false
    }
    /// How the desktop app running from `exe` can update itself. `None`: it can't
    /// (the portable zip, a bare executable), so the release page is offered.
    fn self_update(&self, _exe: &Path) -> Option<SelfUpdate> {
        None
    }
    /// The end of the release file name that updates this system's app.
    fn self_update_asset_suffix(&self) -> Option<&'static str> {
        None
    }
    /// Install `package`, downloaded into `work` and already checked against the
    /// SHA-256 GitHub publishes. On success the new version is starting; the caller
    /// quits.
    fn install_self_update(&self, _how: &SelfUpdate, _package: &Path, _work: &Path) -> Result<()> {
        bail!("updating in place is not supported on this system")
    }
    /// Tell the user, in a native dialog where there is no console, why a second
    /// copy of the GUI is not starting.
    fn tell_already_running(&self, _text: &str) {}
}

pub const CODEX_ENV: &str = "AUTO_RESUME_CODEX";

/// Is this path a shell shim that cannot safely carry a multi-line argv?
pub fn is_script_shim(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = e.to_ascii_lowercase();
            e == "cmd" || e == "bat" || e == "ps1"
        })
        .unwrap_or(false)
}

/// Script shims that may sit next to (or instead of) a real executable on PATH.
const SHIM_NAMES: [&str; 3] = ["codex.cmd", "codex.bat", "codex.ps1"];

/// Child processes spawned from the GUI (Windows `windows` subsystem) would
/// otherwise each open a console window. No effect on other platforms.
pub fn hide_console(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub(crate) fn resolve_codex(exe_name: &str, allow_script: bool) -> Result<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    // Explorer launches do not necessarily include tool-manager directories.
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            for rel in ["Programs\\codex", "Microsoft\\WindowsApps", "pnpm"] {
                dirs.push(base.join(rel));
            }
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            let base = PathBuf::from(home);
            for rel in [".local\\bin", ".bun\\bin", ".volta\\bin", ".cargo\\bin"] {
                dirs.push(base.join(rel));
            }
        }
        if let Some(programs) = std::env::var_os("ProgramFiles") {
            dirs.push(PathBuf::from(programs).join("Codex"));
        }
    }
    // Finder/LaunchServices launches do not inherit the shell PATH.
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            // `~/.local/bin` is where the standalone installer puts the `codex`
            // command; the rest are npm/global managers and user-local bins.
            // Codex's own folder (~/.codex, CODEX_HOME) is never searched.
            // Keep this in step with the README.
            for rel in [
                ".local/bin",
                "bin",
                ".npm-global/bin",
                "Library/pnpm",
                ".bun/bin",
                ".volta/bin",
                ".asdf/shims",
                ".local/share/mise/shims",
                ".fnm/aliases/default/bin",
                ".nix-profile/bin",
            ] {
                dirs.push(home.join(rel));
            }
            // nvm does not use a stable directory; add each installed node.
            if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
                for entry in entries.flatten() {
                    dirs.push(entry.path().join("bin"));
                }
            }
        }
        for d in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/opt/local/bin",
            "/nix/var/nix/profiles/default/bin",
        ] {
            dirs.push(PathBuf::from(d));
        }
    }
    // Desktop-file launches do not necessarily inherit the shell PATH either.
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            // `~/.local/bin` is where the standalone installer puts the `codex`
            // command; the rest are npm/global managers and user-local bins.
            // Codex's own folder (~/.codex, CODEX_HOME) and the desktop app's
            // package (/usr/lib/chatgpt) are never searched. Keep this in step
            // with the README.
            for rel in [
                ".local/bin",
                "bin",
                ".npm-global/bin",
                ".local/share/pnpm",
                ".bun/bin",
                ".volta/bin",
                ".asdf/shims",
                ".local/share/mise/shims",
                ".nix-profile/bin",
            ] {
                dirs.push(home.join(rel));
            }
            if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
                for entry in entries.flatten() {
                    dirs.push(entry.path().join("bin"));
                }
            }
        }
        for d in ["/usr/local/bin", "/usr/bin", "/nix/var/nix/profiles/default/bin"] {
            dirs.push(PathBuf::from(d));
        }
    }
    let path = std::env::join_paths(dirs).ok();
    resolve_codex_in(
        std::env::var_os(CODEX_ENV).as_deref(),
        path.as_deref(),
        exe_name,
        allow_script,
    )
}

/// Testable core of [`resolve_codex`]: the override and PATH are parameters.
fn resolve_codex_in(
    override_path: Option<&OsStr>,
    path_var: Option<&OsStr>,
    exe_name: &str,
    allow_script: bool,
) -> Result<PathBuf> {
    if let Some(v) = override_path.filter(|v| !v.to_string_lossy().trim().is_empty()) {
        let p = PathBuf::from(v);
        if !allow_script && is_script_shim(&p) {
            if let Some(exe) = p.parent().and_then(|d| npm_native_codex(d, exe_name)) {
                return Ok(exe);
            }
            bail!(
                "{} points to a script shim ({}). Point it to a real codex executable \
                 (codex.exe); shims cannot pass a multi-line message safely.",
                CODEX_ENV,
                p.display()
            );
        }
        if !p.is_file() {
            bail!("{} does not exist: {}", CODEX_ENV, p.display());
        }
        return Ok(p);
    }
    let dirs: Vec<PathBuf> = path_var.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    if let Some(p) = dirs.iter().map(|d| d.join(exe_name)).find(|p| p.is_file()) {
        return Ok(p);
    }
    if !allow_script {
        let shim = dirs
            .iter()
            .flat_map(|d| SHIM_NAMES.iter().map(move |n| d.join(n)))
            .find(|p| p.is_file());
        if let Some(shim) = shim {
            // An npm install: the shim only starts Node, which starts the native
            // codex.exe shipped in the package. Use that executable directly.
            if let Some(exe) = shim.parent().and_then(|d| npm_native_codex(d, exe_name)) {
                return Ok(exe);
            }
            bail!(
                "found only {} on PATH, which can't pass a multi-line prompt safely, and not the \
                 codex.exe it starts. Reinstall with `npm install -g @openai/codex@latest`, or set \
                 {} to the full path of a real {}.",
                shim.display(),
                CODEX_ENV,
                exe_name
            );
        }
    }
    bail!("`{exe_name}` not found on PATH; install the Codex CLI or set {CODEX_ENV}")
}

/// The native executable inside a global npm install of `@openai/codex` whose
/// shim sits in `prefix` (e.g. `%APPDATA%\npm`). The layout follows the package's
/// public npm launcher (`bin/codex.js`, open source): the platform package
/// `@openai/codex-win32-<arch>` holds `vendor/<target>/bin/codex.exe`, found next
/// to the main package or nested in it, else the main package's own `vendor`.
fn npm_native_codex(prefix: &Path, exe_name: &str) -> Option<PathBuf> {
    let (pkg, target) = if cfg!(target_arch = "aarch64") {
        ("codex-win32-arm64", "aarch64-pc-windows-msvc")
    } else {
        ("codex-win32-x64", "x86_64-pc-windows-msvc")
    };
    let modules = prefix.join("node_modules").join("@openai");
    let main = modules.join("codex");
    [
        main.join("node_modules").join("@openai").join(pkg),
        modules.join(pkg),
        main.clone(),
    ]
    .into_iter()
    .map(|root| root.join("vendor").join(target).join("bin").join(exe_name))
    .find(|p| p.is_file())
}

/// This system's OS services shared by the command-line tool and the desktop app.
pub fn current() -> &'static dyn Platform {
    #[cfg(target_os = "macos")]
    {
        static P: macos::MacPlatform = macos::MacPlatform;
        &P
    }
    #[cfg(windows)]
    {
        static P: windows::WindowsPlatform = windows::WindowsPlatform;
        &P
    }
    #[cfg(target_os = "linux")]
    {
        static P: linux::LinuxPlatform = linux::LinuxPlatform;
        &P
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        static P: fallback::FallbackPlatform = fallback::FallbackPlatform;
        &P
    }
}

/// This system's OS services including the desktop-only ones.
#[cfg(feature = "gui")]
pub fn gui() -> &'static dyn GuiPlatform {
    #[cfg(target_os = "macos")]
    {
        static P: macos::MacPlatform = macos::MacPlatform;
        &P
    }
    #[cfg(windows)]
    {
        static P: windows::WindowsPlatform = windows::WindowsPlatform;
        &P
    }
    #[cfg(target_os = "linux")]
    {
        static P: linux::LinuxPlatform = linux::LinuxPlatform;
        &P
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        static P: fallback::FallbackPlatform = fallback::FallbackPlatform;
        &P
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command-line tools reach the OS layer only through `current()`. This
    /// keeps its table of methods in the test program, which (like the command-line
    /// tools) has no Windows manifest: it must still start.
    #[test]
    fn the_shared_platform_is_available_without_the_gui() {
        assert!(!current().name().is_empty());
    }

    #[test]
    fn rejects_script_shims() {
        assert!(is_script_shim(Path::new("codex.cmd")));
        assert!(is_script_shim(Path::new("codex.PS1")));
        assert!(!is_script_shim(Path::new("codex.exe")));
        assert!(!is_script_shim(Path::new("codex")));
    }

    fn path_of(dirs: &[&Path]) -> std::ffi::OsString {
        std::env::join_paths(dirs).unwrap()
    }

    #[test]
    fn empty_override_falls_back_to_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("codex"), "").unwrap();
        let path = path_of(&[dir.path()]);
        let got = resolve_codex_in(Some(std::ffi::OsStr::new("")), Some(&path), "codex", true).unwrap();
        assert_eq!(got, dir.path().join("codex"));
    }

    #[test]
    fn strict_lookup_finds_exe_and_names_a_shim_only_install() {
        let shim_dir = tempfile::tempdir().unwrap();
        std::fs::write(shim_dir.path().join("codex.cmd"), "").unwrap();
        let path = path_of(&[shim_dir.path()]);
        let err = resolve_codex_in(None, Some(&path), "codex.exe", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("codex.cmd") && err.contains(CODEX_ENV), "{err}");

        let exe_dir = tempfile::tempdir().unwrap();
        std::fs::write(exe_dir.path().join("codex.exe"), "").unwrap();
        let path = path_of(&[shim_dir.path(), exe_dir.path()]);
        assert_eq!(
            resolve_codex_in(None, Some(&path), "codex.exe", false).unwrap(),
            exe_dir.path().join("codex.exe")
        );
    }

    #[test]
    fn npm_shim_resolves_to_the_packaged_codex_exe() {
        let target = if cfg!(target_arch = "aarch64") {
            ("codex-win32-arm64", "aarch64-pc-windows-msvc")
        } else {
            ("codex-win32-x64", "x86_64-pc-windows-msvc")
        };
        // Nested (npm global) and hoisted platform-package layouts.
        for nested in [true, false] {
            let prefix = tempfile::tempdir().unwrap();
            std::fs::write(prefix.path().join("codex.cmd"), "").unwrap();
            let modules = prefix.path().join("node_modules").join("@openai");
            let root = if nested {
                modules.join("codex").join("node_modules").join("@openai").join(target.0)
            } else {
                modules.join(target.0)
            };
            let bin = root.join("vendor").join(target.1).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("codex.exe"), "").unwrap();
            let path = path_of(&[prefix.path()]);
            assert_eq!(
                resolve_codex_in(None, Some(&path), "codex.exe", false).unwrap(),
                bin.join("codex.exe")
            );
        }
    }

    #[test]
    fn plain_lookup_finds_codex_or_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("codex"), "").unwrap();
        let path = path_of(&[dir.path()]);
        assert_eq!(
            resolve_codex_in(None, Some(&path), "codex", true).unwrap(),
            dir.path().join("codex")
        );
        let empty = tempfile::tempdir().unwrap();
        let path = path_of(&[empty.path()]);
        let err = resolve_codex_in(None, Some(&path), "codex", true).unwrap_err().to_string();
        assert!(err.contains("not found"), "{err}");
    }

    #[test]
    fn override_must_exist_and_not_be_a_shim_when_strict() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("codex.cmd");
        std::fs::write(&shim, "").unwrap();
        assert!(resolve_codex_in(Some(shim.as_os_str()), None, "codex.exe", false).is_err());
        let missing = dir.path().join("nope.exe");
        assert!(resolve_codex_in(Some(missing.as_os_str()), None, "codex.exe", false).is_err());
        let exe = dir.path().join("codex.exe");
        std::fs::write(&exe, "").unwrap();
        assert_eq!(resolve_codex_in(Some(exe.as_os_str()), None, "codex.exe", false).unwrap(), exe);
    }
}
