//! Linux: the official ChatGPT/Codex desktop app (`.deb`, `/usr/lib/chatgpt`).
//!
//! Window queries use X11 (EWMH) through `x11rb`, which speaks the protocol
//! directly (no libxcb). Under a Wayland session without X11 access they report
//! "unavailable" and the user picks the chat instead. Reading the chat header
//! (AT-SPI) is not implemented yet: the window title is the static app name,
//! so open-chat detection falls back to choosing the chat by hand.

use super::{resolve_codex, KeepAwake, Platform, TitleProbe, WindowInfo};
#[cfg(feature = "gui")]
use super::GuiPlatform;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub struct LinuxPlatform;

/// Process name of the desktop app's main executable (`/usr/lib/chatgpt/ChatGPT`).
const APP_PROCESS: &str = "ChatGPT";

/// File name of the XDG autostart entry ("Open at login").
const AUTOSTART_FILE: &str = "auto-resume.desktop";

impl Platform for LinuxPlatform {
    fn name(&self) -> &'static str {
        "linux"
    }

    fn app_running(&self) -> bool {
        let names = self.app_process_names();
        !names.is_empty() && proc::pids().into_iter().any(|pid| proc::matches(pid, &names))
    }

    fn app_process_names(&self) -> Vec<String> {
        match std::env::var("AUTO_RESUME_APP_PROCESS") {
            Ok(v) if !v.trim().is_empty() => v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => vec![APP_PROCESS.into()],
        }
    }

    fn focused_window_title(&self) -> TitleProbe {
        let names = self.app_process_names();
        match x11::codex_window(&names) {
            Ok(Some(w)) => match w.title {
                Some(t) => TitleProbe::Available(t),
                None => TitleProbe::Unavailable("empty window title".into()),
            },
            Ok(None) => TitleProbe::Unavailable(format!(
                "no visible window of {} found. Is the Codex app open? If its process has another \
                 name, set AUTO_RESUME_APP_PROCESS",
                names.join(", ")
            )),
            Err(e) => TitleProbe::Unavailable(e),
        }
    }

    fn title_names_chat(&self) -> bool {
        // The window title is the static app name ("ChatGPT"), as on Windows.
        false
    }

    fn active_window(&self) -> Option<WindowInfo> {
        x11::active_codex_window(&self.app_process_names()).ok().flatten()
    }

    fn codex_window(&self) -> Option<WindowInfo> {
        x11::codex_window(&self.app_process_names()).ok().flatten()
    }

    /// An XDG autostart entry in `$XDG_CONFIG_HOME/autostart` (per user).
    fn login_item_enabled(&self) -> bool {
        autostart_path().is_some_and(|p| p.is_file())
    }

    fn set_login_item(&self, on: bool, exe: &Path) -> Result<()> {
        let path = autostart_path().context("neither XDG_CONFIG_HOME nor HOME is set")?;
        if !on {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(e).with_context(|| format!("remove {}", path.display()))
                }
                _ => Ok(()),
            };
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&path, autostart_entry(exe)).with_context(|| format!("write {}", path.display()))
    }

    fn keep_awake(&self) -> Box<dyn KeepAwake> {
        Box::new(SystemdInhibit::default())
    }

    fn home_dir(&self) -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }

    fn data_dir(&self) -> Result<PathBuf> {
        let base = xdg_dir("XDG_DATA_HOME", ".local/share").context("neither XDG_DATA_HOME nor HOME is set")?;
        Ok(base.join("auto-resume"))
    }

    fn codex_executable(&self) -> Result<PathBuf> {
        resolve_codex("codex", true)
    }
}

#[cfg(feature = "gui")]
impl GuiPlatform for LinuxPlatform {
    fn activate_codex(&self) -> bool {
        x11::activate_codex(&self.app_process_names()).unwrap_or(false)
    }

    fn acquire_single_instance(&self) -> bool {
        static LOCK: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();
        if LOCK.get().is_some() {
            return true;
        }
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|d| d.is_dir())
            .or_else(|| self.data_dir().ok());
        let Some(dir) = dir else { return true };
        let _ = std::fs::create_dir_all(&dir);
        let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("auto-resume-desktop.lock"))
        else {
            // No lock file: don't refuse to start over it.
            return true;
        };
        match file.try_lock() {
            Ok(()) => {
                // The lock lasts as long as the process keeps the file open.
                let _ = LOCK.set(file);
                true
            }
            Err(std::fs::TryLockError::WouldBlock) => false,
            Err(std::fs::TryLockError::Error(_)) => true,
        }
    }

    fn can_write(&self, path: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
        // SAFETY: a valid NUL-terminated path; access(2) only asks.
        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
    }

    fn tell_already_running(&self, text: &str) {
        eprintln!("{text}");
    }
}

/// `$VAR`, else `$HOME/<fallback>`, as the XDG Base Directory spec says.
fn xdg_dir(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
}

fn autostart_path() -> Option<PathBuf> {
    Some(xdg_dir("XDG_CONFIG_HOME", ".config")?.join("autostart").join(AUTOSTART_FILE))
}

/// The autostart entry that starts `exe`, quoted as the Desktop Entry spec requires.
fn autostart_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=auto-resume\nComment=Reset-aware prompt scheduler for Codex\n\
         Exec={}\nTerminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n",
        desktop_exec_quote(&exe.to_string_lossy())
    )
}

/// Quote one Exec argument: inside double quotes, `"`, `` ` ``, `$` and `\` are
/// escaped with a backslash; `%` is doubled because Exec field codes use it. The
/// spec then escapes every backslash once more for the string value.
fn desktop_exec_quote(arg: &str) -> String {
    let mut quoted = String::from("\"");
    for ch in arg.chars() {
        match ch {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(ch);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            '\n' | '\r' => quoted.push(' '),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// Keeps the computer awake while the scheduler waits, with two inhibitors, no
/// admin rights needed:
///
/// - `systemd-inhibit` (logind), for the system's own idle action and for suspend
///   requests from other users. logind lets a user's own processes override it,
///   so it doesn't stop the desktop's idle suspend.
/// - The desktop session's inhibitor (`org.gnome.SessionManager`, which GNOME and
///   Cinnamon provide, else `org.freedesktop.ScreenSaver`, as on KDE), which their
///   power managers check before suspending an idle computer. Browsers use the same.
///
/// Either may be missing (no systemd, no desktop session); keeping one is enough.
/// Neither stops a suspend the user asks for (lid, power key, menu). Both end with
/// the scheduler: `timeout` bounds the logind one and `tail --pid` ends it if the
/// scheduler dies; the session one is tied to the D-Bus connection.
///
/// `systemd-inhibit` can also start and then exit at once (logind unreachable, or
/// polkit refusing a process outside a login session). That counts as no logind
/// inhibitor: it is reported once and retried after [`LOGIND_RETRY_SECS`] instead
/// of on every tick.
struct SystemdInhibit {
    /// The program to run; tests swap in one that fails.
    program: &'static str,
    child: Option<Child>,
    session: Option<session::Inhibitor>,
    until: Option<DateTime<Utc>>,
    /// While set, the logind inhibitor failed and is not retried before then.
    logind_retry_at: Option<DateTime<Utc>>,
}

/// How long to wait before trying `systemd-inhibit` again after it failed.
const LOGIND_RETRY_SECS: i64 = 300;

/// How long a freshly started `systemd-inhibit` is watched for an immediate exit.
const LOGIND_START_CHECK: std::time::Duration = std::time::Duration::from_millis(250);

impl Default for SystemdInhibit {
    fn default() -> Self {
        Self { program: "systemd-inhibit", child: None, session: None, until: None, logind_retry_at: None }
    }
}

impl KeepAwake for SystemdInhibit {
    fn ensure(&mut self, until: Option<DateTime<Utc>>) -> Result<bool> {
        let Some(until) = until.filter(|t| *t > Utc::now()) else {
            self.stop();
            return Ok(false);
        };
        if self.session.is_none() {
            self.session = session::Inhibitor::acquire().ok();
        }
        // An inhibitor that ended well before its time failed (its `timeout` ends
        // it at `until`, give or take the rounding to whole seconds).
        if let Some(status) = self.exited()? {
            if self.until.is_some_and(|t| t > Utc::now() + chrono::Duration::seconds(5)) {
                self.until = None;
                return self.logind_failed(format!("{} exited early ({status})", self.program));
            }
        }
        if self.child.is_some() && self.until.is_some_and(|t| t >= until) {
            return Ok(true);
        }
        if self.logind_retry_at.is_some_and(|t| t > Utc::now()) {
            return Ok(self.session.is_some());
        }
        self.stop_logind();
        let secs = (until - Utc::now()).num_seconds().max(1).to_string();
        let pid = format!("--pid={}", std::process::id());
        let spawned = Command::new(self.program)
            .args([
                "--what=idle:sleep",
                "--who=auto-resume",
                "--why=Waiting to queue a scheduled Codex prompt",
                "--mode=block",
                "timeout",
                &secs,
                "tail",
                &pid,
                "-f",
                "/dev/null",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(child) => self.child = Some(child),
            // No systemd: the session inhibitor alone will do.
            Err(e) => return self.logind_failed(format!("cannot start {}: {e}", self.program)),
        }
        // A refusal (logind or polkit) comes back within milliseconds.
        let started = std::time::Instant::now();
        while started.elapsed() < LOGIND_START_CHECK {
            if let Some(status) = self.exited()? {
                return self.logind_failed(format!("{} exited at once ({status})", self.program));
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        self.until = Some(until);
        self.logind_retry_at = None;
        Ok(true)
    }

    fn stop(&mut self) {
        self.stop_logind();
        if let Some(s) = self.session.take() {
            s.release();
        }
        self.until = None;
        self.logind_retry_at = None;
    }
}

impl SystemdInhibit {
    fn stop_logind(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// The logind inhibitor's exit status if it has ended (it is then dropped).
    fn exited(&mut self) -> Result<Option<std::process::ExitStatus>> {
        let Some(c) = self.child.as_mut() else { return Ok(None) };
        let status = c.try_wait().context("poll systemd-inhibit")?;
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }

    /// No logind inhibitor for now: retry later. Kept awake if the session's
    /// inhibitor holds; otherwise the failure is reported (once per retry).
    fn logind_failed(&mut self, why: String) -> Result<bool> {
        self.logind_retry_at = Some(Utc::now() + chrono::Duration::seconds(LOGIND_RETRY_SECS));
        if self.session.is_some() {
            Ok(true)
        } else {
            anyhow::bail!("{why}, and no desktop session inhibitor; retrying in {} min", LOGIND_RETRY_SECS / 60)
        }
    }
}

/// The desktop session's idle/suspend inhibitor over D-Bus. It lasts while the
/// connection is open, so the connection is kept with it.
mod session {
    use anyhow::{bail, Result};
    use zbus::blocking::Connection;

    const REASON: &str = "Waiting to queue a scheduled Codex prompt";
    /// `org.gnome.SessionManager.Inhibit` flags: 4 = suspend, 8 = idle.
    const GNOME_SUSPEND_AND_IDLE: u32 = 4 | 8;

    enum Kind {
        Gnome,
        ScreenSaver,
    }

    pub struct Inhibitor {
        conn: Connection,
        kind: Kind,
        cookie: u32,
    }

    impl Inhibitor {
        pub fn acquire() -> Result<Self> {
            let conn = Connection::session()?;
            let gnome = conn.call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Inhibit",
                &("auto-resume", 0u32, REASON, GNOME_SUSPEND_AND_IDLE),
            );
            if let Ok(reply) = gnome {
                let cookie: u32 = reply.body().deserialize()?;
                return Ok(Self { conn, kind: Kind::Gnome, cookie });
            }
            let saver = conn.call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "Inhibit",
                &("auto-resume", REASON),
            );
            match saver {
                Ok(reply) => {
                    let cookie: u32 = reply.body().deserialize()?;
                    Ok(Self { conn, kind: Kind::ScreenSaver, cookie })
                }
                Err(e) => bail!("no desktop session inhibitor: {e}"),
            }
        }

        /// Release it explicitly; closing the connection would too.
        pub fn release(self) {
            let (dest, path, iface, method) = match self.kind {
                Kind::Gnome => (
                    "org.gnome.SessionManager",
                    "/org/gnome/SessionManager",
                    "org.gnome.SessionManager",
                    "Uninhibit",
                ),
                Kind::ScreenSaver => (
                    "org.freedesktop.ScreenSaver",
                    "/org/freedesktop/ScreenSaver",
                    "org.freedesktop.ScreenSaver",
                    "UnInhibit",
                ),
            };
            let _ = self.conn.call_method(Some(dest), path, Some(iface), method, &(self.cookie,));
        }
    }
}

impl Drop for SystemdInhibit {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Process lookup through `/proc`.
mod proc {
    use std::path::Path;

    pub fn pids() -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    /// The process's executable name: the target of `/proc/<pid>/exe` (without
    /// the " (deleted)" suffix left by a package upgrade), else `comm`.
    pub fn exe_name(pid: u32) -> Option<String> {
        if let Ok(target) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            let name = target.file_name()?.to_string_lossy().into_owned();
            return Some(name.strip_suffix(" (deleted)").unwrap_or(&name).to_string());
        }
        let comm = std::fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("comm")).ok()?;
        Some(comm.trim_end().to_string())
    }

    pub fn matches(pid: u32, names: &[String]) -> bool {
        exe_name(pid).is_some_and(|exe| names.contains(&exe))
    }
}

/// EWMH window queries. Every call opens its own short-lived connection: the
/// callers poll every second or so, and a cached connection would have to
/// survive the X server or the session going away.
mod x11 {
    use super::proc;
    use crate::platform::WindowInfo;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, Window,
    };
    use x11rb::rust_connection::RustConnection;

    struct Session {
        conn: RustConnection,
        root: Window,
    }

    fn connect() -> Result<Session, String> {
        if std::env::var_os("DISPLAY").is_none() {
            return Err("no X11 display (DISPLAY is not set); window queries need X11 or XWayland".into());
        }
        let (conn, screen) = x11rb::connect(None).map_err(|e| format!("cannot connect to X11: {e}"))?;
        let root = conn.setup().roots[screen].root;
        Ok(Session { conn, root })
    }

    impl Session {
        fn atom(&self, name: &str) -> Option<u32> {
            Some(self.conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
        }

        fn u32s(&self, win: Window, prop: &str, ty: impl Into<u32>) -> Vec<u32> {
            let Some(prop) = self.atom(prop) else { return Vec::new() };
            self.conn
                .get_property(false, win, prop, ty, 0, 4096)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().map(|v| v.collect()))
                .unwrap_or_default()
        }

        fn title(&self, win: Window) -> Option<String> {
            let utf8 = self.atom("UTF8_STRING")?;
            for (prop, ty) in [("_NET_WM_NAME", utf8), ("WM_NAME", u32::from(AtomEnum::ANY))] {
                let Some(prop) = self.atom(prop) else { continue };
                let Some(reply) = self
                    .conn
                    .get_property(false, win, prop, ty, 0, 1024)
                    .ok()
                    .and_then(|c| c.reply().ok())
                else {
                    continue;
                };
                let t = String::from_utf8_lossy(&reply.value).trim().to_string();
                if !t.is_empty() {
                    return Some(t);
                }
            }
            None
        }

        fn is_codex(&self, win: Window, names: &[String]) -> bool {
            self.u32s(win, "_NET_WM_PID", AtomEnum::CARDINAL)
                .first()
                .is_some_and(|pid| proc::matches(*pid, names))
        }

        fn hidden(&self, win: Window) -> bool {
            let Some(hidden) = self.atom("_NET_WM_STATE_HIDDEN") else { return false };
            self.u32s(win, "_NET_WM_STATE", AtomEnum::ATOM).contains(&hidden)
        }

        fn active(&self) -> Option<Window> {
            self.u32s(self.root, "_NET_ACTIVE_WINDOW", AtomEnum::WINDOW)
                .first()
                .copied()
                .filter(|w| *w != 0)
        }

        fn info(&self, win: Window) -> Option<WindowInfo> {
            let geo = self.conn.get_geometry(win).ok()?.reply().ok()?;
            let at = self.conn.translate_coordinates(win, self.root, 0, 0).ok()?.reply().ok()?;
            if geo.width == 0 || geo.height == 0 {
                return None;
            }
            Some(WindowInfo {
                x: i32::from(at.dst_x),
                y: i32::from(at.dst_y),
                width: i32::from(geo.width),
                height: i32::from(geo.height),
                logical: false,
                title: self.title(win),
            })
        }

        /// Codex's window: the active one if it is Codex's, else the topmost
        /// visible Codex window in the stacking order.
        fn codex(&self, names: &[String]) -> Option<Window> {
            if let Some(w) = self.active().filter(|w| self.is_codex(*w, names) && !self.hidden(*w)) {
                return Some(w);
            }
            self.u32s(self.root, "_NET_CLIENT_LIST_STACKING", AtomEnum::WINDOW)
                .into_iter()
                .rev()
                .find(|w| self.is_codex(*w, names) && !self.hidden(*w))
        }
    }

    pub fn active_codex_window(names: &[String]) -> Result<Option<WindowInfo>, String> {
        let s = connect()?;
        Ok(s.active()
            .filter(|w| s.is_codex(*w, names) && !s.hidden(*w))
            .and_then(|w| s.info(w)))
    }

    pub fn codex_window(names: &[String]) -> Result<Option<WindowInfo>, String> {
        let s = connect()?;
        Ok(s.codex(names).and_then(|w| s.info(w)))
    }

    /// Ask the window manager to activate Codex's window (EWMH `_NET_ACTIVE_WINDOW`,
    /// source indication 2 = pager/user action, which window managers honour).
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn activate_codex(names: &[String]) -> Result<bool, String> {
        let s = connect()?;
        let Some(win) = s.codex(names) else { return Ok(false) };
        let Some(atom) = s.atom("_NET_ACTIVE_WINDOW") else { return Ok(false) };
        let event = ClientMessageEvent::new(32, win, atom, [2, x11rb::CURRENT_TIME, 0, 0, 0]);
        s.conn
            .send_event(
                false,
                s.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )
            .map_err(|e| e.to_string())?;
        s.conn.flush().map_err(|e| e.to_string())?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_its_own_process_and_rejects_a_missing_one() {
        let me = proc::exe_name(std::process::id()).unwrap();
        assert!(proc::matches(std::process::id(), &[me]));
        assert!(!proc::matches(std::process::id(), &["definitely_not_a_real_process_9f8e".into()]));
    }

    #[test]
    fn app_process_names_default_to_the_desktop_app() {
        if std::env::var_os("AUTO_RESUME_APP_PROCESS").is_none() {
            assert_eq!(LinuxPlatform.app_process_names(), vec!["ChatGPT".to_string()]);
        }
    }

    #[test]
    fn quotes_exec_paths_as_the_desktop_entry_spec_requires() {
        assert_eq!(desktop_exec_quote("/opt/auto resume/bin"), "\"/opt/auto resume/bin\"");
        assert_eq!(desktop_exec_quote("/a$b"), "\"/a\\\\$b\"");
        assert_eq!(desktop_exec_quote("/a\"b"), "\"/a\\\\\"b\"");
        assert_eq!(desktop_exec_quote("/a\\b"), "\"/a\\\\\\\\b\"");
        assert_eq!(desktop_exec_quote("/100%"), "\"/100%%\"");
    }

    #[test]
    fn autostart_entry_runs_the_given_executable() {
        let entry = autostart_entry(Path::new("/home/u/.local/bin/auto-resume-desktop"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("\nType=Application\n"));
        assert!(entry.contains("\nExec=\"/home/u/.local/bin/auto-resume-desktop\"\n"));
    }

    #[test]
    fn keep_awake_releases_when_there_is_nothing_to_wait_for() {
        let mut ka = SystemdInhibit::default();
        assert!(!ka.ensure(None).unwrap());
        assert!(!ka.ensure(Some(Utc::now() - chrono::Duration::minutes(1))).unwrap());
        assert!(ka.child.is_none());
    }

    #[test]
    fn keep_awake_reports_a_failed_logind_inhibitor_once_and_backs_off() {
        let until = Some(Utc::now() + chrono::Duration::minutes(10));
        for program in ["false", "definitely_not_a_real_program_9f8e"] {
            let mut ka = SystemdInhibit::default();
            ka.program = program;
            // Kept awake only through the session's inhibitor, if this machine has one.
            let has_session = ka.session.is_some() || session::Inhibitor::acquire().is_ok();
            assert_eq!(ka.ensure(until).ok(), if has_session { Some(true) } else { None }, "{program}");
            assert!(ka.child.is_none(), "{program}");
            assert!(ka.logind_retry_at.is_some(), "{program}");
            // Within the retry delay: nothing is started again and no new error.
            assert_eq!(ka.ensure(until).unwrap(), ka.session.is_some(), "{program}");
            assert!(ka.child.is_none(), "{program}");
            ka.stop();
            assert!(ka.logind_retry_at.is_none(), "{program}");
        }
    }

    /// Manual check on a Linux desktop with the Codex app open:
    /// `cargo test --lib live_codex_window -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_codex_window() {
        let p = LinuxPlatform;
        println!("app running: {}", p.app_running());
        println!("title: {:?}", p.focused_window_title());
        println!("active: {:?}", p.active_window());
        println!("codex window: {:?}", p.codex_window());
        let mut ka = p.keep_awake();
        println!("keep awake: {:?}", ka.ensure(Some(Utc::now() + chrono::Duration::seconds(30))));
        let idle_inhibited = Command::new("busctl")
            .args(["--user", "call", "org.gnome.SessionManager", "/org/gnome/SessionManager",
                   "org.gnome.SessionManager", "IsInhibited", "u", "8"])
            .output();
        if let Ok(out) = idle_inhibited {
            println!("session idle inhibited: {}", String::from_utf8_lossy(&out.stdout).trim());
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        let inhibitors = Command::new("systemd-inhibit").arg("--list").output();
        if let Ok(out) = inhibitors {
            let text = String::from_utf8_lossy(&out.stdout);
            println!("inhibitor listed: {}", text.contains("auto-resume"));
        }
        ka.stop();
    }

    #[test]
    fn window_queries_fail_soft_without_a_display() {
        // Without X11 the probes report unavailable instead of failing.
        if std::env::var_os("DISPLAY").is_none() {
            assert!(LinuxPlatform.active_window().is_none());
            assert!(matches!(LinuxPlatform.focused_window_title(), TitleProbe::Unavailable(_)));
        }
    }
}
