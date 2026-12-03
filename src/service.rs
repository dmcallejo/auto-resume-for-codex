//! UI-facing service layer: active-session detection and schedule creation.
//! The Tauri quick-action button calls these functions; the CLI keeps its own
//! argument parsing for now.

use crate::codex::{self, AppServer};
use crate::header::{self, Route};
use crate::model::{FireKind, NewSession, RecentSessionRun, Schedule, ScheduleState};
use crate::platform;
use crate::store::Store;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

/// Which warm app-server a read uses. Chat detection and the reset-time read run at
/// the same moment (both on panel open) and the reset read is a slower network
/// call, so each has its own server rather than queueing behind one lock.
#[derive(Clone, Copy)]
enum Warm {
    Threads,
    Limits,
}

/// Reuse a warm read-only `codex app-server` across GUI panel opens so we don't
/// pay a 1.5–2.5 s process spawn + handshake penalty every time the panel opens.
/// The server exits when this app does (its stdin closes).
fn with_read_app_server<T>(slot: Warm, mut f: impl FnMut(&mut AppServer) -> Result<T>) -> Result<T> {
    static THREADS: OnceLock<Mutex<Option<AppServer>>> = OnceLock::new();
    static LIMITS: OnceLock<Mutex<Option<AppServer>>> = OnceLock::new();
    let lock = match slot {
        Warm::Threads => &THREADS,
        Warm::Limits => &LIMITS,
    }
    .get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(app) = guard.as_mut() {
        if let Ok(v) = f(app) {
            return Ok(v);
        }
        // Broken pipe / crashed server: drop and reconnect cleanly once.
        *guard = None;
    }
    let mut fresh = AppServer::start().context("start read-only app-server")?;
    let out = f(&mut fresh)?;
    *guard = Some(fresh);
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct ThreadOption {
    pub id: String,
    pub name: String,
    pub source: Option<String>,
    pub cwd: Option<String>,
    pub updated_at: Option<i64>,
    pub scheduled: bool,
    pub scheduled_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct NewSessionContext {
    /// Workspace folder matched from Codex Desktop's active New Session tab controls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Folders that match the tab's workspace name equally well (two folders with the
    /// same name). Then `cwd` is left out and the panel asks which one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cwd_choices: Vec<String>,
    /// Active collaboration mode detected on the New Session tab ("plan" or "goal").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Active sandbox mode detected on the New Session tab ("read-only" or "workspace-write").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DetectPayload {
    /// Which route identified the chat: "title", "header" or "none".
    pub route: String,
    /// Which screen Codex Desktop appears to be showing: "chat", "new_session", "other", or "unavailable".
    pub screen: header::ScreenKind,
    /// The text that was matched (window title or chat header). Never an app-only title.
    pub title: Option<String>,
    pub title_error: Option<String>,
    pub tier: Option<String>,
    pub confidence: Option<f32>,
    pub resolved: Option<ThreadOption>,
    pub ambiguous: bool,
    pub candidates: Vec<ThreadOption>,
    /// The best match and any chat matching nearly as well (the same name): the
    /// chooser lists these first. Weaker partial matches in `candidates` are not.
    pub same_name: Vec<String>,
    pub threads: Vec<ThreadOption>,
    /// Best-effort workspace/mode/sandbox mirrored from the New Session tab when `screen == "new_session"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_session_context: Option<NewSessionContext>,
    /// A user detection profile that was rejected (the built-in one is used).
    pub profile_error: Option<String>,
}

/// The reset time, read separately from detection: the rate-limit call goes over
/// the network and is the slow part, so the panel shows the chat without waiting.
#[derive(Debug, Clone, Serialize)]
pub struct ResetInfo {
    /// When an after-reset schedule would fire (the scheduler's gate: the binding
    /// reset plus its margin).
    pub reset_at: DateTime<Utc>,
    /// True when the account is currently at a usage limit.
    pub limited: bool,
}

/// Read-only rate-limit call for the panel's timing chip.
pub fn reset_info() -> Result<ResetInfo> {
    let l = with_read_app_server(Warm::Limits, |app| app.limits())?;
    Ok(ResetInfo {
        reset_at: l.gate_at(crate::scheduler::RESET_MARGIN_MIN),
        limited: !l.can_fire(),
    })
}

fn option(t: &crate::codex::ThreadSummary, schedules: &std::collections::HashMap<String, Option<DateTime<Utc>>>) -> ThreadOption {
    ThreadOption {
        id: t.id.clone(),
        name: t.display_title().unwrap_or_default().to_owned(),
        source: t.thread_source.clone().or_else(|| t.source.clone()),
        cwd: t.cwd.clone(),
        updated_at: t.recency_at.or(t.updated_at),
        scheduled: schedules.contains_key(&t.id),
        scheduled_at: schedules.get(&t.id).copied().flatten(),
    }
}

/// Detect the open Codex chat: the window title where it names the
/// chat, then the chat header read through accessibility. Falls back to the full
/// picker list when neither resolves.
///
/// On platforms where the header route is primary (Windows), runs `thread/list`
/// (reusing a warm read-only app-server) and the UIA header read in parallel so
/// panel opening drops from 3–5 s to well under a second.
pub fn detect_active() -> Result<DetectPayload> {
    let (profile, profile_error) = header::load_profile(None);
    let p = platform::current();

    let (threads_res, prefetched_ui) = if !p.title_names_chat() {
        let query = profile.query();
        std::thread::scope(|s| {
            let ui_job = s.spawn(|| p.focused_window_ui(&query));
            let threads = with_read_app_server(Warm::Threads, |app| app.thread_list(None));
            (threads, Some(ui_job.join().unwrap_or_else(|_| {
                platform::UiProbe::Unavailable("UI header reader panicked".into())
            })))
        })
    } else {
        (with_read_app_server(Warm::Threads, |app| app.thread_list(None)), None)
    };
    let threads = threads_res?;
    let schedules = Store::open()
        .and_then(|s| s.scheduled_threads())
        .unwrap_or_default();

    let mut all: Vec<ThreadOption> = threads.iter().map(|t| option(t, &schedules)).collect();
    all.sort_by_key(|t| std::cmp::Reverse(t.updated_at));

    let mut d = match prefetched_ui {
        Some(ui) => header::route(
            &profile,
            false,
            || platform::TitleProbe::Unavailable(String::new()),
            |_| ui,
            &threads,
            &schedules,
        ),
        None => header::detect(p, &profile, &threads, &schedules),
    };
    if d.screen == header::ScreenKind::NewSession
        && !d.unmatched_header.is_empty()
        && !with_read_app_server(Warm::Threads, |app| app.thread_list_all(10))
            .map(|all| header::still_new_session(&d, &all, &schedules))
            .unwrap_or(false)
    {
        // The header names a chat older than the recent list (or the check failed):
        // not the New Session screen. Panel stays as it was before this inference.
        d.screen = header::ScreenKind::Other;
        d.composer_controls.clear();
    }
    let find = |id: &str| threads.iter().find(|t| t.id == id).map(|t| option(t, &schedules));
    let m = d.result.as_ref();
    let resolved = m.and_then(|m| m.resolved.as_ref()).and_then(|r| find(&r.id));
    // Explain only when nothing was found at all (New Session is a valid screen, not an error).
    let title_error = if d.screen != header::ScreenKind::NewSession
        && resolved.is_none()
        && m.map_or(true, |m| m.candidates.is_empty())
    {
        d.header_error.clone().or(d.title_error.clone())
    } else {
        None
    };
    let new_session_context = if d.screen == header::ScreenKind::NewSession {
        let vocabulary = codex::new_session_vocabulary().unwrap_or_default();
        Some(extract_new_session_context(&d.composer_controls, &vocabulary, &threads))
    } else {
        None
    };
    Ok(DetectPayload {
        route: match d.route {
            Route::Title => "title",
            Route::Header => "header",
            Route::None => "none",
        }
        .into(),
        screen: d.screen,
        title: d.text.clone(),
        title_error,
        tier: m.map(|m| m.tier.clone()),
        confidence: m.map(|m| m.confidence),
        resolved,
        ambiguous: m.map_or(false, |m| m.ambiguous),
        candidates: m
            .map(|m| m.candidates.iter().filter_map(|c| find(&c.id)).collect())
            .unwrap_or_default(),
        same_name: m
            .and_then(|m| {
                let best = m.candidates.first()?.score;
                Some(
                    m.candidates
                        .iter()
                        .filter(|c| (best - c.score).abs() < header::TIE)
                        .map(|c| c.id.clone())
                        .collect(),
                )
            })
            .unwrap_or_default(),
        threads: all,
        new_session_context,
        profile_error,
    })
}

/// Match read-only New Session composer button/popup labels against names Codex
/// reports (projects, the Plan preset, the goals feature, the sandbox values of its
/// API). No on-screen wording is written into this program: a label that matches
/// none of these is ignored. All matching happens in memory; raw labels are discarded.
fn extract_new_session_context(
    controls: &[String],
    vocabulary: &codex::Vocabulary,
    threads: &[codex::ThreadSummary],
) -> NewSessionContext {
    let projects = &vocabulary.projects;
    use crate::detection::normalize;
    use std::path::Path;

    // Build candidate (normalized_label, cwd, priority) entries. Registered projects take priority over thread cwds.
    let mut known: Vec<(String, String, u8)> = Vec::new();
    for p in projects {
        let Some(root) = p.roots.first() else {
            continue;
        };
        let n = normalize(&p.name);
        if !n.is_empty() {
            known.push((n, root.path.clone(), 2));
        }
        for r in &p.roots {
            if let Some(base) = Path::new(&r.path).file_name().and_then(|s| s.to_str()) {
                let bn = normalize(base);
                if !bn.is_empty() {
                    known.push((bn, r.path.clone(), 2));
                }
            }
        }
    }
    let mut seen_thread_cwds = std::collections::HashSet::new();
    for t in threads {
        if let Some(ref cwd) = t.cwd {
            if seen_thread_cwds.insert(cwd.clone()) {
                if let Some(base) = Path::new(cwd).file_name().and_then(|s| s.to_str()) {
                    let bn = normalize(base);
                    if !bn.is_empty() {
                        known.push((bn, cwd.clone(), 1));
                    }
                }
            }
        }
    }

    // Each control's normalized text, plus the part after its last ':' or '：'.
    let controls: Vec<Vec<String>> = controls
        .iter()
        .map(|raw| {
            let mut tokens = Vec::new();
            let full = normalize(raw);
            if !full.is_empty() {
                tokens.push(full);
            }
            if let Some((_, rhs)) = raw.rsplit_once(':').or_else(|| raw.rsplit_once('：')) {
                let sub = normalize(rhs);
                if !sub.is_empty() {
                    tokens.push(sub);
                }
            }
            tokens
        })
        .collect();

    // Every folder at the best rank: more than one means the name is ambiguous.
    let mut best: Option<(u8, usize)> = None;
    let mut best_cwds: Vec<String> = Vec::new();
    let mut names_a_project = vec![false; controls.len()];
    for (i, tokens) in controls.iter().enumerate() {
        for tok in tokens {
            for (label, cwd, prio) in &known {
                if tok == label {
                    names_a_project[i] = true;
                    let rank = (*prio, label.len());
                    if best.map_or(true, |b| rank > b) {
                        best = Some(rank);
                        best_cwds.clear();
                    }
                    if best == Some(rank) && !best_cwds.contains(cwd) {
                        best_cwds.push(cwd.clone());
                    }
                }
            }
        }
    }

    // A label "has" a name when the name appears in it as whole words, so "Plan"
    // matches a "Plan mode" button but not "Planner". Controls that named a
    // project are skipped, so a project called "Plan" doesn't switch the mode.
    let has = |tokens: &[String], name: &str| {
        let name = normalize(name);
        !name.is_empty() && tokens.iter().any(|t| format!(" {t} ").contains(&format!(" {name} ")))
    };
    let singular = |n: &String| n.strip_suffix('s').map(str::to_owned);
    let goal_names: Vec<String> = vocabulary
        .goal_names
        .iter()
        .flat_map(|n| [Some(n.clone()), singular(n)])
        .flatten()
        .collect();
    let read_only = crate::model::SessionSandbox::ReadOnly.as_str();
    let mut mode = None;
    let mut sandbox = None;
    for (tokens, project) in controls.iter().zip(&names_a_project) {
        if *project {
            continue;
        }
        if mode.is_none() {
            if vocabulary.plan_names.iter().any(|n| has(tokens, n)) {
                mode = Some("plan".into());
            } else if goal_names.iter().any(|n| has(tokens, n)) {
                mode = Some("goal".into());
            }
        }
        if sandbox.is_none() && has(tokens, read_only) {
            sandbox = Some(read_only.into());
        }
    }

    let (cwd, cwd_choices) = if best_cwds.len() == 1 {
        (best_cwds.pop(), Vec::new())
    } else {
        (None, best_cwds)
    };
    NewSessionContext {
        cwd,
        cwd_choices,
        mode,
        sandbox,
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AttachmentView {
    /// Its place in the schedule; an edit refers to it to keep it.
    pub position: usize,
    /// `file`, `mcp`, `image`, or a newer kind this build does not understand.
    pub kind: String,
    pub name: String,
    /// Present for file references; absent for embedded images, MCP refs, and unknown kinds.
    pub path: Option<String>,
    /// Present for MCP references.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<crate::attach::McpReference>,
    /// A file reference whose file no longer exists.
    pub missing: bool,
    /// An embedded image's size in bytes (0 once it has been sent or canceled).
    pub bytes: usize,
}

fn attachment_view(position: usize, a: &crate::attach::Attachment) -> AttachmentView {
    use crate::attach::Attachment;
    AttachmentView {
        position,
        kind: a.kind().to_string(),
        name: a.name().to_string(),
        path: a.as_file().map(|(_, path)| path.to_string()),
        mcp: a.as_mcp().cloned(),
        missing: matches!(a, Attachment::File { path, .. } if !std::path::Path::new(path).exists())
            || a.is_unknown(),
        bytes: match a {
            Attachment::Image { data, .. } => data.len(),
            _ => 0,
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduleView {
    pub id: String,
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_session: Option<NewSession>,
    pub message: String,
    pub fire_kind: String,
    pub fire_at: Option<DateTime<Utc>>,
    pub state: String,
    pub keep_awake: bool,
    pub resume_goal: bool,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub attachments: Vec<AttachmentView>,
}

fn view(s: &Schedule, attachments: &[crate::attach::Attachment]) -> ScheduleView {
    ScheduleView {
        id: s.id.clone(),
        thread_id: s.thread_id.clone(),
        new_session: s.new_session.clone(),
        message: s.message.clone(),
        fire_kind: s.fire_kind.as_str().to_string(),
        fire_at: s.fire_at,
        state: s.state.as_str().to_string(),
        keep_awake: s.keep_awake,
        resume_goal: s.resume_goal,
        created_at: s.created_at,
        last_error: s.last_error.clone(),
        attachments: attachments.iter().enumerate().map(|(i, a)| attachment_view(i, a)).collect(),
    }
}

#[derive(Debug, Deserialize)]
pub struct NewSchedule {
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub new_session: Option<NewSession>,
    pub message: String,
    /// `after_reset`, `now`, or `at`
    pub timing: String,
    /// Local `YYYY-MM-DD HH:MM` or RFC3339; used when timing == "at".
    pub at: Option<String>,
    pub keep_awake: bool,
    /// Also set the chat's goal back to active if Codex stopped it at the usage limit.
    /// Omitted by older clients: off.
    #[serde(default)]
    pub resume_goal: bool,
    /// Files, MCP refs, and images to send with it (`keep` is not valid here).
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
}

/// An attachment as the panel sends it when saving a schedule.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttachmentInput {
    /// A file Codex reads when the prompt runs (must exist now).
    File { path: String },
    /// An MCP server, tool, or resource reference.
    Mcp { reference: crate::attach::McpReference },
    /// An image to embed: pasted, or read from disk by `inspect_attachments`.
    Image { name: String, data_url: String },
    /// When editing: keep the schedule's existing attachment at this position.
    Keep { position: usize },
}

/// Turn the panel's attachment list into stored attachments. `current` is the
/// schedule's present list (empty when creating), which `keep` refers to.
fn resolve_attachments(
    current: &[crate::attach::Attachment],
    inputs: &[AttachmentInput],
) -> Result<Vec<crate::attach::Attachment>> {
    use crate::attach::{self, Attachment};
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        let att = match input {
            AttachmentInput::File { path } => attach::file(std::path::Path::new(path))?,
            AttachmentInput::Mcp { reference } => Attachment::Mcp(reference.normalized()?),
            AttachmentInput::Image { name, data_url } => attach::image_from_data_url(name, data_url)?,
            AttachmentInput::Keep { position } => {
                let a = current.get(*position).context("that attachment no longer exists")?;
                if matches!(a, Attachment::Image { data, .. } if data.is_empty()) {
                    bail!("that image is no longer kept; attach it again");
                }
                a.clone()
            }
        };
        // The panel drops duplicates; a repeated MCP reference adds nothing to the prompt.
        if let Attachment::Mcp(reference) = &att {
            if out.iter().any(|a| matches!(a, Attachment::Mcp(r) if r == reference)) {
                continue;
            }
        }
        out.push(att);
    }
    Ok(out)
}

/// The message as it will be sent must fit `codex queue` when it goes that way
/// (no images); with images it goes through the app-server, and Codex must offer that.
fn check_sendable(thread_id: &str, message: &str, attachments: &[crate::attach::Attachment]) -> Result<()> {
    let has_images = attachments.iter().any(|a| a.as_image().is_some());
    if has_images {
        codex::ensure_image_queue_supported(thread_id)?;
    } else if crate::attach::compose(message, attachments).chars().count() > codex::MAX_MESSAGE_CHARS {
        bail!("the message with its attachments is too long");
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct UpdateSchedule {
    pub id: String,
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub new_session: Option<NewSession>,
    pub message: String,
    pub timing: String,
    pub at: Option<String>,
    pub keep_awake: bool,
    /// As in [`NewSchedule`]. Omitted by older clients: off.
    #[serde(default)]
    pub resume_goal: bool,
    /// The schedule's full attachment list after the edit (`keep` for existing ones).
    /// Omitted by older clients: then a schedule with attachments is not edited, so
    /// they can't be dropped by a client that doesn't know about them.
    #[serde(default)]
    pub attachments: Option<Vec<AttachmentInput>>,
}

#[derive(Debug, Serialize)]
pub struct CreatedSchedule {
    pub id: String,
    pub fire_at: Option<DateTime<Utc>>,
    pub kind: String,
}

fn validate_message(message: &str) -> Result<()> {
    if message.trim().is_empty() {
        bail!("message must not be empty");
    }
    if message.chars().count() > codex::MAX_MESSAGE_CHARS {
        bail!("message is too long");
    }
    Ok(())
}

fn validate_thread_and_message(thread_id: &str, message: &str) -> Result<()> {
    Uuid::parse_str(thread_id).map_err(|_| anyhow::anyhow!("thread must be a UUID"))?;
    validate_message(message)
}

fn clean_opt(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalize_new_session(
    raw: &NewSession,
    check_directives: bool,
) -> Result<NewSession> {
    let cwd = codex::normalized_workspace(raw.cwd.trim()).into_owned();
    codex::validate_workspace(&cwd)?;
    let project = codex::require_project(&cwd)?;
    // Stored exactly as chosen: a missing model or effort means "Codex default,
    // decided when the session starts", and is shown that way. Never filled in here.
    let model = clean_opt(raw.model.as_deref());
    let reasoning_effort = clean_opt(raw.reasoning_effort.as_deref());
    let target = NewSession {
        cwd,
        project_id: Some(project.id),
        project_name: clean_opt(raw.project_name.as_deref())
            .or_else(|| clean_opt(Some(&project.name))),
        title: clean_opt(raw.title.as_deref()),
        sandbox: raw.sandbox,
        mode: raw.mode,
        model,
        reasoning_effort,
    };
    if check_directives {
        codex::check_new_session_directives(&target)?;
    }
    Ok(target)
}

fn parse_timing(timing: &str, at: Option<&str>) -> Result<(FireKind, Option<DateTime<Utc>>)> {
    match timing {
        "after_reset" => Ok((FireKind::AfterReset, None)),
        "now" => Ok((FireKind::Absolute, Some(Utc::now()))),
        "at" => {
            let s = at.context("absolute time is required")?;
            let at = parse_when(s)?;
            if at <= Utc::now() {
                bail!("the chosen time is in the past; choose a future time or Now");
            }
            Ok((FireKind::Absolute, Some(at)))
        }
        other => bail!("unknown timing `{other}`"),
    }
}

/// A skill the panel's picker offers for a chat. See `codex::Skill`.
#[derive(Debug, Clone, Serialize)]
pub struct SkillOption {
    pub name: String,
    /// The skill's display name, else its name title-cased ("wait-what" → "Wait What";
    /// "pdf:pdf" → "Pdf"). Pills and picker rows show the name (a pill keeps the text's
    /// width); the label goes to the clipboard as the pill's display name, which Codex shows.
    pub label: String,
    pub description: String,
    pub path: String,
    /// Where it comes from, for telling two skills with the same name apart:
    /// "~/.agents", "~/plugins/pdf", or the folder inside the chat's project.
    pub origin: String,
    /// Another enabled skill has the same name: the prompt must name this one by path.
    pub shared: bool,
}

/// The enabled skills Codex offers for a chat's folder (stable, read-only
/// `skills/list`). `reload`: re-scan from disk, so a skill installed while the app runs
/// shows up. auto-resume never opens a skill's file.
pub fn list_skills(cwd: Option<String>, reload: bool) -> Result<Vec<SkillOption>> {
    let skills = with_read_app_server(Warm::Threads, |app| app.skills_list(cwd.as_deref(), reload))?;
    let home = platform::current().home_dir();
    Ok(skill_options(skills, cwd.as_deref(), home.as_deref()))
}

/// Configured MCP servers, tools, and resources for a chat's folder (stable,
/// read-only `mcpServerStatus/list`).
pub fn list_mcp(cwd: Option<String>) -> Result<Vec<codex::McpServer>> {
    // Codex reads project MCP config from the folder it starts in; without the chat's
    // folder it would list auto-resume's own instead.
    if let Some(dir) = cwd.as_deref().filter(|d| !d.trim().is_empty()) {
        if !std::path::Path::new(dir).is_dir() {
            bail!("the chat's folder no longer exists");
        }
    }
    codex::list_mcp(cwd.as_deref())
}

/// Registered Codex Desktop projects (`project/list`).
pub fn list_projects() -> Result<Vec<codex::Project>> {
    codex::list_projects()
}

/// Visible Codex models plus the user's current effective defaults from `config/read`.
#[derive(Debug, Clone, Serialize)]
pub struct ModelCatalog {
    pub models: Vec<codex::ModelInfo>,
    pub default_model: Option<String>,
    pub default_reasoning_effort: Option<String>,
}

/// Visible Codex models and the current default model / reasoning effort for `cwd`
/// (stable `model/list` + `config/read`).
pub fn list_models(cwd: Option<String>) -> Result<ModelCatalog> {
    with_read_app_server(Warm::Threads, |app| {
        let models = app.models()?;
        let (cfg_model, cfg_effort) = app
            .config_model_defaults(cwd.as_deref())
            .unwrap_or((None, None));
        let (default_model, default_reasoning_effort) =
            codex::merge_model_defaults(cfg_model, cfg_effort, &models);
        Ok(ModelCatalog {
            models,
            default_model,
            default_reasoning_effort,
        })
    })
}

/// Recent finished new-session receipts for the panel.
pub fn recent_sessions() -> Result<Vec<RecentSessionRun>> {
    Store::open()?.recent_sessions()
}

/// Whether a scheduled prompt is being sent or run right now.
pub fn schedules_in_flight() -> Result<bool> {
    Store::open()?.any_in_flight()
}

/// Dismiss finished new-session receipts in the panel (CLI logs stay intact).
pub fn clear_recent_sessions() -> Result<()> {
    Store::open()?.clear_recent_sessions()
}

fn skill_options(skills: Vec<codex::Skill>, cwd: Option<&str>, home: Option<&std::path::Path>) -> Vec<SkillOption> {
    let shared = |name: &str| skills.iter().filter(|s| s.name == name).count() > 1;
    skills
        .iter()
        .map(|s| SkillOption {
            name: s.name.clone(),
            label: s.display_name.clone().filter(|d| !d.trim().is_empty()).unwrap_or_else(|| skill_label(&s.name)),
            description: s.description.clone(),
            path: s.path.clone(),
            origin: skill_origin(&s.path, cwd, home),
            shared: shared(&s.name),
        })
        .collect()
}

/// "wait-what" → "Wait What", "pdf:pdf" → "Pdf" (the part after a plugin's colon).
fn skill_label(name: &str) -> String {
    let base = name.rsplit(':').next().unwrap_or(name);
    base.split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The folder a skill lives under, shortened: the part before its `skills` folder,
/// relative to the chat's folder or with `~` for the home folder.
fn skill_origin(path: &str, cwd: Option<&str>, home: Option<&std::path::Path>) -> String {
    let norm = path.replace('\\', "/");
    let root = match norm.rfind("/skills/") {
        Some(i) => &norm[..i],
        None => norm.rsplit_once('/').map(|(d, _)| d).unwrap_or(&norm),
    };
    let under = |base: &str| {
        let base = base.replace('\\', "/");
        let base = base.trim_end_matches('/');
        root.strip_prefix(base).filter(|r| r.is_empty() || r.starts_with('/')).map(str::to_owned)
    };
    if let Some(rest) = cwd.and_then(under) {
        return if rest.is_empty() { ".".into() } else { rest.trim_start_matches('/').to_string() };
    }
    if let Some(rest) = home.and_then(|h| under(&h.to_string_lossy())) {
        return format!("~{rest}");
    }
    root.to_string()
}

pub fn list_schedules() -> Result<Vec<ScheduleView>> {
    let store = Store::open()?;
    let mut out = Vec::new();
    for s in store.list()? {
        let attachments = store.attachments(&s.id)?;
        out.push(view(&s, &attachments));
    }
    Ok(out)
}

pub fn update_schedule(req: &UpdateSchedule) -> Result<ScheduleView> {
    Uuid::parse_str(&req.id).map_err(|_| anyhow::anyhow!("schedule must be a UUID"))?;
    let (kind, fire_at) = parse_timing(&req.timing, req.at.as_deref())?;
    let (thread_id, new_session) = match &req.new_session {
        Some(ns) => {
            validate_message(&req.message)?;
            (String::new(), Some(normalize_new_session(ns, true)?))
        }
        None => {
            validate_thread_and_message(&req.thread_id, &req.message)?;
            (req.thread_id.clone(), None)
        }
    };
    let store = Store::open()?;
    let current = store.attachments(&req.id)?;
    let next = match &req.attachments {
        Some(inputs) => resolve_attachments(&current, inputs)?,
        None if current.is_empty() => Vec::new(),
        None => bail!(
            "this schedule has attachments and this client can't keep them; update auto-resume, or cancel and recreate it"
        ),
    };
    if new_session.is_none() {
        check_sendable(&thread_id, &req.message, &next)?;
    }
    let now = Utc::now();
    let draft = Schedule {
        id: req.id.clone(),
        thread_id,
        new_session,
        message: req.message.clone(),
        fire_kind: kind,
        fire_at,
        stagger_at: None,
        state: ScheduleState::Pending,
        attempts: 0,
        last_error: None,
        queue_item_id: None,
        wake_at: None,
        wake_registered: false,
        keep_awake: req.keep_awake,
        // A new session has no goal of its own to resume yet.
        resume_goal: req.resume_goal && req.new_session.is_none(),
        created_at: now,
        updated_at: now,
    };
    if !store.save_pending(&draft, &next)? {
        bail!("only pending or waiting-for-reset schedules can be edited");
    }
    let updated = store
        .list()?
        .into_iter()
        .find(|s| s.id == req.id)
        .context("updated schedule disappeared")?;
    Ok(view(&updated, &next))
}

/// What the panel shows for a file picked, dropped or pasted as a path: an image
/// (with its data, for the thumbnail and for saving), or a file reference (any other
/// file, or an image too large to embed).
#[derive(Debug, Clone, Serialize)]
pub struct AttachmentPreview {
    pub kind: String,
    pub name: String,
    pub path: String,
    pub data_url: Option<String>,
    pub bytes: u64,
    /// An image attached as a file because it is over the embedding limit.
    pub large_image: bool,
}

pub fn inspect_attachment(path: &str) -> Result<AttachmentPreview> {
    use crate::attach::{self, Attachment};
    let p = std::path::Path::new(path);
    let bytes = std::fs::metadata(p).with_context(|| format!("file not found: {path}"))?.len();
    let as_image = attach::image(p).ok();
    let (a, large_image) = match as_image {
        Some((a, as_file)) => (a, as_file),
        None => (attach::file(p)?, false),
    };
    Ok(match a {
        Attachment::Image { name, mime, data } => AttachmentPreview {
            kind: "image".into(),
            name,
            path: path.into(),
            data_url: Some(attach::data_url(&mime, &data)),
            bytes,
            large_image: false,
        },
        other => {
            let (name, abs) = other.as_file().map(|(n, p)| (n.to_string(), p.to_string())).unwrap_or_default();
            AttachmentPreview { kind: "file".into(), name, path: abs, data_url: None, bytes, large_image }
        }
    })
}

/// A saved schedule's embedded image, as a `data:` URL for the panel's thumbnail
/// and preview. Fails once the image has been sent or canceled.
pub fn attachment_image(schedule_id: &str, position: usize) -> Result<String> {
    let list = Store::open()?.attachments(schedule_id)?;
    match list.get(position).and_then(|a| match a {
        crate::attach::Attachment::Image { mime, data, .. } if !data.is_empty() => Some((mime, data)),
        _ => None,
    }) {
        Some((mime, data)) => Ok(crate::attach::data_url(mime, data)),
        None => bail!("that image is no longer kept"),
    }
}

pub fn cancel_schedule(id: &str) -> Result<()> {
    if !Store::open()?.cancel(id)? {
        bail!("only pending or waiting-for-reset schedules can be canceled");
    }
    Ok(())
}

pub fn create_schedule(req: &NewSchedule) -> Result<CreatedSchedule> {
    let (kind, fire_at) = parse_timing(&req.timing, req.at.as_deref())?;
    let (thread_id, new_session) = match &req.new_session {
        Some(ns) => {
            validate_message(&req.message)?;
            (String::new(), Some(normalize_new_session(ns, true)?))
        }
        None => {
            validate_thread_and_message(&req.thread_id, &req.message)?;
            (req.thread_id.clone(), None)
        }
    };
    if req.attachments.iter().any(|a| matches!(a, AttachmentInput::Keep { .. })) {
        bail!("a new schedule has no attachments to keep");
    }
    let attachments = resolve_attachments(&[], &req.attachments)?;
    if new_session.is_none() {
        check_sendable(&thread_id, &req.message, &attachments)?;
    }
    let now = Utc::now();
    let schedule = Schedule {
        id: Uuid::new_v4().to_string(),
        thread_id,
        new_session,
        message: req.message.clone(),
        fire_kind: kind,
        fire_at,
        stagger_at: None,
        state: ScheduleState::Pending,
        attempts: 0,
        last_error: None,
        queue_item_id: None,
        wake_at: None,
        wake_registered: false,
        keep_awake: req.keep_awake,
        resume_goal: req.resume_goal && req.new_session.is_none(),
        created_at: now,
        updated_at: now,
    };
    Store::open()?.add_with(&schedule, &attachments)?;
    Ok(CreatedSchedule {
        id: schedule.id,
        fire_at,
        kind: kind.as_str().to_string(),
    })
}

pub fn parse_when(s: &str) -> Result<DateTime<Utc>> {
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
    bail!("cannot parse time `{s}`")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_uses_preview_or_leaves_the_label_for_localization() {
        for (preview, expected) in [(" First\nmessage ", "First message"), ("  ", "")] {
            let thread = codex::ThreadSummary::from_list_entry(&serde_json::json!({
                "id": "chat", "name": null, "preview": preview
            })).unwrap();
            assert_eq!(option(&thread, &Default::default()).name, expected);
        }
    }

    #[test]
    fn parses_rfc3339_and_local_minutes() {
        assert!(parse_when("2026-11-22T19:31:00-07:00").is_ok());
        assert!(parse_when("2026-11-22 19:31").is_ok());
    }

    #[test]
    fn rejects_garbage_time() {
        assert!(parse_when("tomorrow-ish").is_err());
    }
}


#[cfg(test)]
mod attachment_protocol_tests {
    use super::*;
    use crate::attach::Attachment;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    #[test]
    fn panel_inputs_become_attachments_and_keep_refers_to_the_current_list() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.txt");
        std::fs::write(&f, "hi").unwrap();
        let current = vec![
            Attachment::File { name: "old.txt".into(), path: "/x/old.txt".into() },
            Attachment::Image { name: "old.png".into(), mime: "image/png".into(), data: PNG.to_vec() },
            Attachment::Image { name: "sent.png".into(), mime: "image/png".into(), data: vec![] },
        ];
        let got = resolve_attachments(
            &current,
            &[
                AttachmentInput::Keep { position: 1 },
                AttachmentInput::File { path: f.to_string_lossy().into() },
                AttachmentInput::Image {
                    name: "Pasted image".into(),
                    data_url: crate::attach::data_url("image/png", PNG),
                },
            ],
        )
        .unwrap();
        assert_eq!(got[0], current[1]);
        assert!(matches!(&got[1], Attachment::File { name, .. } if name == "a.txt"));
        assert!(matches!(&got[2], Attachment::Image { name, .. } if name == "Pasted image"));
        // Out of range, an image that is no longer kept, or a missing file: refused.
        assert!(resolve_attachments(&current, &[AttachmentInput::Keep { position: 9 }]).is_err());
        assert!(resolve_attachments(&current, &[AttachmentInput::Keep { position: 2 }]).is_err());
        let gone = AttachmentInput::File { path: dir.path().join("gone.txt").to_string_lossy().into() };
        assert!(resolve_attachments(&[], &[gone]).is_err());
    }

    #[test]
    fn repeated_mcp_references_are_added_once() {
        let r = crate::attach::McpReference { server: "docs".into(), tool: Some("search".into()), resource: None };
        let current = vec![Attachment::Mcp(r.clone())];
        let got = resolve_attachments(
            &current,
            &[
                AttachmentInput::Keep { position: 0 },
                AttachmentInput::Mcp { reference: crate::attach::McpReference { server: " docs ".into(), ..r.clone() } },
                AttachmentInput::Mcp { reference: r.clone() },
            ],
        )
        .unwrap();
        assert_eq!(got, vec![Attachment::Mcp(r.clone())]);
        let reversed = resolve_attachments(
            &current,
            &[
                AttachmentInput::Mcp { reference: r.clone() },
                AttachmentInput::Keep { position: 0 },
                AttachmentInput::Keep { position: 0 },
            ],
        )
        .unwrap();
        assert_eq!(reversed, vec![Attachment::Mcp(r)]);
    }

    #[test]
    fn mcp_list_refuses_a_missing_chat_folder() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        let err = list_mcp(Some(gone)).unwrap_err().to_string();
        assert!(err.contains("no longer exists"), "{err}");
    }

    #[test]
    fn panel_attachment_json_shape() {
        let v: Vec<AttachmentInput> = serde_json::from_str(
            r#"[{"kind":"file","path":"/x/a.txt"},{"kind":"image","name":"p","data_url":"data:image/png;base64,"},{"kind":"keep","position":0}]"#,
        )
        .unwrap();
        assert_eq!(v[0], AttachmentInput::File { path: "/x/a.txt".into() });
        assert!(matches!(v[2], AttachmentInput::Keep { position: 0 }));
    }

    #[test]
    fn views_number_attachments_and_flag_missing_files() {
        let v = attachment_view(3, &Attachment::File { name: "a".into(), path: "/no/such/file".into() });
        assert_eq!((v.position, v.kind.as_str(), v.missing), (3, "file", true));
        let v = attachment_view(0, &Attachment::Image { name: "i".into(), mime: "image/png".into(), data: vec![1, 2] });
        assert_eq!((v.kind.as_str(), v.bytes, v.path.is_none()), ("image", 2, true));
        let v = attachment_view(1, &Attachment::Unknown { kind: "mcp".into(), name: "docs".into() });
        assert_eq!((v.kind.as_str(), v.missing, v.mcp.is_none()), ("mcp", true, true));
    }
}

#[cfg(test)]
mod skill_option_tests {
    use super::*;

    fn skill(name: &str, path: &str) -> codex::Skill {
        codex::Skill { name: name.into(), display_name: None, description: "D".into(), path: path.into(), scope: "user".into() }
    }

    #[test]
    fn labels_origins_and_shared_names() {
        let home = std::path::Path::new("/home-folder");
        let out = skill_options(
            vec![
                skill("wait-what", "/home-folder/.agents/skills/wait-what/SKILL.md"),
                skill("inspire", "/home-folder/.agents/skills/inspire/SKILL.md"),
                skill("inspire", "/home-folder/other/skills/inspire/SKILL.md"),
                skill("pdf:pdf", "/home-folder/plugins/pdf/skills/pdf/SKILL.md"),
                skill("local", "/work/proj/.agents/skills/local/SKILL.md"),
                skill("imagegen", "/opt/tools/skills/imagegen/SKILL.md"),
            ],
            Some("/work/proj"),
            Some(home),
        );
        let row = |i: usize| (out[i].label.as_str(), out[i].origin.as_str(), out[i].shared);
        assert_eq!(row(0), ("Wait What", "~/.agents", false));
        assert_eq!(row(1), ("Inspire", "~/.agents", true));
        assert_eq!(row(2), ("Inspire", "~/other", true));
        assert_eq!(row(3), ("Pdf", "~/plugins/pdf", false));
        assert_eq!(row(4), ("Local", ".agents", false));
        assert_eq!(row(5), ("Imagegen", "/opt/tools", false));
    }

    #[test]
    fn windows_paths_are_shortened_too() {
        let home = std::path::Path::new(r"D:\Profiles\me");
        let out = skill_options(vec![skill("x", r"D:\Profiles\me\.agents\skills\x\SKILL.md")], None, Some(home));
        assert_eq!(out[0].origin, "~/.agents");
    }
}

#[cfg(test)]
mod new_session_context_tests {
    use super::*;

    #[test]
    fn extracts_workspace_mode_and_sandbox_from_composer_controls() {
        let projects = vec![
            codex::Project {
                id: "p1".into(),
                name: "dummy".into(),
                roots: vec![codex::ProjectRoot { path: "/work/dummy".into() }],
            },
            codex::Project {
                id: "p2".into(),
                name: "auto-resume".into(),
                roots: vec![codex::ProjectRoot { path: "/work/auto-resume".into() }],
            },
        ];
        let controls = vec![
            "Location".into(),
            "Change project: auto-resume".into(),
            "Plan mode".into(),
            "Read-only".into(),
            "GPT-6.2 Sol High".into(),
        ];
        let vocabulary = codex::Vocabulary {
            projects,
            plan_names: vec!["Plan".into()],
            goal_names: vec![],
        };
        let ctx = extract_new_session_context(&controls, &vocabulary, &[]);
        assert_eq!(ctx.cwd.as_deref(), Some("/work/auto-resume"));
        assert_eq!(ctx.mode.as_deref(), Some("plan"));
        assert_eq!(ctx.sandbox.as_deref(), Some("read-only"));

        // Without Codex's Plan preset name, the same screen yields no mode: nothing
        // is guessed from wording.
        let bare = codex::Vocabulary { plan_names: vec![], ..vocabulary.clone() };
        assert_eq!(extract_new_session_context(&controls, &bare, &[]).mode, None);
    }

    #[test]
    fn two_folders_with_the_same_name_are_offered_not_guessed() {
        let chat = |id: &str, cwd: &str| codex::ThreadSummary {
            id: id.into(),
            name: None,
            preview: None,
            source: None,
            thread_source: None,
            updated_at: None,
            recency_at: None,
            cwd: Some(cwd.into()),
        };
        let vocabulary = codex::Vocabulary { projects: vec![], plan_names: vec![], goal_names: vec![] };
        let controls = vec!["Change project: app".into()];
        let threads = [chat("1", "/a/app"), chat("2", "/b/app"), chat("3", "/a/app")];
        let ctx = extract_new_session_context(&controls, &vocabulary, &threads);
        assert_eq!(ctx.cwd, None);
        assert_eq!(ctx.cwd_choices, vec!["/a/app".to_string(), "/b/app".to_string()]);
        // One folder by that name: chosen, nothing to ask.
        let ctx = extract_new_session_context(&controls, &vocabulary, &threads[..1]);
        assert_eq!(ctx.cwd.as_deref(), Some("/a/app"));
        assert!(ctx.cwd_choices.is_empty());
    }

    #[test]
    fn names_match_whole_words_and_project_labels_never_set_the_mode() {
        let vocabulary = codex::Vocabulary {
            projects: vec![codex::Project {
                id: "p".into(),
                name: "Plan".into(),
                roots: vec![codex::ProjectRoot { path: "/work/plan".into() }],
            }],
            plan_names: vec!["Plan".into()],
            goal_names: vec!["goals".into(), "Goals".into()],
        };
        let ctx = extract_new_session_context(&["Change project: Plan".into()], &vocabulary, &[]);
        assert_eq!(ctx.cwd.as_deref(), Some("/work/plan"));
        assert_eq!(ctx.mode, None);
        let ctx = extract_new_session_context(&["Planner".into()], &vocabulary, &[]);
        assert_eq!(ctx.mode, None);
        let ctx = extract_new_session_context(&["Goal".into()], &vocabulary, &[]);
        assert_eq!(ctx.mode.as_deref(), Some("goal"));
        // Translated labels don't match the API's names: nothing is mirrored.
        let ctx = extract_new_session_context(&["计划模式".into(), "只读".into()], &vocabulary, &[]);
        assert_eq!((ctx.mode, ctx.sandbox), (None, None));
    }

    #[test]
    fn matches_localized_colon_and_thread_cwd_fallback() {
        let threads = vec![codex::ThreadSummary {
            id: "t1".into(),
            name: Some("Audit".into()),
            preview: None,
            source: None,
            thread_source: None,
            updated_at: Some(10),
            recency_at: Some(10),
            cwd: Some("/work/PhysicsNotes".into()),
        }];
        let controls = vec!["更改项目：PhysicsNotes".into()];
        let ctx = extract_new_session_context(&controls, &codex::Vocabulary::default(), &threads);
        assert_eq!(ctx.cwd.as_deref(), Some("/work/PhysicsNotes"));
        assert_eq!(ctx.mode, None);
        assert_eq!(ctx.sandbox, None);
    }
}
