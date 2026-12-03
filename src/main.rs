use anyhow::{bail, Context, Result};
use auto_resume::{attach, codex, header, paths, platform, scheduler, store};
use chrono::{DateTime, Duration, Local, NaiveDateTime, TimeZone, Utc};
use clap::{Parser, Subcommand};
use auto_resume::model::{FireKind, NewSession, Schedule, ScheduleState, SessionMode, SessionSandbox};
use store::Store;
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "auto-resume",
    version,
    about = "Reset-aware prompt scheduler that works with the Codex CLI (queue-only)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Queue a prompt for an existing chat or schedule a brand-new session.
    Schedule {
        /// Codex thread UUID (required unless --new-session is set).
        #[arg(long)]
        thread: Option<String>,
        /// Start a brand-new Codex session instead of queueing to an existing chat.
        #[arg(long)]
        new_session: bool,
        /// Folder for --new-session: one of Codex's projects (absolute path).
        #[arg(long)]
        cwd: Option<String>,
        /// Deprecated: the project is the one whose folder is --cwd.
        #[arg(long)]
        project: Option<String>,
        /// Optional session title for --new-session (supports {date}).
        #[arg(long)]
        title: Option<String>,
        /// Sandbox policy for --new-session: workspace-write (default) or read-only.
        #[arg(long, default_value = "workspace-write")]
        sandbox: String,
        /// Session mode for --new-session: default, plan, or goal.
        #[arg(long, default_value = "default")]
        mode: String,
        /// Model for --new-session (e.g. gpt-5.6-luna); left out = Codex default when the session starts.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort for --new-session (e.g. low, medium, high); left out = Codex default when the session starts.
        #[arg(long)]
        effort: Option<String>,
        /// Prompt to send (ordinary user input).
        #[arg(long)]
        message: String,
        /// Local time "YYYY-MM-DD HH:MM" or RFC3339.
        #[arg(long)]
        at: Option<String>,
        /// Queue this many minutes from now.
        #[arg(long)]
        in_min: Option<i64>,
        /// Queue after the next usage reset (default).
        #[arg(long)]
        after_reset: bool,
        /// Hold a keep-awake assertion while `run` is waiting, so an idle
        /// machine does not sleep before the fire time, and for a few minutes
        /// after queueing so Codex can pick the item up (no admin; cannot wake a
        /// machine that is already asleep). macOS: caffeinate. Windows: a Power
        /// Request (PowerRequestSystemRequired).
        #[arg(long)]
        keep_awake: bool,
        /// If Codex stopped the chat's goal at the usage limit, set it back to
        /// active just before queueing, so the goal carries on after the turn.
        /// A goal that is paused, blocked or complete is left alone.
        #[arg(long)]
        resume_goal: bool,
        /// Attach a file (repeatable). Codex reads it from disk when the prompt
        /// runs, as with a file attached in the Codex app.
        #[arg(long = "file", value_name = "PATH")]
        files: Vec<std::path::PathBuf>,
        /// Attach an image: PNG, JPEG, GIF or WebP (repeatable). Embedded in the
        /// message; needs Codex's experimental queue API. Images over 5 MB are
        /// attached as files instead.
        #[arg(long = "image", value_name = "PATH")]
        images: Vec<std::path::PathBuf>,
    },
    /// List schedules.
    List,
    /// Show recent insertion records.
    Log {
        /// How many of the most recent records to show.
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    /// Cancel a schedule that hasn't been queued yet.
    Cancel {
        /// Schedule ID, or a unique prefix of it (as shown by `list`).
        id: String,
    },
    /// Run the scheduler (once or in a loop).
    Run {
        /// Process due schedules once and exit. Doesn't hold the keep-awake assertion,
        /// and leaves new sessions to a running scheduler.
        #[arg(long)]
        once: bool,
        /// Seconds between checks when running as a loop.
        #[arg(long, default_value_t = 30)]
        interval_secs: u64,
        /// Show what would be queued without calling `codex queue` or changing schedules.
        #[arg(long)]
        dry_run: bool,
    },
    /// Global settings.
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// Read-only environment check: CLI, auth mode, app state, limits.
    Doctor,
    /// Remove "Open at login" (and, with --all, your schedules and settings).
    /// The program files stay: delete them afterwards (on Windows, an installed
    /// copy's uninstaller in Settings > Apps does all of it).
    Uninstall {
        /// Also delete the data folder: schedules, settings and logs. Quit the
        /// desktop app first.
        #[arg(long)]
        all: bool,
    },
    /// Show which Codex chat is open and how it was found (read-only). Use after a
    /// Codex update to check detection, or to test a detection profile.
    Detect {
        /// Try this detection profile instead of the installed one.
        #[arg(long)]
        profile: Option<std::path::PathBuf>,
        /// List the header candidates by role and position (their text is not shown).
        #[arg(long)]
        explain: bool,
        /// Print the built-in detection profile, to start a custom one.
        #[arg(long)]
        print_default_profile: bool,
    },
    /// Show the version, license and project page.
    About,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// List all settings.
    List,
    /// Get one setting.
    Get { key: String },
    /// Set one setting.
    Set { key: String, value: String },
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Schedule {
            thread,
            new_session,
            cwd,
            project,
            title,
            sandbox,
            mode,
            model,
            effort,
            message,
            at,
            in_min,
            after_reset,
            keep_awake,
            resume_goal,
            files,
            images,
        } => schedule(ScheduleCli {
            thread,
            new_session,
            cwd,
            project,
            title,
            sandbox,
            mode,
            model,
            effort,
            message,
            at,
            in_min,
            after_reset,
            keep_awake,
            resume_goal,
            files,
            images,
        }),
        Cmd::List => list(),
        Cmd::Log { limit } => show_log(limit),
        Cmd::Cancel { id } => cancel(&id),
        Cmd::Run {
            once,
            interval_secs,
            dry_run,
        } => {
            if once {
                let n = scheduler::tick_once(dry_run)?;
                println!("processed {n} schedule(s)");
                Ok(())
            } else {
                scheduler::run_loop(interval_secs, dry_run)
            }
        }
        Cmd::Config { action } => config(action),
        Cmd::Doctor => doctor(),
        Cmd::Uninstall { all } => uninstall(all),
        Cmd::Detect {
            profile,
            explain,
            print_default_profile,
        } => detect(profile, explain, print_default_profile),
        Cmd::About => {
            print!("{}", about_text());
            Ok(())
        }
    }
}

/// What the desktop app's About dialog says, as plain text for a terminal.
fn about_text() -> String {
    format!(
        "auto-resume {}\n\
         Schedules prompts for your Codex chats.\n\
         Independent project, not affiliated with OpenAI.\n\
         \n\
         {}\n\
         {}\n",
        auto_resume::version_label(),
        auto_resume::LICENSE_LINE,
        auto_resume::WEBSITE,
    )
}

struct ScheduleCli {
    thread: Option<String>,
    new_session: bool,
    cwd: Option<String>,
    project: Option<String>,
    title: Option<String>,
    sandbox: String,
    mode: String,
    model: Option<String>,
    effort: Option<String>,
    message: String,
    at: Option<String>,
    in_min: Option<i64>,
    after_reset: bool,
    keep_awake: bool,
    resume_goal: bool,
    files: Vec<std::path::PathBuf>,
    images: Vec<std::path::PathBuf>,
}

fn schedule(cli: ScheduleCli) -> Result<()> {
    let ScheduleCli {
        thread,
        new_session,
        cwd,
        project,
        title,
        sandbox,
        mode,
        model,
        effort,
        message,
        at,
        in_min,
        after_reset,
        keep_awake,
        resume_goal,
        files,
        images,
    } = cli;
    if message.trim().is_empty() {
        bail!("--message must not be empty");
    }
    if message.chars().count() > codex::MAX_MESSAGE_CHARS {
        bail!(
            "message is {} characters; the queue argv limit is {}",
            message.chars().count(),
            codex::MAX_MESSAGE_CHARS
        );
    }
    if at.is_some() && in_min.is_some() {
        bail!("use either --at or --in-min, not both");
    }
    if resume_goal && new_session {
        bail!("--resume-goal applies to an existing chat's goal, not to --new-session");
    }
    if after_reset && (at.is_some() || in_min.is_some()) {
        bail!("use --after-reset alone, without --at or --in-min");
    }

    let (fire_kind, fire_at) = if let Some(s) = at {
        (FireKind::Absolute, Some(parse_when(&s)?))
    } else if let Some(m) = in_min {
        (FireKind::Absolute, Some(Utc::now() + Duration::minutes(m)))
    } else {
        (FireKind::AfterReset, None)
    };

    let (thread_id, new_target) = if new_session {
        if thread.is_some() {
            bail!("do not combine --thread with --new-session");
        }
        let raw_cwd = cwd.context("--cwd is required with --new-session")?;
        let norm_cwd = codex::normalized_workspace(raw_cwd.trim()).into_owned();
        codex::validate_workspace(&norm_cwd)?;
        let found = codex::require_project(&norm_cwd)?;
        if let Some(id) = project.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if id != found.id {
                bail!("--project does not match the Codex project of --cwd ({})", found.id);
            }
        }
        let sandbox = match sandbox.as_str() {
            "workspace-write" => SessionSandbox::WorkspaceWrite,
            "read-only" => SessionSandbox::ReadOnly,
            other => bail!("unknown --sandbox `{other}` (use workspace-write or read-only)"),
        };
        let mode = match mode.as_str() {
            "default" => SessionMode::Default,
            "plan" => SessionMode::Plan,
            "goal" => SessionMode::Goal,
            other => bail!("unknown --mode `{other}` (use default, plan, or goal)"),
        };
        // Left out = "Codex default", decided when the session starts (shown as such).
        let model = model.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let reasoning_effort = effort.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let target = NewSession {
            cwd: norm_cwd,
            project_id: Some(found.id),
            project_name: Some(found.name).filter(|s| !s.is_empty()),
            title: title.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
            sandbox,
            mode,
            model,
            reasoning_effort,
        };
        codex::check_new_session_directives(&target)?;
        (String::new(), Some(target))
    } else {
        let t = thread.context("--thread is required (or pass --new-session)")?;
        Uuid::parse_str(&t).map_err(|_| {
            anyhow::anyhow!("--thread must be a Codex thread UUID; names can collide and are not accepted")
        })?;
        (t, None)
    };

    // Attachments are checked now: files must exist, images must be images.
    let mut attachments = Vec::new();
    for f in &files {
        attachments.push(attach::file(f)?);
    }
    let mut embedded = 0;
    for i in &images {
        let (a, as_file) = attach::image(i)?;
        if as_file {
            println!(
                "note: {} is over {} MB; attached as a file instead",
                a.name(),
                attach::MAX_IMAGE_BYTES / (1024 * 1024)
            );
        } else {
            embedded += 1;
        }
        attachments.push(a);
    }
    if new_target.is_none() {
        let text = attach::compose(&message, &attachments);
        if embedded == 0 && text.chars().count() > codex::MAX_MESSAGE_CHARS {
            bail!(
                "message with its file list is {} characters; the queue argv limit is {}",
                text.chars().count(),
                codex::MAX_MESSAGE_CHARS
            );
        }
        if embedded > 0 {
            codex::ensure_image_queue_supported(&thread_id)?;
        }
    }

    let now = Utc::now();
    let s = Schedule {
        id: Uuid::new_v4().to_string(),
        thread_id,
        new_session: new_target,
        message,
        fire_kind,
        fire_at,
        stagger_at: None,
        state: ScheduleState::Pending,
        attempts: 0,
        last_error: None,
        queue_item_id: None,
        wake_at: None,
        wake_registered: false,
        keep_awake,
        resume_goal,
        created_at: now,
        updated_at: now,
    };
    Store::open()?.add_with(&s, &attachments)?;

    if let Some(ns) = &s.new_session {
        println!("scheduled {} for new session in {}", s.id, ns.cwd);
        println!("  {}", ns.settings_line());
    } else {
        println!("scheduled {} for thread {}", s.id, s.thread_id);
    }
    for a in &attachments {
        match a {
            attach::Attachment::File { path, .. } => println!("  file: {path} (read when the prompt runs)"),
            attach::Attachment::Mcp(reference) => println!("  mcp: {}", reference.label()),
            attach::Attachment::Image { name, data, .. } => {
                println!("  image: {name} ({} KB, embedded)", data.len().div_ceil(1024))
            }
            attach::Attachment::Unknown { kind, name } => {
                println!("  {kind}: {name} (unsupported by this build)")
            }
        }
    }
    let when = if s.new_session.is_some() { "start at" } else { "queue at" };
    match fire_at {
        Some(t) => println!("  {when}: {}", t.with_timezone(&Local)),
        None => println!("  {when}: next usage reset + 2 min (resolved by `run`)"),
    }
    if s.new_session.is_some() {
        println!("  runs: inside auto-resume (Codex lists it after a short delay)");
        println!(
            "  the first turn never asks for approval: what the sandbox doesn't allow fails instead."
        );
        println!("  keep `auto-resume run` (or the app) running until the first turn finishes.");
    } else {
        if embedded > 0 {
            println!("  delivery: thread/queue/add, experimental (Codex controls approvals/questions)");
        } else {
            println!("  delivery: codex queue (Codex controls approvals/questions)");
        }
        println!("  keep Codex open; write a prompt that needs no questions or permissions.");
    }
    if resume_goal {
        println!("  goal: resumed first if Codex stopped it at the usage limit");
    }
    if keep_awake {
        println!(
            "  keep awake: yes (while `run` waits, plus 5 min after queueing; cannot wake a sleeping machine)"
        );
    }
    Ok(())
}

fn parse_when(s: &str) -> Result<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(local) = Local.from_local_datetime(&naive).single() {
                return Ok(local.with_timezone(&Utc));
            }
        }
    }
    bail!("cannot parse time `{s}` (use RFC3339 or `YYYY-MM-DD HH:MM`)")
}

fn list() -> Result<()> {
    let store = Store::open()?;
    let schedules = store.list()?;
    if schedules.is_empty() {
        println!("no schedules");
        return Ok(());
    }
    println!(
        "{:<10} {:<13} {:<17} {:<17} {:<11} {:<4} {:<4} {}",
        "ID", "STATE", "FIRE AT", "STAGGER", "KIND", "WAKE", "GOAL", "THREAD"
    );
    for s in schedules {
        let fire = s
            .fire_at
            .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "after reset".to_string());
        let stagger = s
            .stagger_at
            .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "-".to_string());
        let target = match &s.new_session {
            Some(ns) => format!(
                "new:{}",
                ns.workspace_label().unwrap_or_else(|| ns.cwd.clone())
            ),
            None => s.thread_id.clone(),
        };
        println!(
            "{:<10} {:<13} {:<17} {:<17} {:<11} {:<4} {:<4} {}",
            short(&s.id),
            s.state.as_str(),
            fire,
            stagger,
            s.fire_kind.as_str(),
            if s.keep_awake { "yes" } else { "no" },
            if s.resume_goal { "yes" } else { "no" },
            target
        );
        if let Some(ns) = &s.new_session {
            println!("           {}", ns.settings_line());
        }
        for a in store.attachments(&s.id)? {
            match a {
                attach::Attachment::File { path, .. } => println!("           file: {path}"),
                attach::Attachment::Mcp(reference) => println!("           mcp: {}", reference.label()),
                attach::Attachment::Image { name, data, .. } if data.is_empty() => {
                    println!("           image: {name} (sent or canceled; not kept)")
                }
                attach::Attachment::Image { name, .. } => println!("           image: {name}"),
                attach::Attachment::Unknown { kind, name } => {
                    println!("           {kind}: {name} (unsupported)")
                }
            }
        }
        if let Some(e) = s.last_error {
            println!("           last error: {e}");
        }
    }
    Ok(())
}

fn show_log(limit: i64) -> Result<()> {
    let runs = Store::open()?.runs(limit)?;
    if runs.is_empty() {
        println!("no runs");
        return Ok(());
    }
    for r in runs {
        let extra = match (&r.created_thread_id, &r.session_transport) {
            (Some(tid), Some(tr)) => format!("thread={} ({tr})", short(tid)),
            (Some(tid), None) => format!("thread={}", short(tid)),
            _ => format!(
                "queue={}",
                r.queue_item_id.as_deref().map(short).unwrap_or_else(|| "-".into())
            ),
        };
        println!(
            "{}  {}  {}  {}",
            r.started_at.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
            short(&r.schedule_id),
            r.outcome,
            extra
        );
        if let Some(d) = r.detail {
            println!("    {d}");
        }
    }
    Ok(())
}

fn cancel(id: &str) -> Result<()> {
    let store = Store::open()?;
    let matches: Vec<_> = store
        .list()?
        .into_iter()
        .filter(|s| s.id == id || s.id.starts_with(id))
        .collect();
    match matches.len() {
        0 => bail!("no schedule matches `{id}`"),
        1 => {
            let s = &matches[0];
            if store.cancel(&s.id)? {
                println!("canceled {}", s.id);
                Ok(())
            } else {
                bail!("schedule {} is {}, not cancellable", s.id, s.state.as_str())
            }
        }
        _ => bail!("`{id}` is ambiguous; use more characters"),
    }
}

fn config(action: Option<ConfigCmd>) -> Result<()> {
    let store = Store::open()?;
    let supported = "stagger-minutes (0-60; default 2; 0 disables), \
         follow-up (empty/continue; default empty: what a new session cut off by a restart \
         gets, an empty turn like Codex Desktop's or \"Continue where you left off.\"), \
         restart-prompt (true/false; default true: the panel offers to restart Codex so it \
         lists a session that ran inside auto-resume at once instead of after a delay)";
    match action.unwrap_or(ConfigCmd::List) {
        ConfigCmd::List => {
            println!("stagger-minutes = {}", store.stagger_minutes()?);
            println!("follow-up = {}", store.follow_up().as_str());
            println!("restart-prompt = {}", store.restart_prompt());
            println!("supported keys: {supported}");
            Ok(())
        }
        ConfigCmd::Get { key } => match normalize_key(&key).as_str() {
            "stagger_minutes" => {
                println!("{}", store.stagger_minutes()?);
                Ok(())
            }
            "follow_up" => {
                println!("{}", store.follow_up().as_str());
                Ok(())
            }
            "restart_prompt" => {
                println!("{}", store.restart_prompt());
                Ok(())
            }
            _ => bail!("unknown setting `{key}`; supported: {supported}"),
        },
        ConfigCmd::Set { key, value } => match normalize_key(&key).as_str() {
            "stagger_minutes" => {
                let n: i64 = value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("stagger-minutes must be an integer 0-60"))?;
                if !(0..=60).contains(&n) {
                    bail!("stagger-minutes must be 0-60 (0 disables)");
                }
                store.set_stagger_minutes(n)?;
                println!("stagger-minutes = {n}");
                if n == 0 {
                    eprintln!(
                        "warning: staggering is off. Schedules due together will be inserted back to back; \
                         parallel turns can use up the window at once, and prompts queued after it runs out \
                         may fail. After-reset schedules still re-check the limits before each insertion."
                    );
                }
                Ok(())
            }
            "restart_prompt" => {
                let on = parse_switch(&value).context("restart-prompt must be true or false")?;
                store.set_restart_prompt(on)?;
                println!("restart-prompt = {on}");
                Ok(())
            }
            "follow_up" => {
                let follow_up = match value.trim().to_ascii_lowercase().as_str() {
                    "empty" => auto_resume::store::FollowUp::Empty,
                    "continue" => auto_resume::store::FollowUp::Continue,
                    _ => bail!("follow-up must be empty or continue"),
                };
                store.set_follow_up(follow_up)?;
                println!("follow-up = {}", follow_up.as_str());
                Ok(())
            }
            _ => bail!("unknown setting `{key}`; supported: {supported}"),
        },
    }
}

fn parse_switch(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Some(true),
        "false" | "off" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn normalize_key(key: &str) -> String {
    key.trim().replace('-', "_").to_ascii_lowercase()
}

fn uninstall(all: bool) -> Result<()> {
    // Checked before changing anything. A custom AUTO_RESUME_HOME is the user's
    // own choice of folder, possibly shared: never deleted here.
    if all && std::env::var_os("AUTO_RESUME_HOME").is_some() {
        bail!("AUTO_RESUME_HOME is set: delete that folder yourself if you want it gone");
    }
    let p = platform::current();
    if p.login_item_enabled() {
        // The path only matters when turning it on.
        p.set_login_item(false, std::path::Path::new(""))?;
        println!("removed: Open at login");
    } else {
        println!("Open at login: not set");
    }
    // The platform's folder, not created if it doesn't exist.
    let data = match std::env::var_os("AUTO_RESUME_HOME") {
        Some(v) => std::path::PathBuf::from(v),
        None => p.data_dir()?,
    };
    if all {
        if data.exists() {
            std::fs::remove_dir_all(&data).with_context(|| {
                format!("delete {} (is the desktop app still running?)", data.display())
            })?;
            println!("deleted: schedules, settings and logs ({})", data.display());
        }
    } else if data.exists() {
        println!("kept: schedules, settings and logs ({}); `uninstall --all` deletes them", data.display());
    }
    if cfg!(windows) {
        println!("To finish: uninstall from Settings > Apps (installed copy), or delete the program folder (portable).");
    } else {
        println!("Move the app to the Trash to finish.");
    }
    Ok(())
}

fn doctor() -> Result<()> {
    println!("auto-resume {}", auto_resume::version_label());
    println!("data dir: {}", paths::data_dir()?.display());
    match codex::resolve_codex() {
        Ok(p) => println!("codex: {}", p.display()),
        Err(e) => println!("codex: ERROR {e:#}"),
    }
    match codex::codex_version() {
        Ok(v) => println!("codex version: {v}"),
        Err(e) => println!("codex version: ERROR {e}"),
    }
    match codex::supports_queue() {
        Ok(true) => println!("codex queue: supported"),
        Ok(false) => println!(
            "codex queue: NOT SUPPORTED (update the Codex CLI, or set AUTO_RESUME_CODEX to a codex executable that supports `codex queue`)"
        ),
        Err(e) => println!("codex queue: ERROR {e}"),
    }
    println!("app running: {}", codex::app_running());
    match header::profile_path() {
        Ok(path) if path.is_file() => match header::load_profile(None) {
            (_, None) => println!("detection profile: custom ({})", path.display()),
            (_, Some(e)) => println!("detection profile: {e}; using the built-in one"),
        },
        _ => println!("detection profile: built-in (check with `auto-resume detect`)"),
    }

    let mut app = codex::AppServer::start().context("start app-server (read-only)")?;
    let account = app.account_type()?;
    println!("account type: {account}");
    if account != "chatgpt" {
        println!("WARNING: not a ChatGPT subscription login; the scheduler will refuse to queue.");
    }
    match app.limits() {
        Ok(l) => {
            println!(
                "limits: primary {:.0}% (reset {}), secondary {:.0}% (reset {}), can_fire={}",
                l.primary.used_percent,
                DateTime::<Utc>::from_timestamp(l.primary.resets_at, 0)
                    .map(|t| t.with_timezone(&Local).to_string())
                    .unwrap_or_default(),
                l.secondary.used_percent,
                DateTime::<Utc>::from_timestamp(l.secondary.resets_at, 0)
                    .map(|t| t.with_timezone(&Local).to_string())
                    .unwrap_or_default(),
                l.can_fire()
            );
        }
        Err(e) => println!("limits: ERROR {e}"),
    }
    Ok(())
}

fn detect(profile: Option<std::path::PathBuf>, explain: bool, print_default: bool) -> Result<()> {
    if print_default {
        print!("{}", header::default_profile_toml());
        return Ok(());
    }
    let (compiled, error) = header::load_profile(profile.as_deref());
    if let Some(e) = &error {
        if profile.is_some() {
            bail!("{e}");
        }
        println!("WARNING: {e}");
    }
    println!("profile: {}", compiled.source);
    let mut app = codex::AppServer::start().context("start app-server (read-only)")?;
    let threads = app.thread_list(None)?;
    let schedules = Store::open()
        .and_then(|s| s.scheduled_threads())
        .unwrap_or_default();
    let p = platform::current();
    let d = header::detect(p, &compiled, &threads, &schedules);
    if !p.title_names_chat() {
        println!("window title: not used on this platform (it doesn't name the chat)");
    } else if let Some(e) = &d.title_error {
        println!("window title: unavailable ({e})");
    }
    match (d.header_visited, d.header_millis) {
        (Some(v), Some(ms)) => println!("header: read {v} elements in {ms} ms"),
        _ if d.route == header::Route::Title => println!("header: not needed"),
        _ => {}
    }
    if let Some(e) = &d.header_error {
        println!("header: {e}");
    }
    if let Some(h) = &d.header {
        println!(
            "header source: {} ({} candidate text(s)){}{}",
            serde_json::to_string(&h.source)?.trim_matches('"'),
            h.candidates,
            if h.corroborated { ", backed by a title" } else { "" },
            if h.conflict { ", CONFLICT with a title" } else { "" }
        );
    }
    let route = serde_json::to_string(&d.route)?;
    println!("route: {}", route.trim_matches('"'));
    match d.result.as_ref() {
        Some(m) => {
            println!("tier: {} (confidence {:.2})", m.tier, m.confidence);
            match (&m.resolved, m.ambiguous) {
                (Some(r), _) => println!("open chat: {} ({})", r.name, r.id),
                (None, true) => println!("open chat: ambiguous ({} candidates; the panel shows a picker)", m.candidates.len()),
                (None, false) => println!("open chat: not resolved (the panel shows a picker)"),
            }
        }
        None => println!("open chat: not found (the panel shows a picker)"),
    }
    if explain {
        // The title resolved, so the header wasn't read: check the fallback alone.
        let d = if d.header.is_none() && d.header_error.is_none() {
            let h = header::route(
                &compiled,
                false,
                || platform::TitleProbe::Unavailable(String::new()),
                |q| p.focused_window_ui(q),
                &threads,
                &schedules,
            );
            let r = h.result.as_ref();
            println!(
                "header route alone: {}",
                match (r.and_then(|m| m.resolved.as_ref()), r) {
                    (Some(c), Some(m)) => format!("{} ({}, tier {}, {:.2})", c.name, c.id, m.tier, m.confidence),
                    _ => h.header_error.clone().unwrap_or_else(|| "not resolved".into()),
                }
            );
            h
        } else {
            d
        };
        println!("header candidates (text not shown):");
        for r in &d.explain {
            println!(
                "  #{:<5} {:<9} y={:<6.0} h={:<5.0} toolbar={:<5} candidate={:<5} matches_a_chat={}",
                r.order, r.role, r.y, r.height, r.in_toolbar, r.candidate, r.matched_chat
            );
        }
        if d.explain.is_empty() {
            println!("  (none read)");
        }
    }
    Ok(())
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339() {
        let t = parse_when("2026-11-22T09:30:00-07:00").unwrap();
        assert_eq!(t.to_rfc3339(), "2026-11-22T16:30:00+00:00");
    }

    #[test]
    fn parses_local_minute() {
        let t = parse_when("2026-11-22 09:30").unwrap();
        assert_eq!(
            t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string(),
            "2026-11-22 09:30"
        );
    }

    #[test]
    fn rejects_bad_time() {
        assert!(parse_when("tomorrow please").is_err());
    }
}
